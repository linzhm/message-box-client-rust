#![cfg(feature = "experimental-auth")]
mod support;

use async_trait::async_trait;
use message_box_client::{
    bsv::{
        primitives::private_key::PrivateKey,
        transaction::beef::Beef,
        wallet::{
            error::WalletError,
            interfaces::{
                ActionResultStatus, CreateActionResult, InternalizeActionResult, SendWithResult,
                WalletInterface,
            },
            proto_wallet::ProtoWallet,
            serializer::{
                create_action,
                frame::{read_request_frame, write_result_frame},
                internalize_action,
            },
            substrates::{WalletClient, WalletWire, WalletWireCall, WalletWireProcessor},
        },
    },
    paid_auth_fetch::{PaidAuthFetch, PaymentTransport, RequestChargeAuthorization},
    AckRequest, Client, Error, ListRequest, Message, RecipientPaymentPlan, SendRequest,
};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use support::{synthetic_atomic_beef, synthetic_atomic_beef_from};

#[derive(Default, Debug)]
struct Calls {
    prepared: Vec<String>,
    submitted: Vec<String>,
    accepted: usize,
}

struct SyntheticWallet {
    auth: WalletWireProcessor<ProtoWallet>,
    calls: Arc<Mutex<Calls>>,
}

#[async_trait]
impl WalletWire for SyntheticWallet {
    async fn transmit_to_wallet(&self, bytes: &[u8]) -> Result<Vec<u8>, WalletError> {
        let frame = read_request_frame(bytes)?;
        let output = match WalletWireCall::try_from(frame.call)? {
            WalletWireCall::CreateAction => {
                let args = create_action::deserialize_create_action_args(&frame.params)?;
                let options = args.options.unwrap();
                let mut calls = self.calls.lock().unwrap();
                let mut result = CreateActionResult {
                    txid: None,
                    tx: None,
                    no_send_change: None,
                    send_with_results: None,
                    signable_transaction: None,
                };
                if let Some(existing) = options.send_with {
                    assert_eq!(
                        existing.as_slice(),
                        &calls.prepared[calls.submitted.len()..]
                    );
                    assert_eq!(existing.len(), 1);
                    calls.submitted.extend(existing.iter().cloned());
                    result.send_with_results = Some(
                        existing
                            .into_iter()
                            .map(|txid| SendWithResult {
                                txid,
                                status: ActionResultStatus::Unproven,
                            })
                            .collect(),
                    );
                } else {
                    if std::env::var_os("MESSAGEBOX_HINT").is_some() {
                        assert_eq!(options.known_txids, Some(vec!["ab".repeat(32)]));
                    } else {
                        assert!(options.known_txids.is_none());
                    }
                    let encoded = serde_json::to_value(&options).unwrap();
                    assert_eq!(encoded["noSend"], true);
                    assert_eq!(encoded["acceptDelayedBroadcast"], false);
                    assert_eq!(encoded["randomizeOutputs"], false);
                    let outputs = args.outputs.unwrap();
                    assert_eq!(outputs.len(), 1);
                    if std::env::var_os("MESSAGEBOX_ALL_ROUTES").is_some() {
                        assert_eq!(
                            outputs[0].satoshis,
                            [61, 55, 50, 50, 50, 50, 50, 50, 50][calls.prepared.len()]
                        );
                    } else {
                        assert_eq!(outputs[0].satoshis, 55);
                    }
                    let tx = synthetic_atomic_beef(&outputs);
                    let txid = Beef::from_binary(&mut tx.as_slice())
                        .unwrap()
                        .atomic_txid
                        .unwrap();
                    calls.prepared.push(txid.clone());
                    result.txid = Some(txid);
                    result.tx = Some(tx);
                }
                create_action::serialize_create_action_result(&result)?
            }
            WalletWireCall::InternalizeAction => {
                let args = internalize_action::deserialize_internalize_action_args(&frame.params)?;
                assert_eq!(args.outputs.len(), 1);
                assert_eq!(args.description, "MessageBox delivery payment");
                self.calls.lock().unwrap().accepted += 1;
                internalize_action::serialize_internalize_action_result(&InternalizeActionResult {
                    accepted: true,
                })?
            }
            _ => return Ok(self.auth.process(bytes).await),
        };
        Ok(write_result_frame(Some(&output), None))
    }
}

