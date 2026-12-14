mod support;

use async_trait::async_trait;
use message_box_client::{
    bsv::{
        primitives::private_key::PrivateKey,
        wallet::{interfaces::InternalizeActionResult, proto_wallet::ProtoWallet},
    },
    transport::{Request, Response, Transport},
    AckRequest, Client, Error, ListRequest, Message, SendRequest, Success,
};
use serde_json::{json, Value};
use std::sync::Mutex;
use support::synthetic_atomic_beef;

struct Fixture<'a> {
    case: &'a Value,
    requests: Mutex<Vec<Request>>,
}

#[async_trait]
impl Transport for &Fixture<'_> {
    async fn execute(&self, request: Request) -> Result<Response, Error> {
        let name = match request.url.path() {
            "/permissions/quote" => "quote",
            "/sendMessage" => "sent",
            "/listMessages" => "listed",
            "/acknowledgeMessage" => "acknowledged",
            other => panic!("unexpected route {other}"),
        };
        self.requests.lock().unwrap().push(request);
        Ok(Response {
            status: self.case[name]["status"].as_u64().unwrap() as u16,
            body: serde_json::to_vec(&self.case[name]["body"]).unwrap(),
        })
    }
    async fn execute_with_identity(
        &self,
        request: Request,
    ) -> Result<(Response, Option<String>), Error> {
        Ok((
            self.execute(request).await?,
            Some(self.case["operator"].as_str().unwrap().into()),
        ))
    }
}

#[tokio::test]
#[ignore = "requires a pinned public single-send fixture and uses only injected transport"]
async fn legacy_single_matches_pinned_ts() {
    let case: Value = serde_json::from_slice(
        &std::fs::read(std::env::var_os("MESSAGEBOX_PAID_SINGLE_FIXTURE").unwrap()).unwrap(),
    )
    .unwrap();
    let pin = "0eb7779e792bfe724a8ec5c7076c59704eccc414";
    assert_eq!(case["upstream"], pin);
    let fixture = Fixture {
        case: &case,
        requests: Mutex::new(Vec::new()),
    };
    let client = Client::new("http://127.0.0.1:5002", &fixture).unwrap();
    let message: Message = serde_json::from_value(case["request"]["message"].clone()).unwrap();
    let recipient_fee = case["recipientFee"].as_u64().unwrap();
    if case["mode"] != "split" {
        let request = SendRequest {
            message: message.clone(),
        };
        let wallet = ProtoWallet::new(PrivateKey::from_hex(&format!("{:064x}", 22)).unwrap());
        assert!(matches!(
            client
                .prepare_legacy_single_payment(&request, 36 + recipient_fee, &wallet, None)
                .await,
            Err(Error::InvalidInput(_))
        ));
        let plan = client
            .prepare_legacy_single_payment(&request, 37 + recipient_fee, &wallet, None)
            .await
            .unwrap();
        assert_eq!(plan.operator_identity(), case["operator"].as_str().unwrap());
        let mut outputs = plan.outputs().to_vec();
        let amounts = if recipient_fee > 0 {
            vec![37, 19]
        } else {
            vec![37]
        };
        assert_eq!(
            outputs
                .iter()
                .map(|output| output.satoshis)
                .collect::<Vec<_>>(),
            amounts
        );
        let mut change = outputs[0].clone();
        change.satoshis = 5;
        change.locking_script = Some(vec![0x51]);
        outputs.push(change);
        let payment = plan.bind(synthetic_atomic_beef(&outputs)).unwrap();
        let sent = client.send_legacy_single_payment(&payment).await.unwrap();
        assert_eq!(json!(sent), case["sent"]["body"]);
    }

    let page = client
        .list(&ListRequest {
            message_box: message.message_box.clone(),
            message_id: Some(message.message_id.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let [row] = page.messages.as_slice() else {
        panic!("expected one message")
    };
    assert_eq!(row.message_id, message.message_id);
    assert_eq!(row.sender, case["sender"]);
    if recipient_fee > 0 {
        let expected = &case["request"]["payment"];
        row.accept_recipient_payment(|args| async move {
            assert_eq!(json!(args.tx), expected["tx"]);
            let actual = json!(args.outputs);
            let outputs = expected["outputs"].as_array().unwrap();
            assert_eq!(actual.as_array().unwrap().len(), outputs.len() - 1);
            for (output, reference) in actual.as_array().unwrap().iter().zip(&outputs[1..]) {
                assert_eq!(output["outputIndex"], reference["outputIndex"]);
                assert_eq!(output["paymentRemittance"], reference["paymentRemittance"]);
            }
            Ok(InternalizeActionResult { accepted: true })
        })
        .await
        .unwrap();
    } else {
        assert_eq!(
            serde_json::from_str::<Value>(&row.body).unwrap(),
            json!({"message":message.body})
        );
    }
    let ack = client
        .acknowledge(&AckRequest {
            message_ids: vec![message.message_id],
        })
        .await
        .unwrap();
    assert_eq!(ack.status, Success::Success);

    if let Some(path) = std::env::var_os("MESSAGEBOX_PAID_SINGLE_OUTPUT") {
        let requests = fixture.requests.lock().unwrap();
        let send = requests
            .iter()
            .find(|request| request.url.path() == "/sendMessage")
            .unwrap();
        let outbound: Value = serde_json::from_slice(send.body.as_ref().unwrap()).unwrap();
        assert_eq!(outbound["message"], case["request"]["message"]);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        serde_json::to_writer_pretty(file, &json!({"upstream":pin, "request":outbound})).unwrap();
    }
}
