//! Planning and receipt for a single MessageBox recipient fee.
use crate::{exact, invalid, key, Error, Quote, StoredMessage};
use bsv::{
    primitives::{public_key::PublicKey, random::random_bytes},
    script::{templates::p2pkh::P2PKH, ScriptTemplateLock},
    transaction::{beef::Beef, transaction_output::TransactionOutput},
    wallet::{
        error::WalletError,
        interfaces::{
            CreateActionOptions, CreateActionOutput, GetPublicKeyArgs, InternalizeActionArgs,
            InternalizeActionResult, InternalizeOutput, Payment, WalletInterface,
        },
        proto_wallet::ProtoWallet,
        types::{BooleanDefaultTrue, Counterparty, CounterpartyType, Protocol},
    },
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::HashSet, future::Future};

pub(crate) const ANYONE: &str =
    "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
const DESCRIPTION: &str = "MessageBox delivery payment";
const MAX_LISTED_OUTPUTS: usize = 101;
const MAX_ATOMIC_BEEF_BYTES: usize = 16 * 1024 * 1024;

/// Derivation and output for one positive recipient fee at zero operator fee.
pub struct RecipientPaymentPlan {
    recipient: String,
    output: CreateActionOutput,
    remittance: InternalizeOutput,
}

impl RecipientPaymentPlan {
    /// Derive the public BRC-29 recipient script from a quote within the cap.
    /// The application owns wallet approval and supplies the resulting BEEF.
    pub async fn new(quote: &Quote, recipient: &str, maximum_payment: u32) -> Result<Self, Error> {
        if quote.delivery_fee != 0
            || quote.recipient_fee <= 0
            || quote.recipient_fee as u32 > maximum_payment
        {
            return Err(invalid(
                "expected a positive recipient-only fee within the payment limit",
            ));
        }
        Self::for_recipient_fee(recipient, quote.recipient_fee as u64).await
    }

    /// Plan the recipient's body fee when the caller has explicitly chosen
    /// BRC-105 request pricing for the host. The TS quote reports its stored
    /// legacy delivery fee even though the priced send route suppresses it.
    /// Authorize the separate BRC-105 request fee through its own challenge.
    pub async fn for_request_pricing(
        quote: &Quote,
        recipient: &str,
        maximum_recipient_fee: u32,
    ) -> Result<Self, Error> {
        if quote.recipient_fee <= 0 || quote.recipient_fee as u32 > maximum_recipient_fee {
            return Err(invalid(
                "expected a positive recipient fee within the payment limit",
            ));
        }
        Self::for_recipient_fee(recipient, quote.recipient_fee as u64).await
    }

    async fn for_recipient_fee(recipient: &str, satoshis: u64) -> Result<Self, Error> {
        let (recipient, output, remittance) =
            planned_recipient_output(recipient, satoshis, 0).await?;
        Ok(Self {
            recipient,
            output,
            remittance,
        })
    }

    /// The output to pass to the application wallet at index zero.
    pub fn output(&self) -> &CreateActionOutput {
        &self.output
    }

    pub fn action_description(&self) -> &'static str {
        DESCRIPTION
    }

    pub fn action_options(&self) -> CreateActionOptions {
        recipient_action_options()
    }

    /// Bind application-supplied Atomic BEEF to the planned amount and script.
    /// Additional change outputs are compatible.
    pub fn bind(self, tx: Vec<u8>) -> Result<RecipientPayment, Error> {
        let beef = atomic_beef(&tx)?;
        check_planned_output(&beef, 0, &self.output)?;
        Ok(RecipientPayment {
            tx,
            outputs: [self.remittance],
            description: DESCRIPTION,
            recipient: self.recipient,
        })
    }
}

pub(crate) async fn planned_recipient_output(
    recipient: &str,
    satoshis: u64,
    output_index: u32,
) -> Result<(String, CreateActionOutput, InternalizeOutput), Error> {
    let anyone = PublicKey::from_string(ANYONE).map_err(|_| invalid("invalid anyone identity"))?;
    planned_payment_output(
        &ProtoWallet::anyone(),
        anyone,
        recipient,
        satoshis,
        output_index,
        "Recipient message fee",
        None,
    )
    .await
}

pub(crate) async fn planned_operator_output(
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
    let (_, output, remittance) = planned_payment_output(
        wallet,
        sender,
        operator,
        satoshis,
        0,
        description,
        originator,
    )
    .await?;
    Ok((output, remittance))
}

