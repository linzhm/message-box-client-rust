//! One zero-operator-fee batch with one recipient fee per submitted message.
use crate::{
    exact, invalid, key,
    recipient_payment::{
        atomic_beef, check_planned_output, planned_recipient_output, recipient_action_options,
    },
    Client, Error, PermissionStatus, SentMessage, Success, Transport,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bsv::wallet::interfaces::{CreateActionOptions, CreateActionOutput, InternalizeOutput};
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
    results: Vec<SentMessage>,
}

pub struct RecipientBatchPlan {
    origin: String,
    message: BatchMessage,
    outputs: Vec<CreateActionOutput>,
    remittances: Vec<InternalizeOutput>,
    total_recipient_fee: u64,
}

impl RecipientBatchPlan {
    /// Pass the planned outputs to the application wallet in order.
    pub fn outputs(&self) -> &[CreateActionOutput] {
        &self.outputs
    }

    pub fn total_recipient_fee(&self) -> u64 {
        self.total_recipient_fee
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
            message: self.message,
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
    message: BatchMessage,
    payment: BatchPayment,
}

#[derive(Serialize)]
struct BatchPayment {
    tx: Vec<u8>,
    outputs: Vec<InternalizeOutput>,
    description: &'static str,
}

impl<T: Transport> Client<T> {
    /// Quote a shared-ciphertext batch on the configured origin and plan the
    /// recipient outputs under one cap. This slice requires a positive recipient
    /// fee for every submitted recipient and zero operator fees.
    pub async fn prepare_recipient_batch(
        &self,
        message_box: &str,
        batch: &[BatchRecipient<'_>],
        shared_ciphertext: &[u8],
        maximum_payment: u64,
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
        let quote: BatchQuote = self.call("GET", "/permissions/quote", query, None).await?;
        if quote.quotes_by_recipient.len() != recipients.len() {
            return Err(Error::Protocol(
                "batch quote must contain one row per recipient".into(),
            ));
        }
        if !quote.blocked_recipients.is_empty() {
            return Err(invalid("batch includes a blocked recipient"));
        }
        let mut fees = HashMap::with_capacity(recipients.len());
        let mut total = 0_u64;
        for row in quote.quotes_by_recipient {
            if !recipient_set.remove(&row.recipient) || row.message_box != message_box {
                return Err(Error::Protocol(
                    "batch quote does not match the requested scope".into(),
                ));
            }
            if row.delivery_fee != 0
                || row.recipient_fee <= 0
                || !matches!(row.status, PermissionStatus::PaymentRequired)
            {
                return Err(invalid("this batch requires only positive recipient fees"));
            }
            let fee = row.recipient_fee as u64;
            total += fee;
            fees.insert(row.recipient, fee);
        }
        if total > maximum_payment {
            return Err(invalid("batch fees exceed the payment limit"));
        }
        let mut outputs = Vec::with_capacity(recipients.len());
        let mut remittances = Vec::with_capacity(recipients.len());
        for (index, recipient) in recipients.iter().enumerate() {
            let (_, output, remittance) =
                planned_recipient_output(recipient, fees[recipient], index as u32).await?;
            outputs.push(output);
            remittances.push(remittance);
        }
        Ok(RecipientBatchPlan {
            origin: self.origin.origin().ascii_serialization(),
            message: BatchMessage {
                recipients,
                message_box: message_box.to_owned(),
                ids,
                body,
            },
            outputs,
            remittances,
            total_recipient_fee: total,
        })
    }

    /// Submit one prepared batch to the origin that supplied its quote. A
    /// successful result contains the exact submitted recipient/ID pairs.
    pub async fn send_recipient_batch(
        &self,
        batch: &RecipientBatch,
    ) -> Result<Vec<SentMessage>, Error> {
        if batch.origin != self.origin.origin().ascii_serialization() {
            return Err(invalid("batch belongs to a different origin"));
        }
        #[derive(Serialize)]
        struct Request<'a> {
            message: &'a BatchMessage,
            payment: &'a BatchPayment,
        }
        let result: BatchResult = self
            .post(
                "/sendMessage",
                &Request {
                    message: &batch.message,
                    payment: &batch.payment,
                },
            )
            .await?;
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
        if !expected.is_empty() {
            return Err(Error::Protocol(
                "batch result omitted a submitted recipient".into(),
            ));
        }
        Ok(result.results)
    }
}
