//! Typed MessageBox wire client. See README for authentication interoperability limits.
//! Applications own encryption, wallet actions, acknowledgement and retries.
#[cfg(feature = "experimental-auth")]
pub mod paid_auth_fetch;
mod recipient_batch;
mod recipient_payment;
pub mod request_payment;
#[cfg(feature = "experimental-auth")]
mod signed_http;
mod single_payment;
pub mod transport;
pub mod types;
pub use bsv;
pub use recipient_batch::{
    BatchDeliveryStatus, BatchFeeTotals, BatchRecipient, LegacyBatchResult, RecipientBatch,
    RecipientBatchPlan,
};
pub use recipient_payment::{RecipientPayment, RecipientPaymentPlan};
use serde::{de::DeserializeOwned, Serialize};
pub use single_payment::{LegacySinglePayment, LegacySinglePaymentPlan};
use transport::{Request, Transport};
pub use types::*;
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("authentication transport failed: {0}")]
    Authentication(String),
    #[error("request timed out; a write may already have completed")]
    Timeout,
    #[error("HTTP {status}")]
    Http {
        status: u16,
        error: Option<ServerError>,
        body: Vec<u8>,
    },
    #[error("JSON response or request is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("response exceeds client decoding limit")]
    ResponseTooLarge,
    #[error("wallet failed: {0}")]
    Wallet(String),
    #[cfg(feature = "experimental-auth")]
    #[error("request payment {transaction_id} requires reconciliation")]
    RequestPaymentOutcomeUnknown { transaction_id: String },
    #[error("the recipient wallet did not accept the payment")]
    PaymentNotAccepted,
    #[error("unexpected response: {0}")]
    Protocol(String),
}
/// A caller-selected origin; no production endpoint is implicit.
pub struct Client<T> {
    origin: Url,
    transport: T,
    max_response_bytes: usize,
}
impl<T: Transport> Client<T> {
    pub fn new(origin: &str, transport: T) -> Result<Self, Error> {
        Ok(Self {
            origin: Self::parse_origin(origin)?,
            transport,
            max_response_bytes: 8 * 1024 * 1024,
        })
    }
    /// Limit decoding after transport buffering; the SDK does not expose a streaming cap.
    pub(crate) fn parse_origin(origin: &str) -> Result<Url, Error> {
        let url = Url::parse(origin).map_err(|e| Error::InvalidInput(e.to_string()))?;
        let local = match url.host() {
            Some(url::Host::Domain("localhost")) => true,
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        if !(url.scheme() == "https" || url.scheme() == "http" && local)
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err(invalid("origin must be HTTPS (or loopback HTTP), without credentials, path, query or fragment"));
        }
        Ok(url)
    }

    pub fn with_response_limit(mut self, bytes: usize) -> Self {
        self.max_response_bytes = bytes;
        self
    }
    async fn call<R: DeserializeOwned>(
        &self,
        method: &'static str,
        path: &str,
        query: Vec<(&str, String)>,
        body: Option<Vec<u8>>,
    ) -> Result<R, Error> {
        let request = self.request(method, path, query, body)?;
        self.decode(self.transport.execute(request).await?)
    }

    fn request(
        &self,
        method: &'static str,
        path: &str,
        query: Vec<(&str, String)>,
        body: Option<Vec<u8>>,
    ) -> Result<Request, Error> {
        let mut url = self
            .origin
            .join(path)
            .map_err(|e| invalid(&e.to_string()))?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(Request { url, method, body })
    }

    fn decode<R: DeserializeOwned>(&self, response: transport::Response) -> Result<R, Error> {
        if response.body.len() > self.max_response_bytes {
            return Err(Error::ResponseTooLarge);
        }
        if !(200..300).contains(&response.status) {
            return Err(Error::Http {
                status: response.status,
                error: serde_json::from_slice(&response.body).ok(),
                body: response.body,
            });
        }
        Ok(serde_json::from_slice(&response.body)?)
    }
    async fn post<B: Serialize, R: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<R, Error> {
        self.call("POST", path, vec![], Some(serde_json::to_vec(body)?))
            .await
    }
    pub async fn send(&self, request: &SendRequest) -> Result<SendResponse, Error> {
        self.send_message(&request.message, None::<&RecipientPayment>, None)
            .await
    }

