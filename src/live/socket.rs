//! Engine.IO 4 direct and upgraded WebSocket, default Socket.IO namespace, authMessage only.
use super::*;
use bsv::auth::{transports::Transport, AuthError, AuthMessage, MessageType};
use futures_util::{SinkExt, StreamExt};
use std::sync::Mutex;
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::{
    rustls::{
        pki_types::{CertificateDer, ServerName},
        ClientConfig, RootCertStore,
    },
    TlsConnector,
};

const LIMIT: usize = 1_048_576;

pub(super) struct Socket {
    incoming: Mutex<Option<mpsc::Receiver<AuthMessage>>>,
    outgoing: mpsc::Sender<String>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[async_trait::async_trait]
impl Transport for Socket {
    async fn send(&self, message: AuthMessage) -> Result<(), AuthError> {
        let frame = format!("42{}", json!(["authMessage", message]));
        if frame.len() > LIMIT {
            return Err(AuthError::TransportError(
                "Socket.IO frame exceeds limit".into(),
            ));
        }
        self.outgoing
            .send(frame)
            .await
            .map_err(|_| AuthError::TransportNotConnected("Socket.IO closed".into()))
    }
    fn subscribe(&self) -> mpsc::Receiver<AuthMessage> {
        self.incoming
            .lock()
            .unwrap()
            .take()
            .expect("one SDK peer per connection")
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

fn open_packet(text: &str) -> Result<Value, Error> {
    let data: Value = serde_json::from_str(text.strip_prefix('0').ok_or_else(closed)?)?;
    let sid = data["sid"].as_str().ok_or_else(closed)?;
    if sid.is_empty()
        || sid.len() > 128
        || !sid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(closed());
    }
    Ok(data)
}

async fn poll(response: reqwest::Response) -> Result<String, Error> {
    if response.status() != 200 {
        return Err(closed());
    }
    let mut res = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(failure)? {
        if bytes.len() + chunk.len() > 16384 {
            return Err(Error::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(failure)
}

async fn start_polling(addr: SocketAddr, tls: Option<&ClientConfig>) -> Result<Value, Error> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    if let Some(config) = tls {
        builder = builder.use_preconfigured_tls(config.clone())
    }
    let http = builder.build().map_err(failure)?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    let url = format!("{scheme}://{addr}/socket.io/?EIO=4&transport=polling");
    let open = open_packet(&poll(http.get(&url).send().await.map_err(failure)?).await?)?;
    if !open["upgrades"]
        .as_array()
        .is_some_and(|list| list.iter().any(|v| v == "websocket"))
    {
        return Err(closed());
    }
    let url = format!("{url}&sid={}", open["sid"].as_str().ok_or_else(closed)?);
    let response = http
        .post(&url)
        .body("40")
        .header("content-type", "text/plain;charset=UTF-8")
        .send()
        .await
        .map_err(failure)?;
    if poll(response).await? != "ok" {
        return Err(closed());
    }
    namespace(&poll(http.get(url).send().await.map_err(failure)?).await?)?;
    Ok(open)
}

fn namespace(text: &str) -> Result<(), Error> {
    let data: Value = serde_json::from_str(text.strip_prefix("40").ok_or_else(closed)?)?;
    data["sid"].as_str().ok_or_else(closed)?;
    Ok(())
}

pub(super) async fn connect(
    addr: SocketAddr,
    pin: String,
    mode: &LiveTransport,
) -> Result<Arc<Socket>, Error> {
    let tls = if let LiveTransport::TlsUpgrade { root_der } = mode {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(root_der.clone()))
            .map_err(failure)?;
        Some(
            ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    } else {
        None
    };
    let polling = if matches!(mode, LiveTransport::Direct) {
        None
    } else {
        Some(start_polling(addr, tls.as_ref()).await?)
    };
    let mut url = format!(
        "{}://{addr}/socket.io/?EIO=4&transport=websocket",
        if tls.is_some() { "wss" } else { "ws" }
    );
    if let Some(open) = &polling {
        url.push_str("&sid=");
        url.push_str(open["sid"].as_str().ok_or_else(closed)?);
    }
    let tcp = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(failure)?;
    let stream: Box<dyn Stream> = if let Some(config) = tls {
        Box::new(
            TlsConnector::from(Arc::new(config))
                .connect(ServerName::IpAddress(addr.ip().into()), tcp)
                .await
                .map_err(failure)?,
        )
    } else {
        Box::new(tcp)
    };
    let config = WebSocketConfig {
        max_frame_size: Some(LIMIT),
        max_message_size: Some(LIMIT),
        ..Default::default()
    };
    let (mut ws, _) = client_async_with_config(url, stream, Some(config))
        .await
        .map_err(failure)?;
    let handshake = if let Some(open) = polling {
        ws.send(Message::Text("2probe".into()))
            .await
            .map_err(failure)?;
        if !matches!(ws.next().await,Some(Ok(Message::Text(text))) if text=="3probe") {
            return Err(closed());
        }
        ws.send(Message::Text("5".into())).await.map_err(failure)?;
        open
    } else {
        let Some(Ok(Message::Text(open))) = ws.next().await else {
            return Err(closed());
        };
        let data = open_packet(&open)?;
        ws.send(Message::Text("40".into())).await.map_err(failure)?;
        let Some(Ok(Message::Text(connected))) = ws.next().await else {
            return Err(closed());
        };
        namespace(&connected)?;
        data
    };
    let heartbeat = handshake["pingInterval"]
        .as_u64()
        .and_then(|n| n.checked_add(handshake["pingTimeout"].as_u64()?))
        .filter(|v| (1..=120000).contains(v))
        .ok_or_else(closed)?;
    let (tx, incoming) = mpsc::channel(16);
    let (outgoing, mut rx) = mpsc::channel(16);
    let task = tokio::spawn(async move {
        let interval = Duration::from_millis(heartbeat);
        let mut deadline = tokio::time::Instant::now() + interval;
        loop {
            let packet = tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                message = rx.recv() => match message {
                    Some(text) => text,
                    None => break,
                },
                frame = ws.next() => match frame {
                    Some(Ok(Message::Text(text))) if text == "2" => {
                        deadline = tokio::time::Instant::now() + interval;
                        "3".to_owned()
                    }
                    Some(Ok(Message::Text(text))) => {
                        let Some(body) = text.strip_prefix("42") else { break };
                        let Ok((event, msg)) = serde_json::from_str::<(String, AuthMessage)>(body)
                            else { break };
                        if event != "authMessage" || msg.identity_key != pin
                            || !matches!(msg.message_type, MessageType::InitialResponse | MessageType::General)
                            || tx.try_send(msg).is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    _ => break,
                }
            };
            if !matches!(
                tokio::time::timeout_at(deadline, ws.send(Message::Text(packet))).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    });
    Ok(Arc::new(Socket {
        incoming: Mutex::new(Some(incoming)),
        outgoing,
        task,
    }))
}

impl Socket {
    pub(super) async fn disconnected(&self) {
        self.outgoing.closed().await
    }
}
