mod support;

use message_box_client::{
    bsv::{
        primitives::private_key::PrivateKey, transaction::beef::Beef,
        wallet::proto_wallet::ProtoWallet,
    },
    request_payment::{PaymentChallenge, RequestPaymentPlan},
    transport::Request,
};
use serde_json::{json, Value};
use support::synthetic_atomic_beef;

#[tokio::test]
#[ignore = "uses the pinned TS or Rust post-auth 402 exchange and a fabricated wallet transaction"]
async fn bind_authenticated_header_and_check_receipt() {
    let path = std::env::var_os("MESSAGEBOX_BRC105_CHALLENGE").unwrap();
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(
        fixture["upstream"],
        "0eb7779e792bfe724a8ec5c7076c59704eccc414"
    );
    let operator = fixture["operator"].as_str().unwrap();
    let price = fixture["price"].as_u64().unwrap();
    let fields = &fixture["challenge"]["headers"];
    let challenge = || PaymentChallenge {
        status: fixture["challenge"]["status"].as_u64().unwrap() as u16,
        authenticated_operator: operator,
        version: fields["x-bsv-payment-version"].as_str().unwrap(),
        satoshis_required: fields["x-bsv-payment-satoshis-required"].as_str().unwrap(),
        derivation_prefix: fields["x-bsv-payment-derivation-prefix"].as_str().unwrap(),
        transports: fields["x-bsv-payment-transports"].as_str(),
    };
    let request = Request {
        method: "POST",
        url: format!("http://127.0.0.1:5002{}", fixture["path"].as_str().unwrap())
            .parse()
            .unwrap(),
        body: Some(serde_json::to_vec(&fixture["body"]).unwrap()),
    };
    let wallet = ProtoWallet::new(PrivateKey::from_hex(&format!("{:064x}", 22)).unwrap());
    let suffix = "c3ludGhldGljIHJ1c3Qgc3VmZml4";
    assert!(RequestPaymentPlan::prepare(
        request.clone(),
        challenge(),
        operator,
        price - 1,
        suffix,
        &wallet,
        None
    )
    .await
    .is_err());
    assert!(RequestPaymentPlan::prepare(
        request.clone(),
        challenge(),
        fixture["sender"].as_str().unwrap(),
        price,
        suffix,
        &wallet,
        None
    )
    .await
    .is_err());
    let plan = RequestPaymentPlan::prepare(
        request.clone(),
        challenge(),
        operator,
        price,
        suffix,
        &wallet,
        None,
    )
    .await
    .unwrap();
    assert_eq!(plan.output().satoshis, 55);
    assert_eq!(plan.action_description(), "BRC-105 HTTP request payment");
    assert_eq!(
        serde_json::to_value(plan.action_options()).unwrap()["noSend"],
        true
    );
    let tx = synthetic_atomic_beef(std::slice::from_ref(plan.output()));
    let bound = plan.bind(&tx).unwrap();
    assert_eq!(bound.request().url, request.url);
    assert_eq!(bound.request().method, request.method);
    assert_eq!(bound.request().body, request.body);
    assert_eq!(bound.header().0, "x-bsv-payment");
    bound.validate_receipt(operator, "55").unwrap();
    assert!(bound.validate_receipt(operator, "54").is_err());
    assert!(bound
        .validate_receipt(fixture["sender"].as_str().unwrap(), "55")
        .is_err());

    if let Some(path) = std::env::var_os("MESSAGEBOX_BRC105_RECEIPT") {
        let receipt: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        bound
            .validate_receipt(
                receipt["operator"].as_str().unwrap(),
                receipt["paid"].as_str().unwrap(),
            )
            .unwrap();
    }

    let txid = Beef::from_binary(&mut tx.as_slice())
        .unwrap()
        .atomic_txid
        .unwrap();
    if let Some(path) = std::env::var_os("MESSAGEBOX_BRC105_RUST_PAYMENT") {
        let capture = json!({"rawHeader":bound.header().1,"txid":txid});
        std::fs::write(path, serde_json::to_vec_pretty(&capture).unwrap()).unwrap();
    }
}
