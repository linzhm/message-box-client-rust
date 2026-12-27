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
    fee: i32,
    unsigned: bool,
    changed: bool,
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
        } else {
            assert_eq!(r.url.path(), "/permissions/quote");
            json!({"status":"success","description":"quote","quote":{"deliveryFee":10,"recipientFee":self.fee}})
        };
        Ok((
            Response {
                status: 200,
                body: body.to_string().into_bytes(),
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
