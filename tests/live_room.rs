#![cfg(feature = "experimental-live")]
use message_box_client::{
    bsv::{primitives::private_key::PrivateKey, wallet::proto_wallet::ProtoWallet},
    live::{LiveEvent, LiveRoom},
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
    from.send(&identity(b), id, &body).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), to.next_event())
            .await
            .unwrap()
            .unwrap(),
        LiveEvent::Message {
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
    let mut a = LiveRoom::join(
        addr,
        &identity(3),
        "inbox",
        Arc::new(ProtoWallet::new(key(2))),
    )
    .await
    .unwrap();
    joined(&mut a).await;
    let mut b = LiveRoom::join(
        addr,
        &identity(3),
        "inbox",
        Arc::new(ProtoWallet::new(key(4))),
    )
    .await
    .unwrap();
    joined(&mut b).await;
    send(&mut a, &mut b, 2, 4, "before-ab").await;
    send(&mut b, &mut a, 4, 2, "before-ba").await;
    println!("DROP_SECOND_CONNECTION");
    joined(&mut b).await;
    send(&mut a, &mut b, 2, 4, "after-ab").await;
    send(&mut b, &mut a, 4, 2, "after-ba").await;
}
