//! Explicit BRC-105 header planning for an authenticated transport adapter.
use crate::{
    invalid, key,
    recipient_payment::{atomic_beef, check_planned_output, payment_script},
    transport::Request,
    Error,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use bsv::{
    primitives::{public_key::PublicKey, random::random_bytes},
    wallet::interfaces::{CreateActionOptions, CreateActionOutput, WalletInterface},
};
use serde_json::json;

/// The signed response's status, identity and headers supplied by the transport.
pub struct PaymentChallenge<'a> {
    pub status: u16,
    pub authenticated_operator: &'a str,
    pub version: &'a str,
    pub satoshis_required: &'a str,
    pub derivation_prefix: &'a str,
    pub transports: Option<&'a str>,
}

impl PaymentChallenge<'_> {
    pub(crate) fn options_for(
        &self,
        request: &Request,
        expected_operator: &str,
        maximum_payment: u64,
    ) -> Result<(u64, bool), Error> {
        key(expected_operator)?;
        let transports = self.transports.unwrap_or("header");
        let offers = |name| transports.split(',').any(|value| value.trim() == name);
        let multipart = request.method == "POST" && offers("multipart");
        if self.status != 402
            || self.authenticated_operator != expected_operator
            || self.version != "1.0"
            || transports.len() > 256
            || !offers("header")
            || !canonical_base64(self.derivation_prefix)
        {
            return Err(invalid("invalid authenticated BRC-105 header challenge"));
        }
        let satoshis = positive_amount(self.satoshis_required)
            .filter(|amount| *amount <= maximum_payment)
            .ok_or_else(|| invalid("BRC-105 price is invalid or exceeds the cap"))?;
        Ok((satoshis, multipart))
    }
}

/// One authorized output and the original request, held together across retry.
pub struct RequestPaymentPlan {
    request: Request,
    operator: String,
    prefix: String,
    suffix: String,
    multipart: bool,
    output: CreateActionOutput,
}

impl RequestPaymentPlan {
    /// Select header mode and enforce the configured operator and cap before
    /// any public-key derivation. Supply a fresh Base64 suffix from the wallet
    /// adapter. The caller retains spending authorization and submission.
    pub async fn prepare(
        request: Request,
        challenge: PaymentChallenge<'_>,
        expected_operator: &str,
        maximum_payment: u64,
        suffix: &str,
        wallet: &impl WalletInterface,
        originator: Option<&str>,
    ) -> Result<Self, Error> {
        let (satoshis, multipart) =
            challenge.options_for(&request, expected_operator, maximum_payment)?;
        if !canonical_base64(suffix) {
            return Err(invalid("invalid BRC-105 derivation suffix"));
        }
        let payee = PublicKey::from_string(expected_operator)
            .map_err(|_| invalid("invalid BRC-105 operator identity"))?;
        let prefix = challenge.derivation_prefix;
        let script = payment_script(wallet, payee, prefix, suffix, originator).await?;
        Ok(Self {
            request,
            operator: expected_operator.to_owned(),
            prefix: prefix.to_owned(),
            suffix: suffix.to_owned(),
            multipart,
            output: CreateActionOutput {
                satoshis,
                locking_script: Some(script),
                output_description: "HTTP request payment".into(),
                custom_instructions: Some(
                    json!({
                        "derivationPrefix": prefix,
                        "derivationSuffix": suffix,
                        "payee": expected_operator,
                    })
                    .to_string(),
                ),
                basket: None,
                tags: None,
            },
        })
    }

    pub fn output(&self) -> &CreateActionOutput {
        &self.output
    }

    pub fn action_description(&self) -> &'static str {
        "BRC-105 HTTP request payment"
    }

    pub fn action_options(&self) -> CreateActionOptions {
        CreateActionOptions {
            no_send: Some(true).into(),
            randomize_outputs: Some(false).into(),
            accept_delayed_broadcast: Some(false).into(),
            ..Default::default()
        }
    }

    /// Bind the approved Atomic BEEF to output zero before producing the header.
    pub fn bind(self, transaction: &[u8]) -> Result<BoundRequestPayment, Error> {
        let beef = atomic_beef(transaction)?;
        check_planned_output(&beef, 0, &self.output)?;
        Ok(BoundRequestPayment {
            request: self.request,
            operator: self.operator,
            satoshis: self.output.satoshis,
            permits_multipart: self.multipart,
            header: json!({
                "derivationPrefix": self.prefix,
                "derivationSuffix": self.suffix,
                "transaction": STANDARD.encode(transaction),
            })
            .to_string(),
        })
    }
}

