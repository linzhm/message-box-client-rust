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

#[derive(serde::Deserialize)]
struct TargetResponse {
    status: crate::Success,
    quote: TargetQuote,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TargetQuote {
    delivery_fee: u32,
    recipient_fee: i32,
    operator_target: OperatorTarget,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct OperatorTarget {
    satoshis: u64,
    locking_script: String,
    protocol: String,
    payment_remittance: Remittance,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Remittance {
    sender_identity_key: String,
    derivation_prefix: String,
    derivation_suffix: String,
}

fn quote_nonce(value: &str) -> Result<Vec<u8>, Error> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    STANDARD
        .decode(value)
        .ok()
        .filter(|v| v.len() == 16)
        .ok_or_else(|| invalid("expected a 16-byte Base64 remittance component"))
}

impl<T: Transport> Client<T> {
    /// Request the pinned operator's public payment target for payment_inbox.
    /// Supply the sender identity used by the authenticated transport. The host
    /// owns approval, construction and signing. Missing targets are fatal.
    pub async fn prepare_quoted_single_payment(
        &self,
        request: &SendRequest,
        expected_operator: &str,
        authenticated_sender: &str,
        contract_price: u64,
        maximum_payment: u64,
    ) -> Result<LegacySinglePaymentPlan, Error> {
        if !(1..=i32::MAX as u64).contains(&contract_price) || contract_price > maximum_payment {
            return Err(invalid(
                "expected payment_inbox and a positive contract price within budget",
            ));
        }
        self.request_single_payment_quote(request, expected_operator, authenticated_sender)
            .await?
            .into_plan(contract_price, maximum_payment)
    }

    /// Read the pinned operator's target before adopting commercial terms.
    /// The caller supplies the transport sender, checked against the remittance.
    pub async fn request_single_payment_quote(
        &self,
        request: &SendRequest,
        expected_operator: &str,
        authenticated_sender: &str,
    ) -> Result<SinglePaymentQuote, Error> {
        let message = &request.message;
        validate_outgoing_message(message)?;
        key(expected_operator)?;
        key(authenticated_sender)?;
        if message.message_box != "payment_inbox" {
            return Err(invalid("expected payment_inbox"));
        }
        let get = self.request(
            "GET",
            "/permissions/quote",
            vec![
                ("messageBox", message.message_box.clone()),
                ("recipient", message.recipient.clone()),
                ("operatorTarget", "1".into()),
            ],
            None,
        )?;
        let (response, signer) = self.transport.execute_with_identity(get).await?;
        let (
            TargetResponse {
                status: crate::Success::Success,
                quote,
            },
            body,
        ) = self.decode_with_body(response)?;
        if signer.as_deref() != Some(expected_operator) {
            return Err(Error::Protocol(
                "unexpected or unauthenticated quote operator".into(),
            ));
        }
        let target = quote.operator_target;
        let remittance = target.payment_remittance;
        let fee = u64::from(quote.delivery_fee);
        if !(1..=i32::MAX as u64).contains(&fee)
            || quote.recipient_fee != 0
            || target.satoshis != fee
            || target.protocol != "wallet payment"
            || remittance.sender_identity_key != authenticated_sender
        {
            return Err(invalid(
                "operator quote does not match payment terms or sender",
            ));
        }
        let script = target.locking_script;
        if script.len() != 50
            || !script.starts_with("76a914")
            || !script.ends_with("88ac")
            || !script
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(invalid("expected lowercase P2PKH locking script"));
        }
        let output = CreateActionOutput {
            locking_script: Some(
                bsv::primitives::utils::from_hex(&script)
                    .map_err(|_| invalid("invalid payment script"))?,
            ),
            satoshis: fee,
            output_description: "MessageBox server delivery fee".into(),
            custom_instructions: None,
            basket: None,
            tags: None,
        };
        let payment = WalletPayment {
            sender_identity_key: PublicKey::from_string(authenticated_sender)
                .map_err(|_| invalid("invalid sender"))?,
            derivation_prefix: quote_nonce(&remittance.derivation_prefix)?,
            derivation_suffix: quote_nonce(&remittance.derivation_suffix)?,
        };
        Ok(SinglePaymentQuote {
            body,
            sender: authenticated_sender.into(),
            origin: self.origin.origin().ascii_serialization(),
            operator: expected_operator.into(),
            message: message.clone(),
            output,
            payment,
        })
    }
}

/// An immutable offer. Only the host can adopt its terms and supply a budget.
pub struct SinglePaymentQuote {
    body: Vec<u8>,
    sender: String,
    origin: String,
    operator: String,
    message: Message,
    output: CreateActionOutput,
    payment: WalletPayment,
}

impl SinglePaymentQuote {
    /// Exact response body from the transport, without an authentication transcript.
    pub fn response_body(&self) -> &[u8] {
        &self.body
    }
    pub fn operator_identity(&self) -> &str {
        &self.operator
    }
    pub fn sender_identity(&self) -> &str {
        &self.sender
    }
    pub fn origin(&self) -> &str {
        &self.origin
    }
    pub fn message(&self) -> &Message {
        &self.message
    }
    pub fn delivery_fee(&self) -> u64 {
        self.output.satoshis
    }

    /// Release this offer's original target only for the adopted price and wallet cap.
    pub fn into_plan(
        self,
        contract_price: u64,
        maximum_payment: u64,
    ) -> Result<LegacySinglePaymentPlan, Error> {
        if self.delivery_fee() != contract_price || contract_price > maximum_payment {
            return Err(invalid("quote does not match contract price or budget"));
        }
        Ok(LegacySinglePaymentPlan {
            origin: self.origin,
            operator: self.operator,
            message: self.message,
            outputs: [self.output],
            remittances: [InternalizeOutput::WalletPayment {
                output_index: 0,
                payment: self.payment,
            }],
        })
    }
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