    /// Submit a caller-prepared single-recipient fee with no operator fee.
    pub async fn send_with_recipient_payment(
        &self,
        request: &SendRequest,
        payment: &RecipientPayment,
    ) -> Result<SendResponse, Error> {
        if !payment
            .recipient
            .eq_ignore_ascii_case(&request.message.recipient)
        {
            return Err(invalid(
                "message recipient does not match the payment output",
            ));
        }
        self.send_message(&request.message, Some(payment), None)
            .await
    }

    async fn send_message<P: Serialize>(
        &self,
        m: &Message,
        payment: Option<&P>,
        expected_operator: Option<&str>,
    ) -> Result<SendResponse, Error> {
        validate_outgoing_message(m)?;
        #[derive(Serialize)]
        struct Body<'a, P> {
            message: &'a Message,
            #[serde(skip_serializing_if = "Option::is_none")]
            payment: Option<&'a P>,
        }
        let body = Body {
            message: m,
            payment,
        };
        let response: SendResponse = if let Some(operator) = expected_operator {
            let request = self.request(
                "POST",
                "/sendMessage",
                vec![],
                Some(serde_json::to_vec(&body)?),
            )?;
            let (response, signer) = self.transport.execute_with_identity(request).await?;
            let result = self.decode(response)?;
            if signer.as_deref() != Some(operator) {
                return Err(Error::Protocol(
                    "send response operator does not match the quote".into(),
                ));
            }
            result
        } else {
            self.post("/sendMessage", &body).await?
        };
        if response.results.len() != 1
            || !response.results[0]
                .recipient
                .eq_ignore_ascii_case(&m.recipient)
            || response.results[0].message_id != m.message_id
        {
            return Err(Error::Protocol(
                "send result does not match recipient and message ID".into(),
            ));
        }
        Ok(response)
    }
    pub async fn list(&self, request: &ListRequest) -> Result<ListResponse, Error> {
        exact(&request.message_box, 128)?;
        pagination(request.limit, request.offset, 1000)?;
        if let Some(id) = &request.message_id {
            exact(id, 256)?;
        }
        let response: ListResponse = self.post("/listMessages", request).await?;
        if response.limit == 0
            || response.limit > request.limit.unwrap_or(1000)
            || response.offset != request.offset.unwrap_or(0)
            || response.messages.len() > response.limit as usize
            || response.next_offset != response.offset + response.messages.len() as u32
            || response.has_more && response.messages.is_empty()
        {
            return Err(Error::Protocol("invalid list pagination".into()));
        }
        Ok(response)
    }
    pub async fn acknowledge(&self, request: &AckRequest) -> Result<AckResponse, Error> {
        if request.message_ids.is_empty() || request.message_ids.len() > 1000 {
            return Err(invalid("ack requires 1..=1000 IDs"));
        }
        for id in &request.message_ids {
            exact(id, 256)?;
        }
        self.post("/acknowledgeMessage", request).await
    }
    pub async fn register_device(
        &self,
        request: &RegisterDeviceRequest,
    ) -> Result<RegisterDeviceResponse, Error> {
        if request.fcm_token.trim().is_empty() || request.fcm_token.len() > 500 {
            return Err(invalid("invalid device token length"));
        }
        if request.device_id.as_ref().is_some_and(|id| id.len() > 255) {
            return Err(invalid("device ID exceeds 255 bytes"));
        }
        self.post("/registerDevice", request).await
    }
    pub async fn devices(&self, page: &Pagination) -> Result<DevicesResponse, Error> {
        self.call(
            "GET",
            "/devices",
            pagination(page.limit, page.offset, 100)?,
            None,
        )
        .await
    }
    pub async fn set_permission(
        &self,
        request: &SetPermissionRequest,
    ) -> Result<SetPermissionResponse, Error> {
        exact(&request.message_box, 128)?;
        if let Some(sender) = &request.sender {
            key(sender)?;
        }
        if request.recipient_fee < -1 {
            return Err(invalid("recipientFee must be -1..=2147483647"));
        }
        self.post("/permissions/set", request).await
    }
    pub async fn permission(
        &self,
        message_box: &str,
        sender: Option<&str>,
    ) -> Result<PermissionResponse, Error> {
        exact(message_box, 128)?;
        let mut q = vec![("messageBox", message_box.to_owned())];
        if let Some(sender) = sender {
            key(sender)?;
            q.push(("sender", sender.to_owned()));
        }
        self.call("GET", "/permissions/get", q, None).await
    }
    pub async fn permissions(
        &self,
        request: &ListPermissionsRequest,
    ) -> Result<PermissionsResponse, Error> {
        let mut q = pagination(request.page.limit, request.page.offset, 100)?;
        if let Some(name) = &request.message_box {
            exact(name, 128)?;
            q.push(("messageBox", name.clone()));
        }
        if let Some(order) = request.created_at_order {
            q.push((
                "createdAtOrder",
                match order {
                    SortOrder::Asc => "asc",
                    SortOrder::Desc => "desc",
                }
                .into(),
            ));
        }
        self.call("GET", "/permissions/list", q, None).await
    }
    /// Read-only single-recipient quote; never authorizes a payment.
    pub async fn quote(&self, recipient: &str, message_box: &str) -> Result<QuoteResponse, Error> {
        key(recipient)?;
        exact(message_box, 128)?;
        let response: QuoteResponse = self
            .call(
                "GET",
                "/permissions/quote",
                vec![
                    ("recipient", recipient.to_owned()),
                    ("messageBox", message_box.to_owned()),
                ],
                None,
            )
            .await?;
        if response.quote.recipient_fee < -1 || response.quote.delivery_fee > i32::MAX as u32 {
            return Err(Error::Protocol("invalid quote fee".into()));
        }
        Ok(response)
    }
}
fn validate_outgoing_message(message: &Message) -> Result<(), Error> {
    key(&message.recipient)?;
    exact(&message.message_box, 128)?;
    exact(&message.message_id, 256)?;
    if message.body.len() > 4 * 1024 * 1024 {
        return Err(invalid("body exceeds 4 MiB"));
    }
    Ok(())
}