pub struct BoundRequestPayment {
    request: Request,
    operator: String,
    satoshis: u64,
    permits_multipart: bool,
    header: String,
}

impl BoundRequestPayment {
    /// Use the unchanged request and header on the original authenticated peer.
    pub fn request(&self) -> &Request {
        &self.request
    }

    pub fn header(&self) -> (&'static str, &str) {
        ("x-bsv-payment", &self.header)
    }

    /// Encode the BRC-118 JSON application body and payment as an exact, bounded
    /// frame. The adapter must sign both these bytes and the full Content-Type.
    pub fn multipart(&self) -> Result<MultipartRequestPayment<'_>, Error> {
        self.multipart_with_type("application/json")
    }

    pub(crate) fn multipart_with_type(
        &self,
        media: &'static str,
    ) -> Result<MultipartRequestPayment<'_>, Error> {
        const MAX_BODY: usize = 4 * 1024 * 1024;
        if !self.permits_multipart {
            return Err(invalid(
                "the bound request does not offer multipart payment",
            ));
        }
        let body = self.request.body.as_deref().unwrap_or_default();
        let boundary = format!(
            "bsv-payment-{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes(24))
        );
        let delimiter = format!("--{boundary}");
        let payment_part = format!(
            "{delimiter}\r\nContent-Disposition: form-data; name=\"x-bsv-payment\"\r\nContent-Type: application/json\r\n\r\n{}\r\n",
            self.header
        );
        let body_part = format!(
            "{delimiter}\r\nContent-Disposition: form-data; name=\"body\"\r\nContent-Type: {media}\r\n\r\n"
        );
        let closing = format!("{delimiter}--\r\n");
        let length = payment_part.len()
            + closing.len()
            + self
                .request
                .body
                .as_ref()
                .map_or(0, |_| body_part.len() + body.len() + 2);
        if length > MAX_BODY
            || body
                .windows(delimiter.len())
                .any(|bytes| bytes == delimiter.as_bytes())
            || self.header.contains(&delimiter)
        {
            return Err(invalid(
                "multipart payment exceeds its bounds or collides with its boundary",
            ));
        }
        let mut bytes = Vec::with_capacity(length);
        bytes.extend_from_slice(payment_part.as_bytes());
        if self.request.body.is_some() {
            bytes.extend_from_slice(body_part.as_bytes());
            bytes.extend_from_slice(body);
            bytes.extend_from_slice(b"\r\n");
        }
        bytes.extend_from_slice(closing.as_bytes());
        Ok(MultipartRequestPayment {
            request: &self.request,
            content_type: format!("multipart/form-data; boundary={boundary}"),
            body: bytes,
        })
    }

    /// Check the receipt independently of the application response status.
    pub fn validate_receipt(&self, authenticated_operator: &str, paid: &str) -> Result<(), Error> {
        if authenticated_operator != self.operator || positive_amount(paid) != Some(self.satoshis) {
            return Err(invalid("BRC-105 receipt does not match the bound payment"));
        }
        Ok(())
    }
}

pub struct MultipartRequestPayment<'a> {
    pub request: &'a Request,
    pub content_type: String,
    pub body: Vec<u8>,
}

fn canonical_base64(value: &str) -> bool {
    !value.is_empty()
        && STANDARD
            .decode(value)
            .is_ok_and(|bytes| STANDARD.encode(bytes) == value)
}

pub(crate) fn positive_amount(value: &str) -> Option<u64> {
    if value.starts_with('0') || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value
        .parse()
        .ok()
        .filter(|amount| (1..=9_007_199_254_740_991).contains(amount))
}
