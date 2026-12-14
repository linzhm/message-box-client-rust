//! Opt-in free live delivery for a pinned loopback MessageBox.
//! The SDK owns session negotiation, authentication and body encryption.
mod socket;
use crate::{exact, invalid, key, Error};
use base64::{engine::general_purpose::STANDARD, Engine};
use bsv::{
    auth::Peer,
    primitives::public_key::PublicKey,
    wallet::{
        interfaces::{DecryptArgs, EncryptArgs, GetPublicKeyArgs, WalletInterface},
        types::{Counterparty, CounterpartyType, Protocol},
    },
};
use serde_json::{json, Value};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot};

fn closed() -> Error {
    Error::Authentication("live connection closed".into())
}
fn failure(_: impl std::fmt::Display) -> Error {
    closed()
}

const WAIT: Duration = Duration::from_secs(10);
fn protocol() -> Protocol {
    Protocol {
        security_level: 1,
        protocol: "messagebox".into(),
    }
}
fn other(identity: &str) -> Result<Counterparty, Error> {
    key(identity)?;
    Ok(Counterparty {
        counterparty_type: CounterpartyType::Other,
        public_key: Some(PublicKey::from_string(identity).map_err(failure)?),
    })
}

/// Loopback transport selection. TLS trusts only the supplied DER root.
#[derive(Clone)]
pub enum LiveTransport {
    Direct,
    PollingUpgrade,
    TlsUpgrade { root_der: Vec<u8> },
}

/// A decrypted event from one joined inbox. A new Joined means there may
/// be missed deliveries, which the caller can reconcile using HTTP list.
#[derive(Debug, PartialEq, Eq)]
pub enum LiveEvent {
    Joined,
    Message {
        message_box: String,
        sender: String,
        message_id: String,
        body: String,
    },
}

struct Outbound {
    name: String,
    recipient: String,
    id: String,
    body: String,
    done: oneshot::Sender<Result<(), Error>>,
}

/// One pinned loopback origin, identity and set of free rooms. The listener survives
/// transport reconnects. An interrupted send is never automatically repeated.
pub struct LiveRoom {
    names: Vec<String>,
    events: mpsc::Receiver<LiveEvent>,
    commands: mpsc::Sender<Outbound>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for LiveRoom {
    fn drop(&mut self) {
        self.task.abort()
    }
}

struct Profile<W: WalletInterface> {
    addr: SocketAddr,
    pin: String,
    identity: String,
    names: Vec<String>,
    transport: LiveTransport,
    wallet: Arc<W>,
}

struct Session<W: WalletInterface> {
    socket: Arc<socket::Socket>,
    early: Vec<LiveEvent>,
    peer: Peer<Arc<W>>,
    messages: mpsc::Receiver<(String, Vec<u8>)>,
    pin: String,
}

impl<W: WalletInterface + 'static> Session<W> {
    async fn emit(&self, name: &str, data: Value) -> Result<(), Error> {
        let payload = serde_json::to_vec(&json!({"eventName":name,"data":data}))?;
        self.peer
            .send_message(&self.pin, payload)
            .await
            .map_err(failure)
    }

    async fn event(&mut self) -> Result<(String, Value), Error> {
        let (sender, bytes) = self.messages.recv().await.ok_or_else(closed)?;
        if sender != self.pin {
            return Err(closed());
        }
        let mut event: Value = serde_json::from_slice(&bytes)?;
        Ok((
            event["eventName"].as_str().ok_or_else(closed)?.to_owned(),
            event["data"].take(),
        ))
    }

