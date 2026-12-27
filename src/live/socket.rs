//! Direct Engine.IO v4 WebSocket, default Socket.IO namespace.
use super::*;
use bsv::auth::{transports::Transport, AuthError, AuthMessage, MessageType};
use futures_util::{SinkExt, StreamExt};
use std::sync::Mutex;
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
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

fn namespace(text: &str) -> Result<(), Error> {
    let data: Value = serde_json::from_str(text.strip_prefix("40").ok_or_else(closed)?)?;
    data["sid"].as_str().ok_or_else(closed)?;
    Ok(())
}

pub(super) async fn connect(addr: SocketAddr, pin: String) -> Result<Arc<Socket>, Error> {
    let url = format!("ws://{addr}/socket.io/?EIO=4&transport=websocket");
    let stream = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(failure)?;
    let config = WebSocketConfig {
        max_frame_size: Some(LIMIT),
        max_message_size: Some(LIMIT),
        ..Default::default()
    };
    let (mut ws, _) = client_async_with_config(url, stream, Some(config))
        .await
        .map_err(failure)?;
    let handshake = {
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
