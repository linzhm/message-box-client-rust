#![cfg(feature = "experimental-auth")]

mod support;

use message_box_client::{
    bsv::{
        auth::{clients::auth_fetch::AuthFetch, transports::SimplifiedHTTPTransport, Peer},
        primitives::private_key::PrivateKey,
        primitives::random::random_bytes,
        wallet::proto_wallet::ProtoWallet,
    },
    request_payment::{MultipartRequestPayment, PaymentChallenge, RequestPaymentPlan},
    transport::Request,
    Quote, RecipientPaymentPlan,
};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};
use support::synthetic_atomic_beef;

#[tokio::test]
#[ignore = "requires the pinned TS loopback HTTP fixture and an authenticated challenge capture"]
async fn prepared_header_round_trips_through_pinned_ts_authentication() {
    let input = std::env::var_os("MESSAGEBOX_BRC105_HTTP_CHALLENGE").unwrap();
    let fixture: Value = serde_json::from_slice(&std::fs::read(input).unwrap()).unwrap();
    let operator = fixture["operator"].as_str().unwrap();
    let url: url::Url = fixture["url"].as_str().unwrap().parse().unwrap();
    assert_eq!(url.scheme(), "http");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.port().is_some());
    assert_eq!(url.path(), "/listMessages");
    let request = Request {
        url,
        method: "POST",
        body: Some(serde_json::to_vec(&fixture["body"]).unwrap()),
    };
    let fields = &fixture["headers"];
    let wallet = ProtoWallet::new(PrivateKey::from_hex(&format!("{:064x}", 2)).unwrap());
    let plan = RequestPaymentPlan::prepare(
        request,
        PaymentChallenge {
            status: fixture["status"].as_u64().unwrap() as u16,
            authenticated_operator: operator,
            version: fields["x-bsv-payment-version"].as_str().unwrap(),
            satoshis_required: fields["x-bsv-payment-satoshis-required"].as_str().unwrap(),
            derivation_prefix: fields["x-bsv-payment-derivation-prefix"].as_str().unwrap(),
            transports: fields["x-bsv-payment-transports"].as_str(),
        },
        operator,
        55,
        "c3ludGhldGljIGxvb3BiYWNr",
        &wallet,
        None,
    )
    .await
    .unwrap();
    let tx = synthetic_atomic_beef(std::slice::from_ref(plan.output()));
    let bound = plan.bind(&tx).unwrap();
    let (name, value) = bound.header();
    let headers = HashMap::from([
        ("content-type".to_owned(), "application/json".to_owned()),
        (name.to_owned(), value.to_owned()),
    ]);
    // The ordinary SDK emits and verifies BRC-103/104 here. ProtoWallet cannot
    // prepare, sign or submit payments. The fixture provided the first 402.
    let wallet = Arc::new(wallet);
    if fixture["multipart"] == true {
        let wire = bound.multipart().unwrap();
        let (status, headers, body) = send_multipart(&wire, operator, wallet.clone()).await;
        assert_eq!(status, 200);
        assert_eq!(body["messages"], serde_json::json!([]));
        bound
            .validate_receipt(operator, &headers["x-bsv-payment-satoshis-paid"])
            .unwrap();
        let (status, headers, body) = send_multipart(&wire, operator, wallet).await;
        assert_eq!(status, 409);
        assert!(!headers.contains_key("x-bsv-payment-satoshis-paid"));
        assert_eq!(body["code"], "ERR_PAYMENT_REPLAYED");
        return;
    }
    assert!(bound.multipart().is_err());
    let auth = AuthFetch::new(wallet);
    let request = bound.request();
    let paid = auth
        .fetch(
            request.url.as_str(),
            request.method,
            request.body.clone(),
            Some(headers.clone()),
        )
        .await
        .unwrap();
    assert_eq!(paid.status, 200);
    bound
        .validate_receipt(
            paid.server_identity_key.as_deref().unwrap(),
            &paid.headers["x-bsv-payment-satoshis-paid"],
        )
        .unwrap();
    let response: Value = serde_json::from_slice(&paid.body).unwrap();
    assert_eq!(response["messages"], serde_json::json!([]));

    let replay = auth
        .fetch(
            request.url.as_str(),
            request.method,
            request.body.clone(),
            Some(headers),
        )
        .await
        .unwrap();
    assert_eq!(replay.status, 409);
    assert_eq!(replay.server_identity_key.as_deref(), Some(operator));
    assert!(!replay.headers.contains_key("x-bsv-payment-satoshis-paid"));
    let result: Value = serde_json::from_slice(&replay.body).unwrap();
    assert_eq!(result["code"], "ERR_PAYMENT_REPLAYED");
}