    async fn open(p: &Profile<W>) -> Result<Self, Error> {
        let socket = socket::connect(p.addr, p.pin.clone(), &p.transport).await?;
        let peer = Peer::new(p.wallet.clone(), socket.clone());
        let messages = peer.on_general_message().ok_or_else(closed)?;
        let mut session = Self {
            socket,
            early: Vec::new(),
            peer,
            messages,
            pin: p.pin.clone(),
        };
        let auth = session
            .peer
            .get_authenticated_session(&p.pin)
            .await
            .map_err(failure)?;
        if auth.peer_identity_key != p.pin {
            return Err(closed());
        }
        session
            .emit("authenticated", json!({"identityKey":p.identity}))
            .await?;
        let (event, data) = session.event().await?;
        if event != "authenticationSuccess" || data["status"] != "success" {
            return Err(closed());
        }
        let prefix = format!("sendMessage-{}-", p.identity);
        for (index, name) in p.names.iter().enumerate() {
            let room = format!("{}-{}", p.identity, name);
            session.emit("joinRoom", json!(room)).await?;
            loop {
                let (event, data) = session.event().await?;
                if event == "joinedRoom" && data["roomId"] == room {
                    break;
                }
                // An earlier room can already deliver while the next join is pending.
                let earlier = event
                    .strip_prefix(&prefix)
                    .filter(|room| p.names[..index].iter().any(|n| n == room))
                    .ok_or_else(closed)?;
                if session.early.len() >= 31 {
                    return Err(closed());
                }
                session.early.push(Self::receive(p, earlier, data).await?);
            }
        }
        Ok(session)
    }

    async fn deliver(&self, p: &Profile<W>, send: &Outbound) -> Result<String, Error> {
        let encrypted = p
            .wallet
            .encrypt(
                EncryptArgs {
                    protocol_id: protocol(),
                    key_id: "1".into(),
                    counterparty: other(&send.recipient)?,
                    plaintext: send.body.as_bytes().to_vec(),
                    privileged: false,
                    privileged_reason: None,
                    seek_permission: None,
                },
                None,
            )
            .await
            .map_err(failure)?;
        let body = json!({"encryptedMessage":STANDARD.encode(encrypted.ciphertext)}).to_string();
        let room = format!("{}-{}", send.recipient, send.name);
        let envelope = json!({
            "roomId": room,
            "message": {"recipient": send.recipient, "messageId": send.id, "body": body}
        });
        self.emit("sendMessage", envelope).await?;
        Ok(format!("sendMessageAck-{room}"))
    }

    async fn receive(p: &Profile<W>, message_box: &str, data: Value) -> Result<LiveEvent, Error> {
        let sender = data["sender"].as_str().ok_or_else(closed)?;
        let id = data["messageId"].as_str().ok_or_else(closed)?;
        exact(id, 256)?;
        let body: Value = serde_json::from_str(data["body"].as_str().ok_or_else(closed)?)?;
        let ciphertext = STANDARD
            .decode(body["encryptedMessage"].as_str().ok_or_else(closed)?)
            .map_err(failure)?;
        let decrypted = p
            .wallet
            .decrypt(
                DecryptArgs {
                    protocol_id: protocol(),
                    key_id: "1".into(),
                    counterparty: other(sender)?,
                    ciphertext,
                    privileged: false,
                    privileged_reason: None,
                    seek_permission: None,
                },
                None,
            )
            .await
            .map_err(failure)?;
        Ok(LiveEvent::Message {
            message_box: message_box.into(),
            sender: sender.to_owned(),
            message_id: id.to_owned(),
            body: String::from_utf8(decrypted.plaintext).map_err(failure)?,
        })
    }
}

