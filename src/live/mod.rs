//! Receive-only, pinned loopback notifications. Reconcile with Client::list.
mod socket;
use crate::{exact, invalid, key, transport::AuthTransport, Client, Error};
use bsv::{
    auth::Peer,
    wallet::{
        interfaces::{GetPublicKeyArgs, WalletInterface},
        proto_wallet::ProtoWallet,
    },
};
use serde_json::{json, Value};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::mpsc;

fn closed() -> Error {
    Error::Authentication("live connection closed or rejected".into())
}
fn failure(_: impl std::fmt::Display) -> Error {
    closed()
}

/// One identity and box. Drop to disconnect.
pub struct Subscription {
    socket: Arc<socket::Socket>,
    peer: Peer<Arc<ProtoWallet>>,
    messages: mpsc::Receiver<(String, Vec<u8>)>,
    pin: String,
    event: String,
}

impl Client<AuthTransport> {
    /// Join the current wallet's room on this numeric HTTP loopback origin.
    /// Supply the expected server identity from trusted configuration.
    pub async fn subscribe(&self, name: &str, pin: &str) -> Result<Subscription, Error> {
        exact(name, 128)?;
        key(pin)?;
        let addr = match self.origin.host() {
            Some(url::Host::Ipv4(ip)) => {
                SocketAddr::new(ip.into(), self.origin.port().unwrap_or(80))
            }
            Some(url::Host::Ipv6(ip)) => {
                SocketAddr::new(ip.into(), self.origin.port().unwrap_or(80))
            }
            _ => return Err(invalid("numeric loopback address required")),
        };
        if self.origin.scheme() != "http" || !addr.ip().is_loopback() {
            return Err(invalid("live requires loopback HTTP"));
        }
        tokio::time::timeout(
            Duration::from_secs(10),
            Subscription::open(addr, self.transport.wallet.clone(), name, pin),
        )
        .await
        .map_err(|_| Error::Timeout)?
    }
}
impl Subscription {
    async fn open(
        addr: SocketAddr,
        wallet: Arc<ProtoWallet>,
        name: &str,
        pin: &str,
    ) -> Result<Self, Error> {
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
        let room = format!("{identity}-{name}");
        let socket = socket::connect(addr, pin.into()).await?;
        let peer = Peer::new(wallet, socket.clone());
        let messages = peer.on_general_message().ok_or_else(closed)?;
        let mut sub = Self {
            socket,
            peer,
            messages,
            pin: pin.into(),
            event: format!("sendMessage-{room}"),
        };
        let auth = tokio::select! {
            _ = sub.socket.disconnected() => return Err(closed()),
            r = sub.peer.get_authenticated_session(pin) => r.map_err(failure)?,
        };
        if auth.peer_identity_key != pin {
            return Err(closed());
        }
        sub.emit("authenticated", json!({"identityKey":identity}))
            .await?;
        if sub.receive(Some("authenticationSuccess")).await?["status"] != "success" {
            return Err(closed());
        }
        sub.emit("joinRoom", json!(room)).await?;
        if sub.receive(Some("joinedRoom")).await?["roomId"] != room {
            return Err(closed());
        }
        Ok(sub)
    }
    async fn emit(&self, name: &str, data: Value) -> Result<(), Error> {
        self.peer
            .send_message(
                &self.pin,
                serde_json::to_vec(&json!({"eventName":name,"data":data}))?,
            )
            .await
            .map_err(failure)
    }
    async fn receive(&mut self, handshake: Option<&str>) -> Result<Value, Error> {
        let (sender, bytes) = tokio::select! {
            _ = self.socket.disconnected() => return Err(closed()),
            msg = self.messages.recv() => msg.ok_or_else(closed)?,
        };
        let mut event: Value = serde_json::from_slice(&bytes)?;
        if sender != self.pin || event["eventName"] != handshake.unwrap_or(&self.event) {
            return Err(closed());
        }
        Ok(event["data"].take())
    }
    /// Returns a message ID hint only. On error discard this subscription,
    /// subscribe again and list pending originals, just as on initial join.
    pub async fn changed(&mut self) -> Result<String, Error> {
        let data = self.receive(None).await?;
        let id = data["messageId"].as_str().ok_or_else(closed)?;
        exact(id, 256)?;
        Ok(id.to_owned())
    }
}
