//! A standalone MessageBox single-send with an operator fee.
use crate::{
    invalid, key, validate_outgoing_message, Client, Error, Message, QuoteResponse, SendRequest,
    SendResponse, Transport,
};
use bsv::{
    primitives::{public_key::PublicKey, random::random_bytes},
    script::{templates::p2pkh::P2PKH, ScriptTemplateLock},
    transaction::{beef::Beef, transaction_output::TransactionOutput},
    wallet::{
        interfaces::{
            CreateActionOptions, CreateActionOutput, GetPublicKeyArgs, InternalizeOutput,
            Payment as WalletPayment, WalletInterface,
        },
        types::{Counterparty, CounterpartyType, Protocol},
    },
};
use serde::Serialize;
use serde_json::json;
const MAX_ATOMIC_BEEF_BYTES: usize = 16 * 1024 * 1024;
const DESCRIPTION: &str = "MessageBox delivery payment";

pub struct LegacySinglePaymentPlan {
    origin: String,
    operator: String,
    message: Message,
    outputs: [CreateActionOutput; 1],
    remittances: [InternalizeOutput; 1],
}

impl LegacySinglePaymentPlan {
    pub fn operator_identity(&self) -> &str {
        &self.operator
    }

    pub fn outputs(&self) -> &[CreateActionOutput] {
        &self.outputs
    }

    pub fn action_description(&self) -> &'static str {
        DESCRIPTION
    }

    pub fn action_options(&self) -> CreateActionOptions {
        action_options()
    }

    /// Bind the original BEEF to the planned outputs. A wallet can append
    /// change outputs outside the MessageBox remittances.
    pub fn bind(self, tx: Vec<u8>) -> Result<LegacySinglePayment, Error> {
        let beef = atomic_beef(&tx)?;
        for (index, output) in self.outputs.iter().enumerate() {
            check_planned_output(&beef, index, output)?;
        }
        Ok(LegacySinglePayment {
            origin: self.origin,
            operator: self.operator,
            message: self.message,
            payment: Payment {
                tx,
                outputs: self.remittances,
                description: DESCRIPTION,
            },
        })
    }
}

pub struct LegacySinglePayment {
    origin: String,
    operator: String,
    message: Message,
    payment: Payment,
}

#[derive(Serialize)]
struct Payment {
    tx: Vec<u8>,
    outputs: [InternalizeOutput; 1],
    description: &'static str,
}

impl<T: Transport> Client<T> {
    /// Quote one message with a positive operator fee, and zero
    /// recipient fee. The caller owns the wallet approval and sender identity.
    /// This method only requests the wallet's public keys.
    pub async fn prepare_legacy_single_payment(
        &self,
        request: &SendRequest,
        maximum_payment: u64,
        wallet: &impl WalletInterface,
        originator: Option<&str>,
    ) -> Result<LegacySinglePaymentPlan, Error> {
        let message = &request.message;
        validate_outgoing_message(message)?;
        let quote_request = self.request(
            "GET",
            "/permissions/quote",
            vec![
                ("recipient", message.recipient.clone()),
                ("messageBox", message.message_box.clone()),
            ],
            None,
        )?;
        let (response, signer) = self.transport.execute_with_identity(quote_request).await?;
        let quote = self.decode::<QuoteResponse>(response)?.quote;
        if quote.delivery_fee == 0
            || quote.delivery_fee > i32::MAX as u32
            || quote.recipient_fee != 0
            || u64::from(quote.delivery_fee) > maximum_payment
        {
            return Err(invalid(
                "single payment requires a positive operator fee within the cap and zero recipient fee",
            ));
        }
        let operator = signer.ok_or_else(|| {
            Error::Protocol("quote has no authenticated operator identity".into())
        })?;
        key(&operator)?;
        let (output, remittance) = planned_operator_output(
            wallet,
            &operator,
            u64::from(quote.delivery_fee),
            "MessageBox server delivery fee",
            originator,
        )
        .await?;
        Ok(LegacySinglePaymentPlan {
            origin: self.origin.origin().ascii_serialization(),
            operator,
            message: message.clone(),
            outputs: [output],
            remittances: [remittance],
        })
    }

