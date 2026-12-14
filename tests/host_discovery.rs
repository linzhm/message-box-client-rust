#![cfg(feature = "host-discovery")]

use message_box_client::{
    bsv::services::{overlay_tools::LookupAnswer, ServicesError},
    host_discovery::lookup_advertised_hosts,
    Error,
};
use serde_json::{json, Value};

fn fixture() -> Value {
    serde_json::from_str(include_str!("../interop/fixtures/host-discovery-v1.json")).unwrap()
}

#[tokio::test]
async fn lookup_binds_identity_and_keeps_unverified_advertisements_out() {
    let fixture = fixture();
    assert_eq!(
        fixture["upstream"],
        "0eb7779e792bfe724a8ec5c7076c59704eccc414"
    );
    let recipient = fixture["recipient"].as_str().unwrap();
    let message_box = fixture["messageBox"].as_str().unwrap();
    let answer = serde_json::from_value::<LookupAnswer>(fixture["answer"].clone()).unwrap();
    let expected_query = fixture["question"].clone();
    let result = lookup_advertised_hosts(recipient, message_box, |question| async move {
        assert_eq!(serde_json::to_value(question).unwrap(), expected_query);
        Ok(answer)
    })
    .await
    .unwrap();
    assert_eq!(result.recipient, recipient);
    assert_eq!(result.message_box, message_box);
    assert!(result.signed_advertisements.is_empty());
    assert_eq!(result.malformed_outputs, 0);
    assert_eq!(result.unverified_signatures, 1);
}

#[tokio::test]
async fn discovery_distinguishes_empty_answers_from_transport_failure() {
    let fixture = fixture();
    let recipient = fixture["recipient"].as_str().unwrap();
    let message_box = fixture["messageBox"].as_str().unwrap();
    let empty = lookup_advertised_hosts(recipient, message_box, |question| async move {
        assert_eq!(question.service, "ls_messagebox");
        assert_eq!(question.query, json!({"identityKey":recipient}));
        Ok(LookupAnswer::OutputList {
            outputs: Vec::new(),
        })
    })
    .await
    .unwrap();
    assert!(empty.signed_advertisements.is_empty());
    assert_eq!(
        (empty.malformed_outputs, empty.unverified_signatures),
        (0, 0)
    );

    let offline = lookup_advertised_hosts(recipient, message_box, |_| async {
        Err(ServicesError::Overlay("fixture lookup unavailable".into()))
    })
    .await;
    assert!(matches!(offline, Err(Error::HostLookup(_))));
}

use message_box_client::{
    bsv::services::overlay_tools::{LookupResolver, LookupResolverConfig, Network},
    transport::{Request, Response, Transport},
    Client,
};

struct Pinned;
#[async_trait::async_trait]
impl Transport for Pinned {
    async fn execute(&self, request: Request) -> Result<Response, Error> {
        assert_eq!(
            request.url.origin().ascii_serialization(),
            "https://chosen.example.org"
        );
        assert_eq!(request.url.path(), "/permissions/quote");
        Ok(Response {
            status: 200,
            body: serde_json::to_vec(&json!({"status":"success","description":"quote","quote":{"deliveryFee":0,"recipientFee":0}})).unwrap(),
        })
    }
}

async fn replay(f: Value) -> message_box_client::host_discovery::HostDiscovery {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let resolver = LookupResolver::new(LookupResolverConfig {
        network: Network::Local,
        slap_trackers: Some(vec![]),
        host_overrides: [("ls_messagebox".to_string(), vec![host])].into(),
        ..Default::default()
    });
    let question = f["question"].clone();
    let body = f["answer"].to_string();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut input = BufReader::new(&stream);
        let mut lines = input.by_ref().lines();
        assert_eq!(lines.next().unwrap().unwrap(), "POST /lookup HTTP/1.1");
        let len = lines
            .map(Result::unwrap)
            .take_while(|line| !line.is_empty())
            .filter_map(|line| {
                line.to_lowercase()
                    .strip_prefix("content-length: ")?
                    .parse::<usize>()
                    .ok()
            })
            .last()
            .unwrap();
        let mut bytes = vec![0; len];
        input.read_exact(&mut bytes).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), question);
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    let client = Client::new("https://chosen.example.org", Pinned).unwrap();
    let recipient = f["recipient"].as_str().unwrap();
    let result = client
        .query_advertisements(recipient, "inbox", &resolver)
        .await
        .unwrap();
    server.join().unwrap();
    client.quote(recipient, "inbox").await.unwrap();
    result
}

#[tokio::test]
async fn sdk_lookup_keeps_configured_origin() {
    let result = replay(fixture()).await;
    assert_eq!(result.unverified_signatures, 1);
    assert!(result.signed_advertisements.is_empty());
}