async fn planned_payment_output(
    wallet: &impl WalletInterface,
    sender: PublicKey,
    payee: &str,
    satoshis: u64,
    output_index: u32,
    description: &str,
    originator: Option<&str>,
) -> Result<(String, CreateActionOutput, InternalizeOutput), Error> {
    key(payee)?;
    let payee = PublicKey::from_string(payee).map_err(|_| invalid("invalid recipient key"))?;
    let recipient = payee.to_der_hex();
    let payment = Payment {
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
    let script = payment_script(wallet, payee, prefix, suffix, originator).await?;
    let output = CreateActionOutput {
        locking_script: Some(script),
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
        recipient,
        output,
        InternalizeOutput::WalletPayment {
            output_index,
            payment,
        },
    ))
}

pub(crate) async fn payment_script(
    wallet: &impl WalletInterface,
    payee: PublicKey,
    prefix: &str,
    suffix: &str,
    originator: Option<&str>,
) -> Result<Vec<u8>, Error> {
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
    Ok(script.to_binary())
}

pub(crate) fn recipient_action_options() -> CreateActionOptions {
    CreateActionOptions {
        randomize_outputs: Some(false).into(),
        accept_delayed_broadcast: Some(false).into(),
        ..Default::default()
    }
}

pub(crate) fn check_planned_output(
    beef: &Beef,
    index: usize,
    expected: &CreateActionOutput,
) -> Result<(), Error> {
    let actual = subject_output(beef, index)
        .ok_or_else(|| invalid("Atomic BEEF omitted the planned recipient output"))?;
    if actual.satoshis != Some(expected.satoshis)
        || Some(actual.locking_script.to_binary()) != expected.locking_script
    {
        return Err(invalid("Atomic BEEF changed the planned recipient output"));
    }
    Ok(())
}

/// TS payment envelope for one recipient fee, bound to the intended payee.
#[derive(Debug, Serialize)]
pub struct RecipientPayment {
    tx: Vec<u8>,
    outputs: [InternalizeOutput; 1],
    description: &'static str,
    #[serde(skip)]
    pub(crate) recipient: String,
}

#[derive(Deserialize)]
struct Envelope {
    payment: Option<ListedPayment>,
}

#[derive(Deserialize)]
struct ListedPayment {
    tx: Vec<u8>,
    outputs: Vec<InternalizeOutput>,
    description: Option<String>,
}

impl StoredMessage {
    /// Pass the listed recipient remittance to the application's wallet.
    /// Acknowledge separately after an affirmative verdict.
    pub async fn accept_recipient_payment<F, Fut>(&self, internalize: F) -> Result<(), Error>
    where
        F: FnOnce(InternalizeActionArgs) -> Fut,
        Fut: Future<Output = Result<InternalizeActionResult, WalletError>>,
    {
        let envelope: Envelope = serde_json::from_str(&self.body)?;
        let payment = envelope
            .payment
            .ok_or_else(|| Error::Protocol("listed message has no recipient payment".into()))?;
        if !(1..=MAX_LISTED_OUTPUTS).contains(&payment.outputs.len()) {
            return Err(Error::Protocol(
                "listed recipient outputs are out of bounds".into(),
            ));
        }
        let beef = atomic_beef(&payment.tx)?;
        let mut used = HashSet::with_capacity(payment.outputs.len());
        for output in &payment.outputs {
            let InternalizeOutput::WalletPayment {
                output_index,
                payment: remittance,
            } = output
            else {
                return Err(Error::Protocol(
                    "expected a recipient wallet-payment output".into(),
                ));
            };
            if remittance.sender_identity_key.to_der_hex() != ANYONE
                || !(1..=96).contains(&remittance.derivation_prefix.len())
                || !(1..=96).contains(&remittance.derivation_suffix.len())
                || !used.insert(*output_index)
                || subject_output(&beef, *output_index as usize).is_none()
            {
                return Err(Error::Protocol(
                    "invalid recipient payment remittance".into(),
                ));
            }
        }
        let description = payment
            .description
            .unwrap_or_else(|| "MessageBox recipient payment".into());
        exact(&description, 50)?;

        let result = internalize(InternalizeActionArgs {
            tx: payment.tx,
            outputs: payment.outputs,
            description,
            labels: None,
            seek_permission: BooleanDefaultTrue::none(),
        })
        .await
        .map_err(|error| Error::Wallet(error.to_string()))?;
        if !result.accepted {
            return Err(Error::PaymentNotAccepted);
        }
        Ok(())
    }
}

pub(crate) fn atomic_beef(bytes: &[u8]) -> Result<Beef, Error> {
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
