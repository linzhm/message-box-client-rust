# message-box-client-rust

An independent typed Rust MessageBox **wire client candidate**, with passing real
TypeScript and Rust loopback lifecycle tests. It does not depend on Kernel or MOSAIC.
This is local development, not a published or production-ready release.

## Use

The default crate provides `Client<T: Transport>`, typed requests/responses and
structured errors. Supply an authenticated transport; the trait does not itself
establish identity. The optional `experimental-auth` feature reuses official
`bsv-sdk` AuthFetch with a concrete non-paying `ProtoWallet`.

```rust,no_run
use message_box_client::{Client, ListRequest};
use message_box_client::transport::Transport;

async fn receive<T: Transport>(transport: T) -> Result<(), message_box_client::Error> {
    let client = Client::new("http://127.0.0.1:5002", transport)?;
    let page = client.list(&ListRequest {
        message_box: "inbox".into(), limit: Some(10), ..Default::default()
    }).await?;
    for message in page.messages {
        // Persist/process before explicitly acknowledging. body is the stored wire string.
        println!("{}", message.message_id);
    }
    Ok(())
}
```

`examples/loopback.rs` shows ephemeral SDK wallet construction:
`cargo run --locked --features experimental-auth --example loopback` expects an
isolated server on port 5001. The full acceptance harness uses port 5002 instead.
No production host or secret is implicit.

Methods: `send`, `list`, `acknowledge`, `register_device`, `devices`,
`set_permission`, `permission`, `permissions`, and single-recipient `quote`.
All map to the exact pinned HTTP routes; no resource-path API is invented.
A send takes an explicit message ID, recipient and serialized body. The pinned
server stores `body` as a JSON envelope containing `message` (and possibly
`payment`). Listing returns that stored string unchanged. This layer neither
automatically encrypts/decrypts nor processes received payments, auto-acks, or
walks pages. Callers must not mistake it for full high-level TS MessageBoxClient
behavior. Batch send, FCM delivery, PayMessage and MOSAIC drivers are
outside this candidate. Device API calls only manage registrations.

## Receive change notifications on loopback

Enable `experimental-live` for direct WebSocket on a numeric HTTP loopback
origin. Use the same `Client<AuthTransport>` and a trusted server identity.
The SDK authenticates the session with the client's existing wallet. Only
the wallet's own room can be joined. Subscription waits for room confirmation.

```rust,ignore
let mut inbox = client.subscribe("inbox", &server_identity).await?;
let pending = client.list(&request).await?; // request.message_box == "inbox"
// Process pending pages, then wait for hints between periodic reads.
let hint = inbox.changed().await?;
let refreshed = client.list(&request).await?;
```

A hint carries only an ID. It proves no fulfillment and triggers no model,
ACK, send or payment. Keep listing periodically because hints can be lost.
On disconnect drop the subscription, call `client.reconnect()` if the HTTP
session also needs resetting, subscribe again, then list all pending pages.
Reconcile by sender and message ID. The caller decides when to acknowledge.

