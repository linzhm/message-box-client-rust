# Read-only MessageBox discovery

Refs #1. Source is bsv-blockchain/ts-stack at
`0eb7779e792bfe724a8ec5c7076c59704eccc414`, under
`packages/messaging/message-box-client/src/MessageBoxClient.ts`.

| Entry | TypeScript | Rust with host-discovery |
| --- | --- | --- |
| queryAdvertisements (1725) | ls_messagebox by identity, optionally filtered by host. Defaults to own identity. | Client::query_advertisements takes a canonical recipient key and an SDK LookupResolver. Box name is local context. Explicit identity only, no host filter. |
| resolveHostForRecipient (1707) | First valid host or configured fallback | Candidates only. Empty and transport failure are distinct. No automatic routing. |
| Single send, permissions, quote (2368, 3760, 3826) | Explicit override wins, otherwise resolve recipient | Caller-selected origin stays fixed. |
| Batch send and quote (2704, 3920) | First allowed recipient for send, per-recipient host grouping for quote | No batch routing here. |
| List and acknowledge (3191, 3616) | Explicit host alone, otherwise deduplicate configured host and own advertisements | No multi-host dispatch here. |
| Realtime and publication | Realtime uses configured or explicit host. Anointing publishes via tm_messagebox. | No socket or publication changes. |

The Rust verifier reads a BEEF output, checks canonical PushDrop fields and
verifies identity bytes concatenated with the original host bytes using
the SDK anyone wallet, protocol level 1, messagebox advertisement, key ID 1.
An accepted signature alone cannot establish freshness, unspent status,
or server authentication. Only supply a resolver whose network policy you
control. The SDK performs network requests when configured with remote hosts.

## Local replay

Use a disposable checkout of the pinned TS tree as TS_ROOT. The configuration
links its node_modules to the isolated fixture dependencies. With cached packages run

```sh
npm ci --prefix interop/discovery --offline --ignore-scripts --no-audit --no-fund
python3 interop/configure.py "$TS_ROOT" discovery
interop/discovery/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/host_discovery_driver.ts
NO_PROXY='*' cargo test --locked --offline --features host-discovery --test host_discovery
cargo test --locked --offline --features host-discovery --lib host_discovery::
```

The TS driver reconstructs the fixture and checks rejection plus configured
fallback. Rust uses the same bytes through a local SDK service override with
empty trackers, then checks the quote URL with an in-memory transport.
The DER placeholder is deliberately unverified. Positive signature acceptance
and live Overlay discovery remain unverified.
