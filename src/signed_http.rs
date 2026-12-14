//! A fixed-origin BRC-104 HTTP exchange using the SDK's BRC-103 Peer.
use crate::{
    transport::{Request, Response},
    Error,
};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use bsv::{
    auth::{
        transports::{http::*, Transport},
        AuthError, AuthMessage, MessageType, Peer,
    },
    primitives::random::random_bytes,
    wallet::interfaces::WalletInterface,
};
use reqwest::{header::HeaderMap, Client as HttpClient, Url};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SIGNED_HEADER_BYTES: usize = 32 * 1024;

#[derive(Clone)]
pub(crate) struct WireRequest {
    pub request: Request,
    pub headers: Vec<(&'static str, String)>,
}

impl WireRequest {
    pub fn json(request: Request) -> Self {
        let headers = if request.body.is_some() {
            vec![("content-type", "application/json".into())]
        } else {
            vec![]
        };
        Self { request, headers }
    }

    fn frame(&self, nonce: &[u8]) -> Vec<u8> {
        let mut frame = nonce.to_vec();
        field(&mut frame, Some(self.request.method.as_bytes()));
        field(&mut frame, Some(self.request.url.path().as_bytes()));
        let query = self
            .request
            .url
            .query()
            .filter(|query| !query.is_empty())
            .map(|query| format!("?{query}"));
        field(&mut frame, query.as_deref().map(str::as_bytes));
        integer(&mut frame, self.headers.len() as u64);
        for (name, value) in &self.headers {
            field(&mut frame, Some(name.as_bytes()));
            field(&mut frame, Some(value.as_bytes()));
        }
        field(&mut frame, self.request.body.as_deref());
        frame
    }
}

pub(crate) struct SignedResponse {
    pub response: Response,
    pub headers: Vec<(String, String)>,
}

impl SignedResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn frame(&self, nonce: &[u8]) -> Vec<u8> {
        let mut frame = nonce.to_vec();
        integer(&mut frame, u64::from(self.response.status));
        integer(&mut frame, self.headers.len() as u64);
        for (name, value) in &self.headers {
            field(&mut frame, Some(name.as_bytes()));
            field(&mut frame, Some(value.as_bytes()));
        }
        field(
            &mut frame,
            (!self.response.body.is_empty()).then_some(self.response.body.as_slice()),
        );
        frame
    }
}

pub(crate) struct FixedAuthHttp {
    client: HttpClient,
    origin: Url,
    operator: String,
    timeout: Duration,
}

impl FixedAuthHttp {
    pub fn new(origin: Url, operator: String, timeout: Duration) -> Result<Self, Error> {
        let client = HttpClient::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(auth_error)?;
        Ok(Self {
            client,
            origin,
            operator,
            timeout,
        })
    }

    pub fn operator(&self) -> &str {
        &self.operator
    }

    pub async fn request<W>(
        &self,
        wallet: Arc<W>,
        wire: WireRequest,
    ) -> Result<SignedResponse, Error>
    where
        W: WalletInterface + 'static,
    {
        if wire.request.url.origin() != self.origin.origin()
            || !wire.request.url.username().is_empty()
            || wire.request.url.password().is_some()
            || wire
                .request
                .url
                .query()
                .is_some_and(|query| query.len() > 8192)
            || wire.request.url.path().len() > 8192
            || wire.request.url.fragment().is_some()
            || wire
                .request
                .body
                .as_deref()
                .is_some_and(|body| body.len() > MAX_REQUEST_BYTES)
            || wire
                .headers
                .iter()
                .map(|(name, value)| name.len() + value.len())
                .sum::<usize>()
                > MAX_SIGNED_HEADER_BYTES
        {
            return Err(crate::invalid(
                "authenticated request exceeds origin or transport bounds",
            ));
        }
        let nonce = random_bytes(32);
        let (tx, rx) = mpsc::channel(4);
        let transport = Arc::new(Exchange {
            client: self.client.clone(),
            origin: self.origin.clone(),
            request: wire,
            response: Mutex::new(None),
            nonce,
            tx,
            rx: Mutex::new(Some(rx)),
        });
        let peer = Peer::new(wallet, transport.clone());
        let mut responses = peer
            .on_general_message()
            .ok_or_else(|| auth_error("SDK peer has no response stream"))?;
        tokio::time::timeout(self.timeout, async {
            let session = peer
                .get_authenticated_session(&self.operator)
                .await
                .map_err(auth_error)?;
            if session.peer_identity_key != self.operator {
                return Err(auth_error("unexpected authenticated server identity"));
            }
            peer.send_message(&self.operator, transport.request.frame(&transport.nonce))
                .await
                .map_err(auth_error)?;
            let (sender, frame) = responses
                .recv()
                .await
                .ok_or_else(|| auth_error("SDK peer closed the response stream"))?;
            let response = transport
                .response
                .lock()
                .map_err(auth_error)?
                .take()
                .ok_or_else(|| auth_error("missing HTTP response"))?;
            if sender != self.operator || frame != response.frame(&transport.nonce) {
                return Err(auth_error("signed response does not match the request"));
            }
            Ok(response)
        })
        .await
        .map_err(|_| Error::Timeout)?
    }
}

