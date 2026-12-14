//! Legacy body-payment batches on an explicitly configured MessageBox origin.
use crate::{
    exact, invalid, key,
    recipient_payment::{
        atomic_beef, check_planned_output, planned_operator_output, planned_recipient_output,
        recipient_action_options,
    },
    Client, Error, PermissionStatus, SentMessage, Success, Transport,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bsv::wallet::{
    interfaces::{CreateActionOptions, CreateActionOutput, InternalizeOutput, WalletInterface},
    proto_wallet::ProtoWallet,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};

const DESCRIPTION: &str = "MessageBox delivery payment (batch)";
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

pub struct BatchRecipient<'a> {
    pub recipient: &'a str,
    pub message_id: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchMessage {
    recipients: Vec<String>,
    message_box: String,
    #[serde(rename = "messageId")]
    ids: Vec<String>,
    body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FeeQuote {
    recipient: String,
    message_box: String,
    delivery_fee: u32,
    recipient_fee: i32,
    status: PermissionStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchQuote {
    #[serde(rename = "status")]
    _status: Success,
    quotes_by_recipient: Vec<FeeQuote>,
    #[serde(default)]
    blocked_recipients: Vec<String>,
}

#[derive(Deserialize)]
struct BatchResult {
    #[serde(rename = "status")]
    _status: Success,
    #[serde(default)]
    results: Vec<SentMessage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchDeliveryStatus {
    Success,
    Partial,
    Error,
}

/// Totals from all requested quote rows, including the delivery quote
/// shown for blocked recipients. Only selected recipients are charged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchFeeTotals {
    pub delivery_fees: u64,
    pub recipient_fees: u64,
}

pub struct LegacyBatchResult {
    pub status: BatchDeliveryStatus,
    pub description: String,
    pub sent: Vec<SentMessage>,
    pub blocked: Vec<String>,
    pub totals: BatchFeeTotals,
}

pub struct RecipientBatchPlan {
    origin: String,
    operator: Option<String>,
    message: BatchMessage,
    outputs: Vec<CreateActionOutput>,
    remittances: Vec<InternalizeOutput>,
    totals: BatchFeeTotals,
    blocked: Vec<String>,
    charged_operator_fee: u64,
}

impl RecipientBatchPlan {
    /// Pass the planned outputs to the application wallet in order.
    pub fn outputs(&self) -> &[CreateActionOutput] {
        &self.outputs
    }

    pub fn total_recipient_fee(&self) -> u64 {
        self.totals.recipient_fees
    }

    pub fn total_payment(&self) -> u64 {
        self.charged_operator_fee + self.totals.recipient_fees
    }

    /// Check this authenticated identity against the intended operator before
    /// asking the application's wallet to approve an operator payment.
    pub fn operator_identity(&self) -> Option<&str> {
        self.operator.as_deref()
    }

    pub fn action_description(&self) -> &'static str {
        DESCRIPTION
    }

    pub fn action_options(&self) -> CreateActionOptions {
        recipient_action_options()
    }

    /// Bind the application-supplied transaction to every planned output.
    pub fn bind(self, tx: Vec<u8>) -> Result<RecipientBatch, Error> {
        let beef = atomic_beef(&tx)?;
        for (index, output) in self.outputs.iter().enumerate() {
            check_planned_output(&beef, index, output)?;
        }
        Ok(RecipientBatch {
            origin: self.origin,
            operator: self.operator,
            message: self.message,
            blocked: self.blocked,
            totals: self.totals,
            payment: BatchPayment {
                tx,
                outputs: self.remittances,
                description: DESCRIPTION,
            },
        })
    }
}

pub struct RecipientBatch {
    origin: String,
    operator: Option<String>,
    message: BatchMessage,
    payment: BatchPayment,
    blocked: Vec<String>,
    totals: BatchFeeTotals,
}

#[derive(Serialize)]
struct BatchPayment {
    tx: Vec<u8>,
    outputs: Vec<InternalizeOutput>,
    description: &'static str,
}

struct OperatorWallet<'a, W> {
    wallet: &'a W,
    originator: Option<&'a str>,
}

impl<T: Transport> Client<T> {
    /// Quote a shared-ciphertext batch on the configured origin and plan the
    /// recipient outputs under one cap. Every requested recipient must be
    /// payable with a positive recipient fee and a zero operator fee.
    pub async fn prepare_recipient_batch(
        &self,
        message_box: &str,
        batch: &[BatchRecipient<'_>],
        shared_ciphertext: &[u8],
        maximum_payment: u64,
    ) -> Result<RecipientBatchPlan, Error> {
        self.prepare_batch(
            message_box,
            batch,
            shared_ciphertext,
            maximum_payment,
            None::<OperatorWallet<'_, ProtoWallet>>,
        )
        .await
    }

    /// Plan a legacy batch with one aggregate operator output when due, and a
    /// recipient output for each selected positive fee. Blocked rows are
    /// excluded. The wallet is queried for public keys only.
    pub async fn prepare_legacy_batch(
        &self,
        message_box: &str,
        batch: &[BatchRecipient<'_>],
        shared_ciphertext: &[u8],
        maximum_payment: u64,
        wallet: &impl WalletInterface,
        originator: Option<&str>,
    ) -> Result<RecipientBatchPlan, Error> {
        self.prepare_batch(
            message_box,
            batch,
            shared_ciphertext,
            maximum_payment,
            Some(OperatorWallet { wallet, originator }),
        )
        .await
    }

    async fn prepare_batch<W: WalletInterface>(
        &self,
        message_box: &str,
        batch: &[BatchRecipient<'_>],
        shared_ciphertext: &[u8],
        maximum_payment: u64,
        operator_wallet: Option<OperatorWallet<'_, W>>,
    ) -> Result<RecipientBatchPlan, Error> {
        exact(message_box, 128)?;
        if !(2..=100).contains(&batch.len()) {
            return Err(invalid("a paid batch requires 2..=100 recipients"));
        }
        if shared_ciphertext.is_empty() || shared_ciphertext.len() > MAX_BODY_BYTES {
            return Err(invalid("batch ciphertext size is out of bounds"));
        }
        let body = json!({ "encryptedMessage": STANDARD.encode(shared_ciphertext) }).to_string();
        if body.len() > MAX_BODY_BYTES {
            return Err(invalid("encoded batch body exceeds 4 MiB"));
        }
        let mut recipients = Vec::with_capacity(batch.len());
        let mut ids = Vec::with_capacity(batch.len());
        let mut recipient_set = HashSet::with_capacity(batch.len());
        let mut id_set = HashSet::with_capacity(batch.len());
        for item in batch {
            key(item.recipient)?;
            exact(item.message_id, 256)?;
            let recipient = item.recipient.to_ascii_lowercase();
            if !recipient_set.insert(recipient.clone()) || !id_set.insert(item.message_id) {
                return Err(invalid("batch recipients and message IDs must be distinct"));
            }
            recipients.push(recipient);
            ids.push(item.message_id.to_owned());
        }
        let mut query = recipients
            .iter()
            .map(|recipient| ("recipient", recipient.clone()))
            .collect::<Vec<_>>();
        query.push(("messageBox", message_box.to_owned()));
        let request = self.request("GET", "/permissions/quote", query, None)?;
        let (response, signer) = self.transport.execute_with_identity(request).await?;
        let quote: BatchQuote = self.decode(response)?;
        if quote.quotes_by_recipient.len() != recipients.len() {
            return Err(Error::Protocol(
                "batch quote must contain one row per recipient".into(),
            ));
        }
        let mut fees = HashMap::with_capacity(recipients.len());
        let mut blocked = HashSet::new();
        let mut totals = BatchFeeTotals::default();
        for row in quote.quotes_by_recipient {
            if !recipient_set.remove(&row.recipient) || row.message_box != message_box {
                return Err(Error::Protocol(
                    "batch quote does not match the requested scope".into(),
                ));
            }
            let status_ok = match row.recipient_fee {
                -1 => matches!(row.status, PermissionStatus::Blocked),
                0 => matches!(row.status, PermissionStatus::AlwaysAllow),
                1.. => matches!(row.status, PermissionStatus::PaymentRequired),
                _ => false,
            };
            if row.delivery_fee > i32::MAX as u32 || !status_ok {
                return Err(Error::Protocol(
                    "invalid fee or status in batch quote".into(),
                ));
            }
            totals.delivery_fees += u64::from(row.delivery_fee);
            totals.recipient_fees += row.recipient_fee.max(0) as u64;
            if row.recipient_fee == -1 {
                blocked.insert(row.recipient);
            } else {
                fees.insert(row.recipient, (row.delivery_fee, row.recipient_fee as u64));
            }
        }
        if blocked.len() != quote.blocked_recipients.len()
            || quote
                .blocked_recipients
                .iter()
                .any(|person| !blocked.remove(person))
        {
            return Err(Error::Protocol(
                "blocked recipients do not match the quote rows".into(),
            ));
        }

        if operator_wallet.is_none()
            && (!quote.blocked_recipients.is_empty()
                || fees
                    .values()
                    .any(|&(delivery, recipient)| delivery != 0 || recipient == 0))
        {
            return Err(invalid("this batch requires only positive recipient fees"));
        }
        let (recipients, ids): (Vec<_>, Vec<_>) = recipients
            .into_iter()
            .zip(ids)
            .filter(|(recipient, _)| fees.contains_key(recipient))
            .unzip();
        let first = recipients
            .first()
            .ok_or_else(|| invalid("all batch recipients are blocked"))?;
        let delivery_fee = fees[first].0;
        if recipients
            .iter()
            .any(|person| fees[person].0 != delivery_fee)
        {
            return Err(invalid(
                "batch recipients must have one consistent delivery fee",
            ));
        }
        let charged_operator_fee = u64::from(delivery_fee) * recipients.len() as u64;
        let total = charged_operator_fee + totals.recipient_fees;
        if total == 0 || total > maximum_payment {
            return Err(invalid(
                "expected positive batch fees within the payment limit",
            ));
        }

        let mut outputs = Vec::new();
        let mut remittances = Vec::new();
        let operator = if charged_operator_fee > 0 {
            let signer = signer.ok_or_else(|| {
                Error::Protocol("quote has no authenticated operator identity".into())
            })?;
            key(&signer)?;
            let payer = operator_wallet
                .ok_or_else(|| invalid("this batch requires an operator payment wallet"))?;
            let (output, remittance) = planned_operator_output(
                payer.wallet,
                &signer,
                charged_operator_fee,
                "MessageBox server delivery fee (batch)",
                payer.originator,
            )
            .await?;
            outputs.push(output);
            remittances.push(remittance);
            Some(signer)
        } else {
            None
        };
        for recipient in &recipients {
            let fee = fees[recipient].1;
            if fee > 0 {
                let (_, output, remittance) =
                    planned_recipient_output(recipient, fee, outputs.len() as u32).await?;
                outputs.push(output);
                remittances.push(remittance);
            }
        }
        Ok(RecipientBatchPlan {
            origin: self.origin.origin().ascii_serialization(),
            operator,
            message: BatchMessage {
                recipients,
                message_box: message_box.to_owned(),
                ids,
                body,
            },
            outputs,
            remittances,
            totals,
            blocked: quote.blocked_recipients,
            charged_operator_fee,
        })
    }

    /// Submit a recipient-only batch with the original strict result contract.
    pub async fn send_recipient_batch(
        &self,
        batch: &RecipientBatch,
    ) -> Result<Vec<SentMessage>, Error> {
        let result = self.send_legacy_batch(batch).await?;
        if result.status != BatchDeliveryStatus::Success {
            return Err(Error::Protocol(
                "batch result omitted a submitted recipient".into(),
            ));
        }
        Ok(result.sent)
    }

    /// Submit the bound batch on its quoted origin. A reported partial result
    /// retains only the submitted pairs actually returned by the server.
    pub async fn send_legacy_batch(
        &self,
        batch: &RecipientBatch,
    ) -> Result<LegacyBatchResult, Error> {
        if batch.origin != self.origin.origin().ascii_serialization() {
            return Err(invalid("batch belongs to a different origin"));
        }
        #[derive(Serialize)]
        struct Request<'a> {
            message: &'a BatchMessage,
            payment: &'a BatchPayment,
        }
        let body = serde_json::to_vec(&Request {
            message: &batch.message,
            payment: &batch.payment,
        })?;
        let request = self.request("POST", "/sendMessage", vec![], Some(body))?;
        let (response, signer) = self.transport.execute_with_identity(request).await?;
        let result: BatchResult = self.decode(response)?;
        if batch.operator.is_some() && batch.operator != signer {
            return Err(Error::Protocol(
                "batch response operator does not match the quote".into(),
            ));
        }
        let mut expected: HashMap<_, _> = batch
            .message
            .recipients
            .iter()
            .map(String::as_str)
            .zip(batch.message.ids.iter().map(String::as_str))
            .collect();
        for row in &result.results {
            if expected.remove(row.recipient.as_str()) != Some(row.message_id.as_str()) {
                return Err(Error::Protocol(
                    "batch result changed a submitted recipient or ID".into(),
                ));
            }
        }
        let sent = result.results.len();
        let allowed = batch.message.recipients.len();
        let blocked = batch.blocked.len();
        let (status, description) = if expected.is_empty() {
            (
                BatchDeliveryStatus::Success,
                format!("Sent to {sent} recipients."),
            )
        } else if sent != 0 {
            (
                BatchDeliveryStatus::Partial,
                format!(
                    "Sent to {sent} recipients; {} failed; {blocked} blocked.",
                    allowed - sent
                ),
            )
        } else {
            (
                BatchDeliveryStatus::Error,
                format!("Failed to send to {allowed} allowed recipients. {blocked} blocked."),
            )
        };
        Ok(LegacyBatchResult {
            status,
            description,
            sent: result.results,
            blocked: batch.blocked.clone(),
            totals: batch.totals,
        })
    }
}