fn invalid(message: &str) -> Error {
    Error::InvalidInput(message.into())
}
fn exact(s: &str, max: usize) -> Result<(), Error> {
    if s.is_empty() || s.len() > max || s.trim() != s || s.chars().any(char::is_control) {
        return Err(invalid(
            "text must be exact, bounded, nonempty and control-free",
        ));
    }
    Ok(())
}
fn key(s: &str) -> Result<(), Error> {
    if s.len() != 66
        || !(s.starts_with("02") || s.starts_with("03"))
        || !s.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid("expected compressed public key hex"));
    }
    bsv::primitives::public_key::PublicKey::from_string(s)
        .map_err(|_| invalid("invalid public key"))?;
    Ok(())
}
fn pagination(
    limit: Option<u32>,
    offset: Option<u32>,
    max: u32,
) -> Result<Vec<(&'static str, String)>, Error> {
    if limit.is_some_and(|n| n == 0 || n > max) || offset.is_some_and(|n| n > 100_000) {
        return Err(invalid("pagination out of bounds"));
    }
    let mut q = vec![];
    if let Some(n) = limit {
        q.push(("limit", n.to_string()));
    }
    if let Some(n) = offset {
        q.push(("offset", n.to_string()));
    }
    Ok(q)
}

#[cfg(feature = "experimental-auth")]
impl Client<transport::AuthTransport> {
    /// Reset SDK authentication/connection state while keeping this client's
    /// origin, wallet, timeout and response limit. No request is sent or retried.
    /// Call explicitly after a connection failure, then choose the next operation;
    /// do not blindly repeat a write whose outcome is uncertain.
    pub fn reconnect(&mut self) {
        self.transport.reconnect();
    }
}
