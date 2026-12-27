use message_box_client::bsv::{
    script::locking_script::LockingScript,
    transaction::{
        beef::{Beef, BEEF_V2},
        transaction::Transaction,
        transaction_input::TransactionInput,
        transaction_output::TransactionOutput,
    },
    wallet::interfaces::CreateActionOutput,
};

fn synthetic_atomic_beef(outputs: &[CreateActionOutput]) -> Vec<u8> {
    let mut ancestor = Transaction::new();
    ancestor.outputs.push(TransactionOutput {
        satoshis: Some(1000),
        locking_script: LockingScript::from_binary(&[0x51]),
        change: false,
    });
    let mut transaction = Transaction::new();
    transaction.inputs.push(TransactionInput {
        source_transaction: Some(Box::new(ancestor)),
        ..Default::default()
    });
    transaction
        .outputs
        .extend(outputs.iter().map(|output| TransactionOutput {
            satoshis: Some(output.satoshis),
            locking_script: LockingScript::from_binary(output.locking_script.as_ref().unwrap()),
            change: false,
        }));
    let mut beef = Beef::new(BEEF_V2);
    beef.merge_transaction(&transaction).unwrap();
    beef.to_binary_atomic(&transaction.id().unwrap()).unwrap()
}

use message_box_client::{
    bsv::{primitives::private_key::PrivateKey, wallet::proto_wallet::ProtoWallet},
    transport::{Request, Response, Transport},
    *,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn key(n: u8) -> PrivateKey {
    PrivateKey::from_hex(&format!("{n:064x}")).unwrap()
}
fn request() -> SendRequest {
    SendRequest {
        message: Message {
            recipient: key(3).to_public_key().to_der_hex(),
            message_id: "one".into(),
            body: "original".into(),
            message_box: "payment_inbox".into(),
        },
    }
}
#[derive(Clone, Default)]
struct Host {
    expected_box: Option<&'static str>,
    quote: Option<Value>,
    fee: i32,
    unsigned: bool,
    changed: bool,
    reads: Arc<Mutex<usize>>,
    writes: Arc<Mutex<Vec<Vec<u8>>>>,
}
#[async_trait::async_trait]
impl Transport for Host {
    async fn execute(&self, _: Request) -> Result<Response, Error> {
        panic!()
    }
    async fn execute_with_identity(&self, r: Request) -> Result<(Response, Option<String>), Error> {
        let post = r.method == "POST";
        let body = if post {
            assert_eq!(r.url.path(), "/sendMessage");
            let mut writes = self.writes.lock().unwrap();
            writes.push(r.body.unwrap());
            if writes.len() == 1 {
                return Err(Error::Timeout);
            }
            json!({"status":"success","message":"ok","results":[{"messageId":"one","recipient":request().message.recipient}]})
        } else if let Some(quote) = &self.quote {
            *self.reads.lock().unwrap() += 1;
            assert_eq!(r.method, "GET");
            assert_eq!(r.url.path(), "/permissions/quote");
            assert_eq!(
                r.url.query().unwrap(),
                format!(
                    "messageBox={}&recipient={}&operatorTarget=1",
                    self.expected_box.unwrap_or("payment_inbox"),
                    request().message.recipient
                )
            );
            json!({"status":"success","description":"quote","quote":quote})
        } else {
            assert_eq!(r.url.path(), "/permissions/quote");
            json!({"status":"success","description":"quote","quote":{"deliveryFee":10,"recipientFee":self.fee}})
        };
        Ok((
            Response {
                status: 200,
                body: format!(" {body}\n").into_bytes(),
            },
            (!self.unsigned).then(|| {
                key(if post && self.changed { 4 } else { 2 })
                    .to_public_key()
                    .to_der_hex()
            }),
        ))
    }
}
const URL: &str = "http://127.0.0.1:5001";
#[tokio::test]
async fn reject_wrong_quote_and_output() {
    let w = ProtoWallet::new(key(1));
    for (fee, unsigned, cap) in [
        (1, false, 10),
        (-1, false, 10),
        (0, true, 10),
        (0, false, 9),
    ] {
        let c = Client::new(
            URL,
            Host {
                fee,
                unsigned,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(c
            .prepare_legacy_single_payment(&request(), cap, &w, None)
            .await
            .is_err());
    }
    let c = Client::new(URL, Host::default()).unwrap();
    for change_amount in [true, false] {
        let p = c
            .prepare_legacy_single_payment(&request(), 10, &w, None)
            .await
            .unwrap();
        let mut output = p.outputs()[0].clone();
        if change_amount {
            output.satoshis = 9
        } else {
            output.locking_script = Some(vec![0x51])
        }
        assert!(p.bind(synthetic_atomic_beef(&[output])).is_err());
    }
}
#[tokio::test]
async fn caller_explicitly_resumes_identical_body() {
    for changed in [false, true] {
        let host = Host {
            changed,
            ..Default::default()
        };
        let c = Client::new(URL, host.clone()).unwrap();
        let mut req = request();
        let p = c
            .prepare_legacy_single_payment(&req, 10, &ProtoWallet::new(key(1)), None)
            .await
            .unwrap();
        req.message.body.clear();
        let tx = synthetic_atomic_beef(p.outputs());
        let bound = p.bind(tx.clone()).unwrap();
        let other = Client::new("http://localhost", host.clone()).unwrap();
        assert!(matches!(
            other.send_legacy_single_payment(&bound).await,
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            c.send_legacy_single_payment(&bound).await,
            Err(Error::Timeout)
        ));
        assert_eq!(host.writes.lock().unwrap().len(), 1);
        let result = c.send_legacy_single_payment(&bound).await;
        if changed {
            assert!(matches!(result, Err(Error::Protocol(_))))
        } else {
            result.unwrap();
        }
        let writes = host.writes.lock().unwrap();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0], writes[1]);
        let v: Value = serde_json::from_slice(&writes[0]).unwrap();
        assert_eq!(v["message"], json!(request().message));
        assert_eq!(v["payment"]["tx"], json!(tx));
        assert_eq!(v["payment"]["outputs"][0]["outputIndex"], 0);
    }
}

fn quoted_host() -> Host {
    Host {
        quote: Some(json!({"deliveryFee":10,"recipientFee":0,"operatorTarget":{
            "satoshis":10,"lockingScript":format!("76a914{}88ac","ab".repeat(20)),
            "protocol":"wallet payment","paymentRemittance":{
                "senderIdentityKey":key(1).to_public_key().to_der_hex(),
                "derivationPrefix":"AAECAwQFBgcICQoLDA0ODw==",
                "derivationSuffix":"EBESExQVFhcYGRobHB0eHw=="
            }
        }})),
        ..Default::default()
    }
}

async fn quoted_plan(host: Host, price: u64, cap: u64) -> Result<LegacySinglePaymentPlan, Error> {
    Client::new(URL, host)?
        .prepare_quoted_single_payment(
            &request(),
            &key(2).to_public_key().to_der_hex(),
            &key(1).to_public_key().to_der_hex(),
            price,
            cap,
        )
        .await
}

#[tokio::test]
async fn quoted_target_is_required_and_checked_before_binding() {
    for (path, value) in [
        ("/deliveryFee", json!(11)),
        ("/recipientFee", json!(1)),
        ("/operatorTarget", Value::Null),
        ("/operatorTarget/satoshis", json!(9)),
        ("/operatorTarget/protocol", json!("basket insertion")),
        (
            "/operatorTarget/lockingScript",
            json!(format!("76a914{}88ac", "AB".repeat(20))),
        ),
        (
            "/operatorTarget/lockingScript",
            json!(format!("76a914{}88ad", "ab".repeat(20))),
        ),
        ("/operatorTarget/lockingScript", json!("76a91488ac")),
        (
            "/operatorTarget/paymentRemittance/senderIdentityKey",
            json!(key(4).to_public_key().to_der_hex()),
        ),
        (
            "/operatorTarget/paymentRemittance/derivationPrefix",
            json!("!!!!"),
        ),
        (
            "/operatorTarget/paymentRemittance/derivationSuffix",
            json!("AQ=="),
        ),
    ] {
        let mut host = quoted_host();
        *host.quote.as_mut().unwrap().pointer_mut(path).unwrap() = value;
        assert!(quoted_plan(host, 10, 10).await.is_err(), "{path}");
    }
    assert!(quoted_plan(Host::default(), 10, 10).await.is_err());
    assert!(quoted_plan(
        Host {
            unsigned: true,
            ..quoted_host()
        },
        10,
        10
    )
    .await
    .is_err());
    assert!(quoted_plan(quoted_host(), 11, 12).await.is_err());
    assert!(quoted_plan(quoted_host(), 10, 9).await.is_err());
    assert!(Client::new(URL, quoted_host())
        .unwrap()
        .prepare_quoted_single_payment(
            &request(),
            &key(4).to_public_key().to_der_hex(),
            &key(1).to_public_key().to_der_hex(),
            10,
            10
        )
        .await
        .is_err());
}

#[tokio::test]
async fn quoted_target_preserves_remittance_and_exact_transaction() {
    let host = quoted_host();
    let client = Client::new(URL, host.clone()).unwrap();
    let operator = key(2).to_public_key().to_der_hex();
    let sender = key(1).to_public_key().to_der_hex();
    let mut req = request();
    let quote = client
        .request_single_payment_quote(&req, &operator, &sender)
        .await
        .unwrap();
    req.message.body.clear();
    assert_eq!(quote.origin(), URL);
    assert_eq!(quote.operator_identity(), operator);
    assert_eq!(quote.sender_identity(), sender);
    assert_eq!(json!(quote.message()), json!(request().message));
    let raw = json!({"status":"success","description":"quote","quote":host.quote});
    assert_eq!(quote.response_body(), format!(" {raw}\n").as_bytes());
    assert_eq!(quote.delivery_fee(), 10);
    let plan = quote.into_plan(10, 12).unwrap();
    let tx = synthetic_atomic_beef(plan.outputs());
    let bound = plan.bind(tx.clone()).unwrap();
    assert!(matches!(
        client.send_legacy_single_payment(&bound).await,
        Err(Error::Timeout)
    ));
    client.send_legacy_single_payment(&bound).await.unwrap();
    assert_eq!(*host.reads.lock().unwrap(), 1);
    let writes = host.writes.lock().unwrap();
    assert_eq!(writes[0], writes[1]);
    let body: Value = serde_json::from_slice(&writes[0]).unwrap();
    assert_eq!(body["message"], json!(request().message));
    assert_eq!(
        body["payment"]["outputs"][0]["paymentRemittance"],
        host.quote.unwrap()["operatorTarget"]["paymentRemittance"]
    );
    assert_eq!(body["payment"]["tx"], json!(tx));
}

#[tokio::test]
async fn adopted_quote_rejects_other_target_and_unapproved_terms() {
    let host = quoted_host();
    let client = Client::new(URL, host.clone()).unwrap();
    let operator = key(2).to_public_key().to_der_hex();
    let sender = key(1).to_public_key().to_der_hex();
    let mut req = request();
    req.message.message_box = "other".into();
    assert!(client
        .request_single_payment_quote(&req, &operator, &sender)
        .await
        .is_err());
    assert_eq!(*host.reads.lock().unwrap(), 0);
    for (price, cap) in [(9, 12), (10, 9)] {
        let quote = client
            .request_single_payment_quote(&request(), &operator, &sender)
            .await
            .unwrap();
        assert!(quote.into_plan(price, cap).is_err());
    }
    let mut other = quoted_host();
    other.quote.as_mut().unwrap()["operatorTarget"]["lockingScript"] =
        json!(format!("76a914{}88ac", "cd".repeat(20)));
    let other_plan = quoted_plan(other, 10, 12).await.unwrap();
    let plan = quoted_plan(host, 10, 12).await.unwrap();
    assert!(plan
        .bind(synthetic_atomic_beef(other_plan.outputs()))
        .is_err());
}

#[tokio::test]
async fn ordinary_inbox_quotes_only_the_requested_box() {
    let host = Host {
        expected_box: Some("inbox"),
        ..quoted_host()
    };
    let client = Client::new(URL, host.clone()).unwrap();
    let operator = key(2).to_public_key().to_der_hex();
    let sender = key(1).to_public_key().to_der_hex();
    let mut req = request();
    for name in ["Inbox", "other_inbox", "payment_inbox_extra"] {
        req.message.message_box = name.into();
        assert!(client
            .request_single_payment_quote(&req, &operator, &sender)
            .await
            .is_err());
    }
    assert_eq!(*host.reads.lock().unwrap(), 0);

    req.message.message_box = "inbox".into();
    let quote = client
        .request_single_payment_quote(&req, &operator, &sender)
        .await
        .unwrap();
    assert_eq!(quote.message().message_box, "inbox");
    assert_eq!(quote.delivery_fee(), 10);
    assert_eq!(quote.into_plan(10, 10).unwrap().outputs()[0].satoshis, 10);
    assert_eq!(*host.reads.lock().unwrap(), 1);
    assert!(host.writes.lock().unwrap().is_empty());
}