impl LiveRoom {
    /// Connect, authenticate both peers and wait for the room acknowledgement.
    pub async fn join<W: WalletInterface + 'static>(
        addr: SocketAddr,
        server_key: &str,
        name: &str,
        wallet: Arc<W>,
    ) -> Result<Self, Error> {
        Self::join_many(addr, server_key, &[name], LiveTransport::Direct, wallet).await
    }

    /// Join a fixed set of inboxes on one connection. Joined covers all rooms.
    pub async fn join_many<W: WalletInterface + 'static>(
        addr: SocketAddr,
        server_key: &str,
        rooms: &[&str],
        transport: LiveTransport,
        wallet: Arc<W>,
    ) -> Result<Self, Error> {
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(invalid("live preview requires loopback"));
        }
        key(server_key)?;
        if rooms.is_empty() || rooms.len() > 128 {
            return Err(invalid("expected 1..=128 rooms"));
        }
        let mut names = Vec::new();
        for &name in rooms {
            exact(name, 128)?;
            if !names.iter().any(|n| n == name) {
                names.push(name.to_owned())
            }
        }
        let identity = wallet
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
                None,
            )
            .await
            .map_err(failure)?
            .public_key
            .to_der_hex();
        let p = Profile {
            addr,
            pin: server_key.to_ascii_lowercase(),
            identity,
            names: names.clone(),
            transport,
            wallet,
        };
        let mut session = tokio::time::timeout(WAIT, Session::open(&p))
            .await
            .map_err(|_| Error::Timeout)??;
        let (tx, events) = mpsc::channel(32);
        let (commands, mut rx) = mpsc::channel::<Outbound>(1);

        let task = tokio::spawn(async move {
            let prefix = format!("sendMessage-{}-", p.identity);
            loop {
                if tx.try_send(LiveEvent::Joined).is_err() {
                    return;
                }
                for message in session.early.drain(..) {
                    if tx.try_send(message).is_err() {
                        return;
                    }
                }
                let socket = session.socket.clone();
                let mut pending: Option<(String, Outbound)> = None;
                let mut deadline = tokio::time::Instant::now() + WAIT;
                loop {
                    tokio::select! {
                        _ = socket.disconnected() => break,
                        _ = tokio::time::sleep_until(deadline), if pending.is_some() => break,
                        Some(send) = rx.recv(), if pending.is_none() => {
                            if send.done.is_closed() { continue }
                            deadline = tokio::time::Instant::now() + WAIT;
                            match tokio::time::timeout_at(deadline, session.deliver(&p, &send)).await {
                                Ok(Ok(event)) => pending = Some((event, send)),
                                Ok(Err(err)) => { let _ = send.done.send(Err(err)); }
                                Err(_) => break,
                            }
                        }
                        result = session.event() => {
                            let Ok((name, data)) = result else { break };
                            if let Some(room) = name.strip_prefix(&prefix).filter(|room|p.names.iter().any(|n| n==room)) {
                                let decrypted = Session::receive(&p, room, data);
                                let Ok(Ok(message)) = tokio::time::timeout(WAIT, decrypted).await else {
                                    return;
                                };
                                if tx.try_send(message).is_err() { return }
                            } else if pending.as_ref().is_some_and(|(event, _)| event == &name) {
                                let (_, send) = pending.take().expect("matched pending event");
                                if data["status"] != "success" || data["messageId"] != send.id {
                                    let _ = send.done.send(Err(Error::Protocol(
                                        "live send acknowledgement was rejected or mismatched".into()
                                    )));
                                    return;
                                }
                                let _ = send.done.send(Ok(()));
                            } else {
                                return;
                            }
                        }
                    }
                }
                // Acknowledgements belong to the old socket. Never carry
                // an unresolved send over to a fresh authenticated session.
                drop(pending);
                drop(socket);
                drop(session);
                let mut retries = 0;
                loop {
                    tokio::time::sleep(Duration::from_millis(100 << retries)).await;
                    if let Ok(Ok(next)) = tokio::time::timeout(WAIT, Session::open(&p)).await {
                        session = next;
                        break;
                    }
                    retries += 1;
                    if retries == 3 {
                        return;
                    }
                }
            }
        });

        Ok(Self {
            names,
            events,
            commands,
            task,
        })
    }

    /// Read a room acknowledgement or a decrypted message on the original listener.
    pub async fn next_event(&mut self) -> Result<LiveEvent, Error> {
        self.events.recv().await.ok_or_else(closed)
    }

    /// Send in the first subscribed room and wait for the server acknowledgement. A lost acknowledgement
    /// is ambiguous. Reconcile before repeating any write.
    pub async fn send(&mut self, recipient: &str, id: &str, body: &str) -> Result<(), Error> {
        self.send_to(&self.names[0], recipient, id, body).await
    }

    /// Send to a recipient in one of the subscribed boxes.
    pub async fn send_to(
        &self,
        name: &str,
        recipient: &str,
        id: &str,
        body: &str,
    ) -> Result<(), Error> {
        if !self.names.iter().any(|v| v == name) {
            return Err(invalid("box is not subscribed"));
        }
        key(recipient)?;
        exact(id, 256)?;
        if body.len() > 64 * 1024 {
            return Err(invalid("live preview body exceeds 64 KiB"));
        }
        let (done, answer) = oneshot::channel();
        self.commands
            .try_send(Outbound {
                name: name.into(),
                recipient: recipient.to_ascii_lowercase(),
                id: id.into(),
                body: body.into(),
                done,
            })
            .map_err(failure)?;
        tokio::time::timeout(WAIT, answer)
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|_| Error::Timeout)?
    }
}
