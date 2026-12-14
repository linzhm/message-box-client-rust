# Native encrypted live rooms

Enable `experimental-live` to use `message_box_client::live::LiveRoom`.
The default HTTP API is unchanged. This first profile accepts only a numeric
loopback address and a pinned server key. It supports a fixed set of 1–128 free rooms per handle. It implements
the default Socket.IO namespace and the official `authMessage` event.
SDK Peer negotiates and verifies BRC-103. WalletInterface handles encryption
and decryption using the MessageBox protocol and key ID 1.

```rust,ignore
let mut room = LiveRoom::join_many(
    addr, server_key, &["inbox", "updates"],
    LiveTransport::TlsUpgrade { root_der }, wallet,
).await?;
assert_eq!(room.next_event().await?, LiveEvent::Joined);
room.send_to("updates", recipient, "example-1", "hello").await?;
let incoming = room.next_event().await?;
```

Use LiveRoom::join for the original direct single-room API. With join_many,
send selects the first room and send_to specifies the box. Incoming messages
include message_box. Joined is emitted after every requested join succeeds.
Direct skips polling. PollingUpgrade and TlsUpgrade open the default namespace
over polling and require an Engine.IO probe and upgrade before BRC-103.
TlsUpgrade verifies the IP and the caller-supplied DER trust root on both
HTTPS and WSS. There is no cleartext retry or system trust change.

Each new authenticated connection must receive both authenticationSuccess
and joinedRoom before producing Joined. The listener remains on the same
handle through up to three connection attempts after a drop. A send requires
a successful acknowledgement for the same recipient room and message ID.
A lost acknowledgement leaves the result uncertain. The client never replays
an interrupted write or falls back to HTTP. Use authenticated HTTP list for
gap recovery. Only encrypted UTF-8 messages are supported. The preview caps
outgoing plaintext at 64 KiB, incoming frames at 1 MiB and the event queue at
32. Queue overflow or an unreadable delivery closes the listener.

## Evidence at 0eb7779e

| Path | Verified on loopback with TS 0eb7779e |
| --- | --- |
| Native Rust clients → TS server | Direct WebSocket, HTTP polling → WebSocket, HTTPS polling → WSS. Eight encrypted deliveries per mode. TS independently decrypted all 24 stored rows |
| TS clients → Rust runtime | Direct WebSocket and HTTPS polling → WSS via a local TLS front end. Eight encrypted deliveries per mode. The Rust listener itself serves cleartext loopback |
| Room restoration | Two rooms share each connection. B reconnects once and restores both subscriptions. Both directions deliver in each room before and after the drop |
| Upgrade evidence | Each upgraded run observes three distinct Engine.IO session IDs shared between polling and WebSocket, for A, B and the replacement connection |
| Missed messages | The [TS client](https://github.com/bsv-blockchain/ts-stack/blob/0eb7779e792bfe724a8ec5c7076c59704eccc414/packages/messaging/message-box-client/src/MessageBoxClient.ts#L1193) requires explicit list polling. [Reauthentication](https://github.com/bsv-blockchain/ts-stack/blob/0eb7779e792bfe724a8ec5c7076c59704eccc414/packages/messaging/message-box-client/src/MessageBoxClient.ts#L1504) restores requested rooms. No automatic catch-up is assumed or added |

See [Server #6](https://github.com/linzhm/message-box-server-rust/pull/6) for the reverse direction.

The harness mounts the [upstream socket handlers](https://github.com/bsv-blockchain/ts-stack/blob/0eb7779e792bfe724a8ec5c7076c59704eccc414/infra/message-box-server/src/compose.ts#L294)
with in-memory SQLite and public test keys. Long idle heartbeat, dynamic join/leave, polling-only fallback and multi-host operation remain unverified.
This profile does not send payments or implement gap recovery.

## Offline reproduction

Use OpenSSL with req -addext support for a one-day disposable loopback certificate.
Use a dedicated ts-stack checkout at `0eb7779e792bfe724a8ec5c7076c59704eccc414`
with the existing interop dependencies visible to both the checkout and
`interop/`. Set `TS_ROOT` to that checkout. Set `SOCKET_MODULES` to a local
node_modules directory with socket.io 4.8.3 and express-rate-limit 8.7.0.
The configuration script only writes the ignored interop TS path map.
Run from the Rust client root. The test binary path is printed by Cargo.

```sh
python3 interop/configure_live.py "$TS_ROOT" "$SOCKET_MODULES"
cargo test --offline --locked --features experimental-live --test live_room --no-run
# Set LIVE_TEST to the executable path reported above.
env -i PATH="$PATH" ENABLE_FIREBASE=false LIVE_TEST="$LIVE_TEST" \
  interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/live_room.ts
```

Expect PASS for direct, upgrade and tls. Each check requires eight stored
ciphertexts, both original listeners and one transport reconnect.