[Loopback evidence and scope](interop/RUST_SERVER.md#receive-only-live-rooms)

## Operator delivery for one message

This subset of #4 uses the existing legacy JSON body. It does not implement
#5 BRC-105 request fees, batches or recipient payments. Use only an isolated
authenticated loopback host and disposable Regtest accounts for evaluation.

1. For dynamic terms, call
   `request_single_payment_quote(&request, expected_operator, authenticated_sender)`.
   Inspect `delivery_fee()` and retain `response_body()` before consuming the offer.
   These are the exact transport body bytes. The transport reports the operator
   checked by `operator_identity()` and supplies no transferable signature proof.
   `sender_identity()` is the caller's transport identity checked against the
   remittance. `origin()` and `message()` preserve local context. Only the box,
   recipient and target flag go to GET /permissions/quote. The operator does
   not attest to the message ID or body through this request.
   After the host adopts terms for this offer, call
   `quote.into_plan(contract_price, maximum_payment)` with an independent wallet
   cap. This consumes the original target without another request. A quote
   grants no spending authority.

   For a contract price known in advance, call
   `prepare_quoted_single_payment(&request, expected_operator, authenticated_sender, contract_price, maximum_payment)`.
   Use the transport's existing sender public identity and a trusted operator
   identity. The authenticated GET adds `operatorTarget=1` for `inbox` or `payment_inbox`.
   The positive delivery fee and target amount must equal the contract price
   within budget, with zero recipient fee. The plan exposes the quoted P2PKH
   output and keeps the original wallet payment remittance for delivery.
   The host trusts the pinned operator for script ownership. No wallet or
   payer-side derivation is needed to plan. Stop on a missing or invalid target.

   For legacy payer-side derivation only, call `prepare_legacy_single_payment(&request, 10, &wallet, originator)`.
   The signed quote must have a positive delivery fee within the supplied
   cap and zero recipient fee. Verify `operator_identity()` against the
   intended server and inspect `outputs()` before authorizing any action.
   The caller must use the same sender identity for payment and transport.
2. The caller owns approval, signing, network fees and submission. The cap
   covers only delivery. Preserve output zero, using the plan's action options
   and description. Pass the resulting Atomic BEEF bytes to `plan.bind(tx)`.
   Binding checks the subject output script and amount. Only the receiving
   wallet and chain can establish actual settlement.
3. Call `send_legacy_single_payment(&bound)`. Keep the same bound value
   while the outcome is uncertain. Reconcile first. For a recoverable failure,
   explicitly resubmit that value on the original origin with the same sender.
   Never create another wallet action to retry. A completed replay can return
   HTTP 409. There is no automatic retry or persistent client journal.

The transport must supply the authenticated signer of each response. The
send response check occurs after transmission and cannot prevent a redirect.

## Authentication limits

`experimental-auth` is deliberately opt-in. Official rs-sdk is pinned at
`99d2313f2ede48a465aa8be1907d26d098aac8fd` in Cargo.toml and Cargo.lock.
Its AuthFetch handles real BRC-103/104 signatures and sessions; this crate does
not implement cryptography. The adapter accepts only `ProtoWallet`, whose
`create_action` is not implemented, so SDK 402 handling cannot create or broadcast
a payment. A 402 may be exposed as an SDK authentication/payment error rather than
`Error::Http`; retry count zero would not disable SDK payments.

**Deployment limitations (not additional free-API protocol requirements):** the SDK HTTP transport follows redirects and exposes no
client injection to disable them; a redirect may forward message bytes and custom
authentication headers to another origin. Initial URL validation does not constrain
redirects. The adapter does not enforce a pre-request server identity pin. Use only
controlled test endpoints and synthetic keys for this experimental adapter. Redirect control and expected-identity pinning are
deployment policy decisions; no new policy framework is introduced here. A body limit is checked after SDK buffering, not while streaming.
Timeouts can leave a write outcome uncertain, and the SDK itself may retry stale
sessions. Do not blindly retry writes after errors.

## Validation

```sh
cargo fmt --check
cargo test --locked
cargo test --locked --all-features
cargo clippy --locked --all-targets --all-features -- -D warnings
```

Rust 1.94.1 tested; declared minimum 1.94 (lower versions not claimed).
See [VALIDATION.md](VALIDATION.md) for results and NOT_RUN boundaries, and
[interop/README.md](interop/README.md) for the real loopback acceptance recipe.

## License and sources

Original code retains this private repository's [LICENSE](LICENSE); `publish=false`.
The SDK is **Open BSV License Version 5**, with historical MIT text, not simply MIT.
Its full notice is retained in [LICENSES/rs-sdk-LICENSE](LICENSES/rs-sdk-LICENSE).
No upstream implementation was vendored. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Rust server and restart acceptance

The real Rust release binary at `c43f8da0dd4c9b7082933cd0f7398bb95e092794`
passes the authenticated free-API lifecycle against persistent private SQLite,
including recovery of unacknowledged content after a graceful stop/start and
persistent deletion after acknowledgement and another stop/start.

An existing AuthFetch instance can produce a connection-send error on its first
read immediately after restart. An independent authenticated read first allowed
the old instance to succeed in the controlled comparison, so this is not evidence
of a deterministic session/protocol incompatibility. The SDK does not preserve
the underlying reqwest error chain in its public error; the precise socket cause
has not been established.

Use `client.reconnect()` explicitly to replace cached SDK authentication and HTTP
state **within the same Client**. It preserves wallet identity, origin, timeout and
response limit. It performs no network I/O and does not replay the failed request;
the next operation authenticates anew. An uncertain write must not be blindly
repeated. Real TS and Rust tests verify content/identity preservation after reset.
The optional AuthTransport also exposes the same `reconnect()` method directly.

```rust,ignore
// client is a mutable Client<AuthTransport>.
client.reconnect();
let page = client.list(&request).await?; // explicit next operation chosen by caller
```

See [restart acceptance](interop/RUST_SERVER.md) for the control and its limits.
Raw logs remain local, outside this source-only Git history.

Device `active` accepts official booleans and the observed SQL 0/1 representation
(strictly rejecting other integers). This does not claim a tested production MySQL
deployment. Standard errors use `description`; if a server instead emits a
`message` field without it, `Error::Http` still retains status and raw body, while
its typed `error` field is `None`. The client does not silently normalize that
nonstandard error envelope.

A response-authentication error can occur **after the server has committed a write**.
The real TS negative test verifies this by changing only a genuine response's
signature: the client rejects it, performs no send replay, and a separate
recipient read proves the message was stored. Treat the prior write outcome as
uncertain until reconciled; reconnect resets local SDK state, not remote effects.
See [exact route coverage and negative acceptance](interop/README.md).