async fn send_multipart(
    wire: &MultipartRequestPayment<'_>,
    operator: &str,
    wallet: Arc<ProtoWallet>,
) -> (u16, HashMap<String, String>, Value) {
    let transport = Arc::new(SimplifiedHTTPTransport::new(
        &wire.request.url.origin().ascii_serialization(),
    ));
    let peer = Peer::new(wallet, transport);
    let mut replies = peer.on_general_message().unwrap();
    let session = peer.get_authenticated_session(operator).await.unwrap();
    assert_eq!(session.peer_identity_key, operator);
    let nonce = random_bytes(32);
    let mut frame = nonce.clone();
    field(&mut frame, wire.request.method.as_bytes());
    field(&mut frame, wire.request.url.path().as_bytes());
    frame.extend_from_slice(&[0xff; 9]); // No query
    frame.push(1); // One signed header
    field(&mut frame, b"content-type");
    field(&mut frame, wire.content_type.as_bytes());
    field(&mut frame, &wire.body);
    peer.send_message(operator, frame).await.unwrap();

    let (sender, response) =
        tokio::time::timeout(std::time::Duration::from_secs(3), replies.recv())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(sender, operator);
    let mut response = response.as_slice();
    use std::io::Read;
    assert_eq!(take::<32>(&mut response).as_slice(), nonce);
    let status = size(&mut response).try_into().unwrap();
    let count = size(&mut response);
    let mut headers = HashMap::new();
    for _ in 0..count {
        let name = read_field(&mut response);
        let value = read_field(&mut response);
        assert!(headers
            .insert(
                String::from_utf8(name).unwrap(),
                String::from_utf8(value).unwrap()
            )
            .is_none());
    }
    let body = serde_json::from_slice(&read_field(&mut response)).unwrap();
    assert_eq!(response.read(&mut [0]).unwrap(), 0);
    (status, headers, body)
}

fn field(frame: &mut Vec<u8>, bytes: &[u8]) {
    match u16::try_from(bytes.len()) {
        Ok(length @ 0..=252) => frame.push(length as u8),
        Ok(length) => {
            frame.push(0xfd);
            frame.extend_from_slice(&length.to_le_bytes());
        }
        Err(_) => {
            frame.push(0xfe);
            frame.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
        }
    }
    frame.extend_from_slice(bytes);
}

fn take<const N: usize>(input: &mut &[u8]) -> [u8; N] {
    use std::io::Read;
    let mut bytes = [0; N];
    input.read_exact(&mut bytes).unwrap();
    bytes
}

fn size(input: &mut &[u8]) -> usize {
    let length = match take::<1>(input)[0] {
        253 => u64::from(u16::from_le_bytes(take(input))),
        254 => u64::from(u32::from_le_bytes(take(input))),
        255 => u64::from_le_bytes(take(input)),
        value => u64::from(value),
    };
    usize::try_from(length).unwrap()
}

fn read_field(input: &mut &[u8]) -> Vec<u8> {
    let length = size(input);
    let (field, rest) = input.split_at(length);
    *input = rest;
    field.to_vec()
}

#[tokio::test]
async fn request_pricing_plans_only_the_recipient_fee_from_a_legacy_quote() {
    let quote = Quote {
        delivery_fee: 7,
        recipient_fee: 19,
    };
    let recipient = "02e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd13";
    assert!(RecipientPaymentPlan::new(&quote, recipient, 26)
        .await
        .is_err());
    assert!(
        RecipientPaymentPlan::for_request_pricing(&quote, recipient, 18)
            .await
            .is_err()
    );
    let plan = RecipientPaymentPlan::for_request_pricing(&quote, recipient, 19)
        .await
        .unwrap();
    assert_eq!(plan.output().satoshis, 19);
    let tx = synthetic_atomic_beef(std::slice::from_ref(plan.output()));
    let payment = serde_json::to_value(plan.bind(tx).unwrap()).unwrap();
    let remittances = payment["outputs"].as_array().unwrap();
    assert_eq!(remittances.len(), 1);
    assert_eq!(remittances[0]["outputIndex"], 0);
}