fn scalar(value: u8) -> PrivateKey {
    PrivateKey::from_hex(&format!("{value:064x}")).unwrap()
}

fn wallet(scalar_value: u8, calls: Arc<Mutex<Calls>>) -> Arc<WalletClient<SyntheticWallet>> {
    Arc::new(WalletClient::new(SyntheticWallet {
        auth: WalletWireProcessor::new(ProtoWallet::new(scalar(scalar_value))),
        calls,
    }))
}

#[tokio::test]
#[ignore = "requires the local Rust or pinned TypeScript authenticated wallet fixture"]
async fn ordinary_client_negotiates_once_and_checks_the_signed_receipt() {
    let origin = std::env::var("MESSAGEBOX_PAID_HTTP_ORIGIN").unwrap();
    assert_eq!(
        url::Url::parse(&origin).unwrap().host_str(),
        Some("127.0.0.1")
    );
    let mode = match std::env::var("MESSAGEBOX_PAID_HTTP_MODE").unwrap().as_str() {
        "header" => PaymentTransport::Header,
        "multipart" => PaymentTransport::Multipart,
        _ => panic!("expected fixture payment transport"),
    };
    let mixed = std::env::var_os("MESSAGEBOX_PAID_HTTP_MIXED").is_some();
    let operator = scalar(3).to_public_key().to_der_hex();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let wallet = wallet(2, calls.clone());
    let list = ListRequest {
        message_box: "request-payment".into(),
        limit: (mode == PaymentTransport::Header).then_some(1),
        ..Default::default()
    };

    if std::env::var_os("MESSAGEBOX_LOST_RECEIPT").is_some() {
        let auth = PaidAuthFetch::new(&origin, &operator, wallet)
            .unwrap()
            .authorize_once(
                RequestChargeAuthorization::new("POST", "/listMessages", 55, mode).unwrap(),
            )
            .unwrap();
        let client = Client::new(&origin, auth).unwrap();
        let Err(Error::RequestPaymentOutcomeUnknown { transaction_id }) = client.list(&list).await
        else {
            panic!("missing receipt must require reconciliation")
        };
        assert!(client.request_payment_receipt().unwrap().is_none());
        let counts = calls.lock().unwrap();
        assert_eq!(counts.prepared, [transaction_id]);
        assert_eq!(counts.submitted, counts.prepared);
        return;
    }
    let auth = PaidAuthFetch::new(&origin, &operator, wallet.clone()).unwrap();
    let passive = Client::new(&origin, auth).unwrap();
    assert!(matches!(
        passive.list(&list).await,
        Err(Error::Http { status: 402, .. })
    ));

    let auth = PaidAuthFetch::new(&origin, &operator, wallet.clone())
        .unwrap()
        .authorize_once(RequestChargeAuthorization::new("POST", "/listMessages", 54, mode).unwrap())
        .unwrap();
    let over_cap = Client::new(&origin, auth).unwrap();
    assert!(matches!(
        over_cap.list(&list).await,
        Err(Error::Http { status: 402, .. })
    ));
    assert!(calls.lock().unwrap().prepared.is_empty());

    let auth = PaidAuthFetch::new(&origin, &operator, wallet.clone()).unwrap();
    let auth = if mode == PaymentTransport::Multipart {
        auth.with_form_list()
    } else {
        auth
    };
    let auth = auth
        .authorize_once(RequestChargeAuthorization::new("POST", "/listMessages", 55, mode).unwrap())
        .unwrap();
    let client = Client::new(&origin, auth).unwrap();
    if mode == PaymentTransport::Multipart {
        let mut paged = list.clone();
        paged.limit = Some(1);
        assert!(matches!(
            client.list(&paged).await,
            Err(Error::InvalidInput(_))
        ));
        assert!(calls.lock().unwrap().prepared.is_empty());
    }
    assert!(client.list(&list).await.unwrap().messages.is_empty());
    let receipt = client.request_payment_receipt().unwrap().unwrap();
    assert_eq!(receipt.satoshis_paid, 55);
    let replay = client.repeat_submitted_request().await.unwrap();
    assert_eq!(replay.status, 409);
    assert_eq!(
        serde_json::from_slice::<Value>(&replay.body).unwrap()["code"],
        "ERR_PAYMENT_REPLAYED"
    );
    assert!(matches!(
        client.list(&list).await,
        Err(Error::Http { status: 402, .. })
    ));
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.prepared, [receipt.transaction_id]);
        assert_eq!(calls.submitted, calls.prepared);
    }

    if mode == PaymentTransport::Header && std::env::var_os("MESSAGEBOX_HINT").is_some() {
        let changed_calls = Arc::new(Mutex::new(Calls::default()));
        let auth = PaidAuthFetch::new(&origin, &operator, self::wallet(2, changed_calls.clone()))
            .unwrap()
            .authorize_once(
                RequestChargeAuthorization::new("POST", "/listMessages", 55, mode).unwrap(),
            )
            .unwrap();
        let changed = Client::new(&origin, auth).unwrap();
        let Err(Error::RequestPaymentOutcomeUnknown { transaction_id }) = changed.list(&list).await
        else {
            panic!("expected reconciliation")
        };
        assert!(changed.request_payment_receipt().unwrap().is_none());
        let counts = changed_calls.lock().unwrap();
        assert_eq!(counts.prepared, [transaction_id]);
        assert_eq!(counts.submitted, counts.prepared);
    }

    if mixed {
        let auth = PaidAuthFetch::new(&origin, &operator, wallet.clone())
            .unwrap()
            .authorize_once(
                RequestChargeAuthorization::new("POST", "/sendMessage", 55, mode).unwrap(),
            )
            .unwrap();
        let client = Client::new(&origin, auth).unwrap();
        let recipient = scalar(4).to_public_key().to_der_hex();
        let quote = client.quote(&recipient, "paidbox").await.unwrap().quote;
        assert_eq!((quote.delivery_fee, quote.recipient_fee), (7, 19));
        let plan = RecipientPaymentPlan::for_request_pricing(&quote, &recipient, 19)
            .await
            .unwrap();
        let tx = synthetic_atomic_beef_from(std::slice::from_ref(plan.output()), &[0x52]);
        let payment = plan.bind(tx.clone()).unwrap();
        let request = SendRequest {
            message: Message {
                recipient,
                message_id: "automatic-priced-recipient".into(),
                message_box: "paidbox".into(),
                body: "public synthetic delivery".into(),
            },
        };
        let legacy = client
            .prepare_legacy_single_payment(&request, 26, wallet.as_ref(), None)
            .await
            .unwrap();
        let legacy_tx = synthetic_atomic_beef_from(legacy.outputs(), &[0x53]);
        let legacy_payment = legacy.bind(legacy_tx).unwrap();
        assert!(matches!(
            client.send_legacy_single_payment(&legacy_payment).await,
            Err(Error::InvalidInput(_))
        ));
        assert_eq!(calls.lock().unwrap().prepared.len(), 1);
        assert_eq!(calls.lock().unwrap().submitted.len(), 1);

        let sent = client
            .send_with_recipient_payment(&request, &payment)
            .await
            .unwrap();
        assert_eq!(sent.results[0].message_id, request.message.message_id);
        assert_eq!(
            client
                .request_payment_receipt()
                .unwrap()
                .unwrap()
                .satoshis_paid,
            55
        );
        assert_eq!(client.repeat_submitted_request().await.unwrap().status, 409);
        assert_eq!(calls.lock().unwrap().prepared.len(), 2);
        assert_eq!(calls.lock().unwrap().submitted.len(), 2);

        let recipient_calls = Arc::new(Mutex::new(Calls::default()));
        let receiver_wallet = self::wallet(4, recipient_calls.clone());
        let receiver = Client::new(
            &origin,
            PaidAuthFetch::new(&origin, &operator, receiver_wallet.clone()).unwrap(),
        )
        .unwrap();
        let list = ListRequest {
            message_box: "paidbox".into(),
            ..Default::default()
        };
        let rows = receiver.list(&list).await.unwrap().messages;
        let row = rows
            .iter()
            .find(|row| row.message_id == request.message.message_id)
            .unwrap();
        row.accept_recipient_payment(|args| async {
            assert_eq!(args.tx, tx);
            assert_eq!(args.outputs.len(), 1);
            receiver_wallet.internalize_action(args, None).await
        })
        .await
        .unwrap();
        receiver
            .acknowledge(&AckRequest {
                message_ids: vec![row.message_id.clone()],
            })
            .await
            .unwrap();
        assert!(!receiver
            .list(&list)
            .await
            .unwrap()
            .messages
            .iter()
            .any(|item| item.message_id == row.message_id));
        assert_eq!(recipient_calls.lock().unwrap().accepted, 1);
    }
}