    /// Submit the exact bound single message on its quoted origin.
    pub async fn send_legacy_single_payment(
        &self,
        payment: &LegacySinglePayment,
    ) -> Result<SendResponse, Error> {
        if payment.origin != self.origin.origin().ascii_serialization() {
            return Err(invalid("payment belongs to a different origin"));
        }
        self.send_message(
            &payment.message,
            Some(&payment.payment),
            Some(&payment.operator),
        )
        .await
    }
}
async fn planned_operator_output(
    wallet: &impl WalletInterface,
    operator: &str,
    satoshis: u64,
    description: &str,
    originator: Option<&str>,
) -> Result<(CreateActionOutput, InternalizeOutput), Error> {
    let sender = wallet
        .get_public_key(
            GetPublicKeyArgs {
                identity_key: true,
                protocol_id: None,
                key_id: None,
                counterparty: None,
                privileged: false,
                privileged_reason: None,
                for_self: None,
                seek_permission: None,
            },
            originator,
        )
        .await
        .map_err(|error| Error::Wallet(error.to_string()))?
        .public_key;
    let payee = PublicKey::from_string(operator).map_err(|_| invalid("invalid operator key"))?;
    let recipient = payee.to_der_hex();
    let payment = WalletPayment {
        derivation_prefix: random_bytes(32),
        derivation_suffix: random_bytes(32),
        sender_identity_key: sender,
    };
    let encoded = serde_json::to_value(&payment)?;
    let prefix = encoded["derivationPrefix"]
        .as_str()
        .ok_or_else(|| invalid("invalid derivation prefix"))?;
    let suffix = encoded["derivationSuffix"]
        .as_str()
        .ok_or_else(|| invalid("invalid derivation suffix"))?;
    let derived = wallet
        .get_public_key(
            GetPublicKeyArgs {
                identity_key: false,
                protocol_id: Some(Protocol {
                    security_level: 2,
                    protocol: "3241645161d8".into(),
                }),
                key_id: Some(format!("{prefix} {suffix}")),
                counterparty: Some(Counterparty {
                    counterparty_type: CounterpartyType::Other,
                    public_key: Some(payee),
                }),
                privileged: false,
                privileged_reason: None,
                for_self: None,
                seek_permission: None,
            },
            originator,
        )
        .await
        .map_err(|error| Error::Wallet(error.to_string()))?
        .public_key;
    let hash = derived
        .to_hash()
        .try_into()
        .map_err(|_| invalid("invalid payment key hash"))?;
    let script = P2PKH::from_public_key_hash(hash)
        .lock()
        .map_err(|_| invalid("invalid payment locking script"))?;
    let output = CreateActionOutput {
        locking_script: Some(script.to_binary()),
        satoshis,
        output_description: description.into(),
        custom_instructions: Some(
            json!({
                "derivationPrefix": prefix,
                "derivationSuffix": suffix,
                "recipientIdentityKey": recipient
            })
            .to_string(),
        ),
        basket: None,
        tags: None,
    };
    Ok((
        output,
        InternalizeOutput::WalletPayment {
            output_index: 0,
            payment,
        },
    ))
}

fn action_options() -> CreateActionOptions {
    CreateActionOptions {
        randomize_outputs: Some(false).into(),
        accept_delayed_broadcast: Some(false).into(),
        ..Default::default()
    }
}

fn check_planned_output(
    beef: &Beef,
    index: usize,
    expected: &CreateActionOutput,
) -> Result<(), Error> {
    let actual = subject_output(beef, index)
        .ok_or_else(|| invalid("Atomic BEEF omitted the planned operator output"))?;
    if actual.satoshis != Some(expected.satoshis)
        || Some(actual.locking_script.to_binary()) != expected.locking_script
    {
        return Err(invalid("Atomic BEEF changed the planned operator output"));
    }
    Ok(())
}
fn atomic_beef(bytes: &[u8]) -> Result<Beef, Error> {
    if bytes.is_empty() || bytes.len() > MAX_ATOMIC_BEEF_BYTES {
        return Err(invalid("Atomic BEEF size is out of bounds"));
    }
    let beef = Beef::from_binary_strict(bytes).map_err(|_| invalid("invalid Atomic BEEF"))?;
    if !beef.is_atomic(None) {
        return Err(invalid(
            "expected Atomic BEEF with only subject-related transactions",
        ));
    }
    Ok(beef)
}

fn subject_output(beef: &Beef, index: usize) -> Option<&TransactionOutput> {
    let entry = beef.find_txid(beef.atomic_txid.as_deref()?)?;
    entry.tx.as_ref()?.outputs.get(index)
}
