use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use message_box_client::{
    bsv::{
        script::locking_script::LockingScript,
        transaction::{
            beef::{Beef, BEEF_V2},
            transaction::Transaction,
            transaction_input::TransactionInput,
            transaction_output::TransactionOutput,
        },
        wallet::interfaces::{CreateActionOutput, InternalizeActionResult},
    },
    transport::{Request, Response, Transport},
    AckRequest, BatchRecipient, Client, Error, ListRequest, Success,
};
use serde_json::{json, Value};
use std::sync::Mutex;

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

struct Replay<'a> {
    fixture: &'a Value,
    requests: Mutex<Vec<Request>>,
}

#[async_trait]
impl Transport for &Replay<'_> {
    async fn execute(&self, request: Request) -> Result<Response, Error> {
        let exchange = match request.url.path() {
            "/permissions/quote" => {
                let recipients = request
                    .url
                    .query_pairs()
                    .filter(|(key, _)| key == "recipient")
                    .map(|(_, value)| value.into_owned())
                    .collect::<Vec<_>>();
                assert_eq!(json!(recipients), self.fixture["recipients"]);
                &self.fixture["quote"]
            }
            "/sendMessage" => &self.fixture["sent"],
            path @ ("/listMessages" | "/acknowledgeMessage") => {
                let body: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
                let (case, id) = if path == "/listMessages" {
                    ("listed", &body["messageId"])
                } else {
                    ("acknowledged", &body["messageIds"][0])
                };
                let index = self.fixture["ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .position(|item| item == id)
                    .unwrap();
                &self.fixture[case][index]
            }
            path => panic!("unexpected route {path}"),
        };
        self.requests.lock().unwrap().push(request);
        Ok(Response {
            status: exchange["status"].as_u64().unwrap() as u16,
            body: serde_json::to_vec(&exchange["body"]).unwrap(),
        })
    }
}

#[tokio::test]
#[ignore = "requires the pinned TS paid-batch fixture and uses only injected transport"]
async fn recipient_batch_matches_pinned_ts() {
    let fixture: Value = serde_json::from_slice(
        &std::fs::read(std::env::var_os("MESSAGEBOX_PAID_BATCH_FIXTURE").unwrap()).unwrap(),
    )
    .unwrap();
    let pin = "0eb7779e792bfe724a8ec5c7076c59704eccc414";
    assert_eq!(fixture["upstream"], pin);
    let transport = Replay {
        fixture: &fixture,
        requests: Mutex::new(Vec::new()),
    };
    let client = Client::new("http://127.0.0.1:5002", &transport).unwrap();
    let batch = fixture["recipients"]
        .as_array()
        .unwrap()
        .iter()
        .zip(fixture["ids"].as_array().unwrap())
        .map(|(recipient, id)| BatchRecipient {
            recipient: recipient.as_str().unwrap(),
            message_id: id.as_str().unwrap(),
        })
        .collect::<Vec<_>>();
    let message_box = fixture["request"]["message"]["messageBox"]
        .as_str()
        .unwrap();
    let ciphertext = STANDARD
        .decode(fixture["ciphertext"].as_str().unwrap())
        .unwrap();

    assert!(matches!(
        client
            .prepare_recipient_batch(message_box, &batch, &ciphertext, 41)
            .await,
        Err(Error::InvalidInput(_))
    ));
    let plan = client
        .prepare_recipient_batch(message_box, &batch, &ciphertext, 42)
        .await
        .unwrap();
    assert_eq!(plan.total_recipient_fee(), 42);
    assert_eq!(
        plan.outputs()
            .iter()
            .map(|output| output.satoshis)
            .collect::<Vec<_>>(),
        [19, 23]
    );
    let tx = synthetic_atomic_beef(plan.outputs());
    let ready = plan.bind(tx).unwrap();
    let sent = client.send_recipient_batch(&ready).await.unwrap();
    assert_eq!(sent.len(), batch.len());

    for (index, target) in batch.iter().enumerate() {
        assert_eq!(sent[index].recipient, target.recipient);
        assert_eq!(sent[index].message_id, target.message_id);
        let list = client
            .list(&ListRequest {
                message_box: message_box.to_owned(),
                message_id: Some(target.message_id.to_owned()),
                ..Default::default()
            })
            .await
            .unwrap();
        let [row] = list.messages.as_slice() else {
            panic!("expected one recipient receipt")
        };
        assert_eq!(row.message_id, target.message_id);
        assert_eq!(row.sender, fixture["sender"]);
        let payment = &fixture["request"]["payment"];
        let expected = &payment["outputs"][index];
        row.accept_recipient_payment(|args| async move {
            assert_eq!(json!(args.tx), payment["tx"]);
            assert_eq!(json!(args.outputs), json!([expected]));
            Ok(InternalizeActionResult { accepted: true })
        })
        .await
        .unwrap();
        let ack = client
            .acknowledge(&AckRequest {
                message_ids: vec![target.message_id.to_owned()],
            })
            .await
            .unwrap();
        assert_eq!(ack.status, Success::Success);
    }

    let requests = transport.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/permissions/quote",
            "/permissions/quote",
            "/sendMessage",
            "/listMessages",
            "/acknowledgeMessage",
            "/listMessages",
            "/acknowledgeMessage"
        ]
    );
    let outbound: Value = serde_json::from_slice(requests[2].body.as_ref().unwrap()).unwrap();
    assert_eq!(outbound["message"], fixture["request"]["message"]);
    let outputs = outbound["payment"]["outputs"].as_array().unwrap();
    assert_eq!(outputs.len(), 2);
    for (index, output) in outputs.iter().enumerate() {
        assert_eq!(output["outputIndex"], index);
        assert_eq!(
            output["paymentRemittance"]["senderIdentityKey"],
            fixture["request"]["payment"]["outputs"][index]["paymentRemittance"]
                ["senderIdentityKey"]
        );
    }
    if let Some(path) = std::env::var_os("MESSAGEBOX_PAID_BATCH_OUTPUT") {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        serde_json::to_writer_pretty(file, &json!({"upstream":pin,"request":outbound})).unwrap();
    }
}
