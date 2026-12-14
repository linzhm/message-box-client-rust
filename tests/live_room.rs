#![cfg(feature = "experimental-live")]
use message_box_client::{
    bsv::{primitives::private_key::PrivateKey, wallet::proto_wallet::ProtoWallet},
    live::{LiveEvent, LiveRoom, LiveTransport},
};
use std::{net::SocketAddr, sync::Arc, time::Duration};

fn key(n: u8) -> PrivateKey {
    PrivateKey::from_hex(&format!("{n:064x}")).unwrap()
}
fn identity(n: u8) -> String {
    key(n).to_public_key().to_der_hex()
}

async fn joined(room: &mut LiveRoom) {
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(15), room.next_event())
            .await
            .unwrap()
            .unwrap(),
        LiveEvent::Joined
    );
}
async fn send(from: &mut LiveRoom, to: &mut LiveRoom, a: u8, b: u8, id: &str) {
    let body = format!("synthetic-{id}");
    let name = if id.contains("extra") {
        "updates"
    } else {
        "inbox"
    };
    from.send_to(name, &identity(b), id, &body).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), to.next_event())
            .await
            .unwrap()
            .unwrap(),
        LiveEvent::Message {
            message_box: name.into(),
            sender: identity(a),
            message_id: id.into(),
            body
        }
    );
}

#[tokio::test]
#[ignore = "requires pinned loopback TS MessageBox server"]
async fn encrypted_room_rejoins_after_drop() {
    let addr: SocketAddr = std::env::var("LIVE_ADDR").unwrap().parse().unwrap();
    assert!(addr.ip().is_loopback());
    let mode = match std::env::var("LIVE_MODE").unwrap().as_str() {
        "direct" => LiveTransport::Direct,
        "upgrade" => LiveTransport::PollingUpgrade,
        "tls" => LiveTransport::TlsUpgrade {
            root_der: std::fs::read(std::env::var("LIVE_ROOT").unwrap()).unwrap(),
        },
        _ => panic!("unexpected live mode"),
    };
    let rooms = ["inbox", "updates"];
    let mut a = LiveRoom::join_many(
        addr,
        &identity(3),
        &rooms,
        mode.clone(),
        Arc::new(ProtoWallet::new(key(2))),
    )
    .await
    .unwrap();
    joined(&mut a).await;
    let mut b = LiveRoom::join_many(
        addr,
        &identity(3),
        &rooms,
        mode,
        Arc::new(ProtoWallet::new(key(4))),
    )
    .await
    .unwrap();
    joined(&mut b).await;
    send(&mut a, &mut b, 2, 4, "before-ab").await;
    send(&mut b, &mut a, 4, 2, "before-ba").await;
    send(&mut a, &mut b, 2, 4, "before-extra-ab").await;
    send(&mut b, &mut a, 4, 2, "before-extra-ba").await;
    println!("DROP_SECOND_CONNECTION");
    joined(&mut b).await;
    send(&mut a, &mut b, 2, 4, "after-ab").await;
    send(&mut b, &mut a, 4, 2, "after-ba").await;
    send(&mut a, &mut b, 2, 4, "after-extra-ab").await;
    send(&mut b, &mut a, 4, 2, "after-extra-ba").await;
}