#[tokio::test]
#[ignore = "requires the local TypeScript priced route fixture"]
async fn enabled_default_prices_cover_all_post_auth_routes() {
    use message_box_client::{
        ListPermissionsRequest, Pagination, Platform, RegisterDeviceRequest, SetPermissionRequest,
    };
    let origin = std::env::var("MESSAGEBOX_PAID_HTTP_ORIGIN").unwrap();
    assert_eq!(
        url::Url::parse(&origin).unwrap().host_str(),
        Some("127.0.0.1")
    );
    let operator = scalar(3).to_public_key().to_der_hex();
    let owner = scalar(2).to_public_key().to_der_hex();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let wallet = wallet(2, calls.clone());
    for (method, path, price) in [
        ("POST", "/sendMessage", 61),
        ("POST", "/listMessages", 55),
        ("POST", "/acknowledgeMessage", 50),
        ("POST", "/registerDevice", 50),
        ("GET", "/devices", 50),
        ("POST", "/permissions/set", 50),
        ("GET", "/permissions/get", 50),
        ("GET", "/permissions/list", 50),
        ("GET", "/permissions/quote", 50),
    ] {
        let grant =
            RequestChargeAuthorization::new(method, path, price, PaymentTransport::Header).unwrap();
        let auth = PaidAuthFetch::new(&origin, &operator, wallet.clone())
            .unwrap()
            .authorize_once(grant)
            .unwrap();
        let client = Client::new(&origin, auth).unwrap();
        match path {
            "/sendMessage" => {
                client
                    .send(&SendRequest {
                        message: Message {
                            recipient: owner.clone(),
                            message_box: "prices".into(),
                            message_id: "price-one".into(),
                            body: "x".into(),
                        },
                    })
                    .await
                    .unwrap();
            }
            "/listMessages" => {
                let rows = client
                    .list(&ListRequest {
                        message_box: "prices".into(),
                        limit: Some(1),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                assert_eq!(rows.messages[0].message_id, "price-one");
            }
            "/acknowledgeMessage" => {
                client
                    .acknowledge(&AckRequest {
                        message_ids: vec!["price-one".into()],
                    })
                    .await
                    .unwrap();
            }
            "/registerDevice" => {
                client
                    .register_device(&RegisterDeviceRequest {
                        fcm_token: "synthetic-pricing-device".into(),
                        device_id: Some("pricing".into()),
                        platform: Some(Platform::Web),
                    })
                    .await
                    .unwrap();
            }
            "/devices" => {
                assert!(client
                    .devices(&Pagination::default())
                    .await
                    .unwrap()
                    .devices
                    .iter()
                    .any(|d| d.device_id.as_deref() == Some("pricing")));
            }
            "/permissions/set" => {
                client
                    .set_permission(&SetPermissionRequest {
                        message_box: "prices".into(),
                        sender: None,
                        recipient_fee: 19,
                    })
                    .await
                    .unwrap();
            }
            "/permissions/get" => {
                assert_eq!(
                    client
                        .permission("prices", None)
                        .await
                        .unwrap()
                        .permission
                        .unwrap()
                        .recipient_fee,
                    19
                );
            }
            "/permissions/list" => {
                assert!(client
                    .permissions(&ListPermissionsRequest::default())
                    .await
                    .unwrap()
                    .permissions
                    .iter()
                    .any(|p| p.message_box == "prices" && p.recipient_fee == 19));
            }
            "/permissions/quote" => {
                assert_eq!(
                    client
                        .quote(&owner, "prices")
                        .await
                        .unwrap()
                        .quote
                        .recipient_fee,
                    19
                );
            }
            _ => unreachable!(),
        }
        assert_eq!(
            client
                .request_payment_receipt()
                .unwrap()
                .unwrap()
                .satoshis_paid,
            price
        );
        println!("{method} {path} {price}");
    }
    let counts = calls.lock().unwrap();
    assert_eq!(counts.prepared.len(), 9);
    assert_eq!(counts.submitted, counts.prepared);
}
