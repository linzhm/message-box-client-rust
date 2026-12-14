//! Pinned 0eb7779e synthetic recipient-only acceptance. No spendable inputs.
use message_box_client::{
    bsv::{
        script::locking_script::LockingScript,
        transaction::{
            beef::{Beef, BEEF_V2},
            transaction::Transaction,
            transaction_input::TransactionInput,
            transaction_output::TransactionOutput,
        },
        wallet::interfaces::CreateActionOutput,
    },
    Error, RecipientPaymentPlan,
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

#[tokio::test]
#[ignore = "requires the pinned TS recipient-only fixture; all transport is injected"]
async fn recipient_only_matches_pinned_ts() {
    use async_trait::async_trait;
    use message_box_client::{
        bsv::wallet::interfaces::InternalizeActionResult,
        transport::{Request, Response, Transport},
        AckRequest, Client, ListRequest, Message, SendRequest, Success,
    };
    use serde_json::{json, Value};
    use std::sync::Mutex;

    struct Replay<'a> {
        fixture: &'a Value,
        requests: Mutex<Vec<Request>>,
    }
    #[async_trait]
    impl Transport for &Replay<'_> {
        async fn execute(&self, request: Request) -> Result<Response, Error> {
            let case = match request.url.path() {
                "/permissions/quote" => "quote",
                "/sendMessage" => "sent",
                "/listMessages" => "listed",
                "/acknowledgeMessage" => "acknowledged",
                path => panic!("unexpected route {path}"),
            };
            self.requests.lock().unwrap().push(request);
            let exchange = &self.fixture[case];
            Ok(Response {
                status: exchange["status"].as_u64().unwrap() as u16,
                body: serde_json::to_vec(&exchange["body"]).unwrap(),
            })
        }
    }

    let fixture: Value = serde_json::from_slice(
        &std::fs::read(std::env::var_os("MESSAGEBOX_RECIPIENT_ONLY_FIXTURE").unwrap()).unwrap(),
    )
    .unwrap();
    let pin = "0eb7779e792bfe724a8ec5c7076c59704eccc414";
    assert_eq!(fixture["upstream"], pin);
    let transport = Replay {
        fixture: &fixture,
        requests: Mutex::new(Vec::new()),
    };
    let client = Client::new("http://127.0.0.1:5002", &transport).unwrap();
    let fields = &fixture["request"]["message"];
    let request = SendRequest {
        message: Message {
            recipient: fields["recipient"].as_str().unwrap().to_owned(),
            message_box: fields["messageBox"].as_str().unwrap().to_owned(),
            message_id: fields["messageId"].as_str().unwrap().to_owned(),
            body: fields["body"].as_str().unwrap().to_owned(),
        },
    };
    let message = &request.message;
    let quote = client
        .quote(&message.recipient, &message.message_box)
        .await
        .unwrap();
    assert_eq!(
        (quote.quote.delivery_fee, quote.quote.recipient_fee),
        (0, 19)
    );
    assert!(matches!(
        RecipientPaymentPlan::new(&quote.quote, &message.recipient, 18).await,
        Err(Error::InvalidInput(_))
    ));
    let plan = RecipientPaymentPlan::new(&quote.quote, &message.recipient, 19)
        .await
        .unwrap();
    assert_eq!(plan.output().satoshis, 19);
    let tx = synthetic_atomic_beef(std::slice::from_ref(plan.output()));
    let payment = plan.bind(tx).unwrap();
    let sent = client
        .send_with_recipient_payment(&request, &payment)
        .await
        .unwrap();
    assert_eq!(sent.results[0].message_id, message.message_id);

    let listed = client
        .list(&ListRequest {
            message_box: message.message_box.clone(),
            message_id: Some(message.message_id.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let [received] = listed.messages.as_slice() else {
        panic!("expected one listed paid message");
    };
    assert_eq!(received.message_id, message.message_id);
    assert_eq!(received.sender, fixture["sender"]);
    let expected = &fixture["request"]["payment"];
    received
        .accept_recipient_payment(|args| async move {
            assert_eq!(json!(args.tx), expected["tx"]);
            assert_eq!(json!(args.outputs), expected["outputs"]);
            Ok(InternalizeActionResult { accepted: true })
        })
        .await
        .unwrap();
    let ack = client
        .acknowledge(&AckRequest {
            message_ids: vec![message.message_id.clone()],
        })
        .await
        .unwrap();
    assert_eq!(ack.status, Success::Success);

    let requests = transport.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/permissions/quote",
            "/sendMessage",
            "/listMessages",
            "/acknowledgeMessage"
        ]
    );
    let outbound: Value = serde_json::from_slice(requests[1].body.as_ref().unwrap()).unwrap();
    assert_eq!(outbound["message"], fixture["request"]["message"]);
    let outputs = outbound["payment"]["outputs"].as_array().unwrap();
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0]["outputIndex"], 0);
    assert_eq!(
        outputs[0]["paymentRemittance"]["senderIdentityKey"],
        fixture["request"]["payment"]["outputs"][0]["paymentRemittance"]["senderIdentityKey"]
    );

    if let Some(path) = std::env::var_os("MESSAGEBOX_RECIPIENT_ONLY_OUTPUT") {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        serde_json::to_writer_pretty(file, &json!({"upstream":pin,"request":outbound})).unwrap();
    }
}
