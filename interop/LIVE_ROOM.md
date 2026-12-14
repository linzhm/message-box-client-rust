# Native encrypted live rooms

Enable `experimental-live` to use `message_box_client::live::LiveRoom`.
The default HTTP API is unchanged. This first profile accepts only a numeric
loopback address and a pinned server key. It covers free delivery in one
room per handle with direct Engine.IO 4 WebSocket transport. It implements
the default Socket.IO namespace and the official `authMessage` event.
SDK Peer negotiates and verifies BRC-103. WalletInterface handles encryption
and decryption using the MessageBox protocol and key ID 1.

```rust,ignore
let mut room = LiveRoom::join(addr, server_key, "inbox", wallet).await?;
assert_eq!(room.next_event().await?, LiveEvent::Joined);
room.send(recipient, "example-1", "hello").await?;
let incoming = room.next_event().await?;
```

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

| Path | Acceptance |
| --- | --- |
| Two native Rust clients → pinned TS application | Both subscribe, send in both directions and verify sender, ID and decrypted body |
| Second transport closed by the TS harness | A third TCP connection replaces the second. The original receiver observes Joined and both directions deliver again |
| TS storage | Four unique IDs with encrypted bodies and no payment. The TS SDK independently decrypts each row with the expected recipient key |
| Two TS clients → Rust runtime | Separately tested in [Server #6](https://github.com/linzhm/message-box-server-rust/pull/6) |

The harness mounts the [upstream socket handlers](https://github.com/bsv-blockchain/ts-stack/blob/0eb7779e792bfe724a8ec5c7076c59704eccc414/infra/message-box-server/src/compose.ts#L294)
with in-memory SQLite and public test keys. Long idle heartbeat, polling
upgrade, TLS, multi-room and multi-host operation are unverified.
This profile does not send payments or implement gap recovery.

## Offline reproduction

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

Expect the Rust test to pass and the TS storage check to print
`PASS four stored ciphertexts, two Rust listeners, one transport reconnect`.