struct Exchange {
    client: HttpClient,
    origin: Url,
    request: WireRequest,
    nonce: Vec<u8>,
    response: Mutex<Option<SignedResponse>>,
    tx: mpsc::Sender<AuthMessage>,
    rx: Mutex<Option<mpsc::Receiver<AuthMessage>>>,
}

#[async_trait]
impl Transport for Exchange {
    async fn send(&self, message: AuthMessage) -> Result<(), AuthError> {
        let response = match message.message_type {
            MessageType::InitialRequest => {
                let endpoint = self
                    .origin
                    .join("/.well-known/auth")
                    .map_err(transport_error)?;
                let response = self
                    .client
                    .post(endpoint)
                    .json(&message)
                    .send()
                    .await
                    .map_err(transport_error)?;
                if !response.status().is_success() {
                    return Err(transport_error("auth handshake failed"));
                }
                serde_json::from_slice(&limited_body(response, 64 * 1024).await?)
                    .map_err(transport_error)?
            }
            MessageType::General => self.send_general(&message).await?,
            _ => {
                return Err(transport_error(
                    "certificate exchange is unavailable in this adapter",
                ))
            }
        };
        self.tx.send(response).await.map_err(transport_error)
    }

    fn subscribe(&self) -> mpsc::Receiver<AuthMessage> {
        self.rx
            .lock()
            .expect("SDK subscribes outside other calls")
            .take()
            .expect("SDK subscribes once")
    }
}

impl Exchange {
    async fn send_general(&self, message: &AuthMessage) -> Result<AuthMessage, AuthError> {
        if message.payload.as_deref() != Some(self.request.frame(&self.nonce).as_slice()) {
            return Err(transport_error("SDK signed a different request"));
        }
        let request = &self.request.request;
        let method =
            reqwest::Method::from_bytes(request.method.as_bytes()).map_err(transport_error)?;
        let request_id = STANDARD.encode(&self.nonce);
        let mut outgoing = self
            .client
            .request(method, request.url.clone())
            .header(HEADER_AUTH_VERSION, &message.version)
            .header(HEADER_IDENTITY_KEY, &message.identity_key)
            .header(
                HEADER_NONCE,
                message
                    .nonce
                    .as_ref()
                    .ok_or_else(|| transport_error("missing SDK request nonce"))?,
            )
            .header(
                HEADER_YOUR_NONCE,
                message
                    .your_nonce
                    .as_ref()
                    .ok_or_else(|| transport_error("missing peer session nonce"))?,
            )
            .header(
                HEADER_SIGNATURE,
                encode_hex(
                    message
                        .signature
                        .as_deref()
                        .ok_or_else(|| transport_error("missing SDK request signature"))?,
                ),
            )
            .header(HEADER_REQUEST_ID, &request_id);
        for (name, value) in &self.request.headers {
            outgoing = outgoing.header(*name, value);
        }
        if let Some(body) = &request.body {
            outgoing = outgoing.body(body.clone());
        }
        let response = outgoing.send().await.map_err(transport_error)?;
        let headers = response.headers();
        if one(headers, HEADER_REQUEST_ID)? != request_id
            || headers.contains_key(HEADER_REQUESTED_CERTIFICATES)
        {
            return Err(transport_error(
                "unexpected authenticated response metadata",
            ));
        }
        let mut reply = AuthMessage {
            version: one(headers, HEADER_AUTH_VERSION)?.to_owned(),
            message_type: MessageType::General,
            identity_key: one(headers, HEADER_IDENTITY_KEY)?.to_owned(),
            nonce: Some(one(headers, HEADER_NONCE)?.to_owned()),
            your_nonce: Some(one(headers, HEADER_YOUR_NONCE)?.to_owned()),
            signature: Some(decode_hex(one(headers, HEADER_SIGNATURE)?)?),
            initial_nonce: None,
            certificates: None,
            requested_certificates: None,
            payload: None,
        };
        let signed = signed_headers(headers)?;
        let status = response.status().as_u16();
        let body = limited_body(response, MAX_RESPONSE_BYTES).await?;
        let response = SignedResponse {
            response: Response { status, body },
            headers: signed,
        };
        reply.payload = Some(response.frame(&self.nonce));
        *self.response.lock().map_err(transport_error)? = Some(response);
        Ok(reply)
    }
}

async fn limited_body(mut response: reqwest::Response, cap: usize) -> Result<Vec<u8>, AuthError> {
    let mut body = Vec::new();
    while let Some(bytes) = response.chunk().await.map_err(transport_error)? {
        if bytes.len() > cap - body.len() {
            return Err(transport_error("HTTP response exceeds limit"));
        }
        body.extend_from_slice(&bytes);
    }
    Ok(body)
}

fn one<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, AuthError> {
    let mut values = headers.get_all(name).iter();
    let first = values
        .next()
        .ok_or_else(|| transport_error("missing signed HTTP metadata"))?;
    if values.next().is_some() {
        return Err(transport_error("duplicate signed HTTP metadata"));
    }
    first.to_str().map_err(transport_error)
}

fn signed_headers(headers: &HeaderMap) -> Result<Vec<(String, String)>, AuthError> {
    let mut result = Vec::new();
    let mut size = 0;
    for name in headers.keys().map(reqwest::header::HeaderName::as_str) {
        if name == "authorization" || name.starts_with("x-bsv-") && !name.starts_with("x-bsv-auth")
        {
            let value = one(headers, name)?;
            size += name.len() + value.len();
            if size > MAX_SIGNED_HEADER_BYTES || result.len() >= 128 {
                return Err(transport_error("signed response headers exceed limits"));
            }
            result.push((name.to_owned(), value.to_owned()));
        }
    }
    // The pinned TS response signature orders lower-case HTTP tokens with localeCompare.
    fn order(name: &str) -> impl Iterator<Item = Option<usize>> + '_ {
        const ORDER: &[u8] = b"_-!.'*&#%\x60^+|~$0123456789abcdefghijklmnopqrstuvwxyz";
        name.bytes()
            .map(|byte| ORDER.iter().position(|&member| member == byte))
    }
    result.sort_by(|a, b| order(&a.0).cmp(order(&b.0)));
    Ok(result)
}

fn integer(out: &mut Vec<u8>, value: u64) {
    match value {
        0..=252 => out.push(value as u8),
        253..=65535 => {
            out.push(0xfd);
            out.extend_from_slice(&(value as u16).to_le_bytes());
        }
        65536..=4294967295 => {
            out.push(0xfe);
            out.extend_from_slice(&(value as u32).to_le_bytes());
        }
        _ => {
            out.push(0xff);
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
}

fn field(out: &mut Vec<u8>, bytes: Option<&[u8]>) {
    match bytes {
        Some(bytes) => {
            integer(out, bytes.len() as u64);
            out.extend_from_slice(bytes);
        }
        None => integer(out, u64::MAX),
    }
}

fn transport_error(_: impl std::fmt::Display) -> AuthError {
    AuthError::TransportError("fixed-origin authenticated HTTP exchange failed".into())
}

fn auth_error(error: impl std::fmt::Display) -> Error {
    Error::Authentication(error.to_string())
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        result.push(char::from(HEX[(byte >> 4) as usize]));
        result.push(char::from(HEX[(byte & 15) as usize]));
    }
    result
}

fn decode_hex(bytes: &str) -> Result<Vec<u8>, AuthError> {
    if bytes.is_empty() || bytes.len() > 2048 || !bytes.len().is_multiple_of(2) {
        return Err(transport_error("invalid signature encoding"));
    }
    fn digit(byte: u8) -> Result<u8, AuthError> {
        match byte {
            b'0'..=b'9' => Ok(byte - b'0'),
            b'a'..=b'f' => Ok(byte - b'a' + 10),
            b'A'..=b'F' => Ok(byte - b'A' + 10),
            _ => Err(transport_error("invalid signature encoding")),
        }
    }
    bytes
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| Ok(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}
