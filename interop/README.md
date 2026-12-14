# Reproduce the TypeScript interoperability acceptance

This is a test harness, not a deployable server. It imports the **unmodified real**
TypeScript BRC-103/104 middleware, SDK and MessageBox handlers from the fixed
upstream commit. It uses real ephemeral keys, a real SQLite database in memory,
and loopback only. No mock identity injection, production credentials, Firebase,
wallet payment service, Docker, or existing server checkout is used.

Create a fresh temporary directory containing this `interop/` directory, then:

```sh
# In the temporary copy of interop/
git clone --filter=blob:none https://github.com/bsv-blockchain/ts-stack.git ../ts-stack
git -C ../ts-stack checkout --detach 52d36a5ab1ae7cb9e3243ff4147558bcccde3c07
npm ci
python3 configure.py ../ts-stack
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=false LOG_LEVEL=error   ./node_modules/.bin/tsx --tsconfig tsconfig.local.json server.ts
# In this Rust client checkout, another terminal:
cargo test --locked --features experimental-auth --test live_ts -- --ignored --nocapture
```

The harness listens on `127.0.0.1:5002`; stop it with Ctrl-C. Use a clean temporary
working directory without an `.env` file. `package-lock.json` locks the test-only
Node dependencies; the TypeScript protocol implementation comes from Git, not npm.
Node 26.13.0 was used. Native better-sqlite3 installation may require a compiler.

The schema is minimal and constructed for these free-operation tests, not the
production MySQL migration deployment. The SQLite result adapter converts timestamp
columns to JS Date objects to match the MySQL driver expected by getPermission;
it does **not** normalize SQL boolean 0/1. Firebase remains disabled.
The harness directly registers real handlers after real authentication; production
payment middleware, websocket notifications, rate limiting and telemetry are not
part of this acceptance. No upstream server source is edited.

Covered: mutual auth, signed success and error responses, free send/list/ack,
stored-body envelope, duplicate-ID error, recipient isolation, unauthorized ack,
permissions set/get/list/quote and blocked sender, device registration/list/ownership
conflict. Tests generate fresh keys so repeated runs do not collide.

## Exact production-handler coverage

The current harness imports `postAuth` from the pinned production
`infra/message-box-server/src/routes/index.ts` and registers those handlers after
real `createAuthMiddleware`. It does not supply replacement business responses.
The earlier standalone authentication probe with a synthetic list response is not
counted as the lifecycle acceptance below.

| Client method / HTTP route | Actual pinned production source under `src/routes/` | Exercised behavior |
|---|---|---|
| send / POST `/sendMessage` | `sendMessage.ts` | stored content, sender, duplicate and blocked errors |
| list / POST `/listMessages` | `listMessages.ts` | recipient isolation, envelope, deletion, malformed pagination |
| acknowledge / POST `/acknowledgeMessage` | `acknowledgeMessage.ts` | owner deletion, foreign identity rejection |
| register_device / POST `/registerDevice` | `registerDevice.ts` | registration and cross-identity token conflict |
| devices / GET `/devices` | `listDevices.ts` | owner isolation and SQL 0/1 decoding |
| set_permission / POST `/permissions/set` | `permissions/setPermission.ts` | box default and sender-specific block |
| permission / GET `/permissions/get` | `permissions/getPermission.ts` | stored default fee |
| permissions / GET `/permissions/list` | `permissions/listPermissions.ts` | owned records/count |
| quote / GET `/permissions/quote` | `permissions/getQuote.ts` | free single-recipient quote |

This covers the client's implemented methods, not every branch of each handler.
Production app assembly, payment middleware, MySQL deployment and non-client routes
are not tested by this slice. Official `active` is boolean; the observed SQL 0/1
handling and nonstandard `message` versus `description` envelope handling are
separate documented boundaries, not a generalized server-normalization layer.

## Negative response-authentication acceptance

With the real harness running on port 5002, in a second terminal in the same
isolated temporary interop copy:

```sh
./node_modules/.bin/tsx response_fault_proxy.ts
# In the client checkout:
cargo test --locked --features experimental-auth --test live_ts_response_auth -- --ignored --nocapture
```

The test-only proxy listens on loopback port 5003 and forwards requests to the
real port-5002 server unchanged. After an actual successful `/sendMessage` response,
it flips one bit in the last signature byte, preserving the response body/status
and DER framing. It does not forge a business result or create an identity.
`/_test/counts` is only this proxy's test control endpoint, not a MessageBox route.

The test asserts an immediate SDK authentication/signature error rather than a
typed success or timeout; verifies exactly one forwarded send and one injection;
then uses a direct authenticated recipient client to verify the exact stored ID,
sender and body. Finally it acknowledges and checks deletion through real routes.
This demonstrates that an invalid response proof is rejected even when the server
has already committed the write. It does not establish expected-server identity
pinning or every signature-error case. Stop both temporary processes afterward.
Raw logs remain local and are not tracked.

## Offline single-recipient payment

The authority is [TS Server 1.1.63 and Client 2.8.0](https://github.com/bsv-blockchain/ts-stack/tree/0eb7779e792bfe724a8ec5c7076c59704eccc414).
This fixture covers a zero operator fee and a 19-sat recipient fee. The
normal TS client and the production post-auth handlers run in process. The
driver injects the test identities, uses public fixture scalars and a fabricated
previous output, and calls no external service. Wallet acceptance is synthetic.
The shared receiver flow checks the original recipient output, acknowledges
the message, and verifies replay refusal after acknowledgement.

In a clean client checkout, set `ts` to an independent checkout at the pinned
TS commit. Set `fixture` and `capture` to new absolute file paths for the TS
and Rust requests. Prepare the locked test dependencies and configuration.

```sh
(cd interop && npm ci --ignore-scripts)
python3 interop/configure.py "$ts" recipient-only-v1
```

From the client repository root, capture the TS case, exercise the Rust client
against the captured responses, and give the Rust request to the TS handlers.

```sh
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=false MESSAGEBOX_RECIPIENT_ONLY_OUTPUT="$fixture" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/recipient_only_driver.ts
MESSAGEBOX_RECIPIENT_ONLY_FIXTURE="$fixture" MESSAGEBOX_RECIPIENT_ONLY_OUTPUT="$capture" cargo test --locked --offline --test recipient_only recipient_only_matches_pinned_ts -- --ignored --exact
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=false MESSAGEBOX_RECIPIENT_ONLY_INPUT="$capture" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/recipient_only_driver.ts
```

The Rust server's companion test consumes the versioned TS case. The two Rust
implementations have no dependency on each other.

## Offline recipient-fee batch

At [TS 0eb7779e](https://github.com/bsv-blockchain/ts-stack/tree/0eb7779e792bfe724a8ec5c7076c59704eccc414/packages/messaging/message-box-client),
two recipients quoted 19 and 23 sats with zero operator fee. The normal TS
batch method emitted outputs 0 and 1. It used an explicit shared body option
for the public dummy ciphertext. The Rust prepare/bind/send path accepts
caller-prepared ciphertext and enforces the 42-sat total cap. It changes no
default for encryption or for single sends. The client reports success only
after every submitted recipient and message ID appears in the response.

Use the same public pin and setup described for the offline single-recipient
comparison. Run the following from the client checkout with `fixture` and
`capture` set to new absolute paths.

```sh
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=false MESSAGEBOX_PAID_BATCH_OUTPUT="$fixture" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/recipient_batch_driver.ts
MESSAGEBOX_PAID_BATCH_FIXTURE="$fixture" MESSAGEBOX_PAID_BATCH_OUTPUT="$capture" cargo test --locked --offline --test recipient_batch recipient_batch_matches_pinned_ts -- --ignored --exact
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=false MESSAGEBOX_PAID_BATCH_INPUT="$capture" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/recipient_batch_driver.ts
```

The companion Rust server test consumes the checked-in TS fixture and can
also use the generated Rust capture. Each client wire is exercised against
both post-auth route handlers. Both receivers see only their own payment.
The comparison uses unsigned BEEF, synthetic wallet verdicts and no listener.
Mixed or blocked batch planning, an aggregate operator output and BRC-105
are separate follow-ups.

## Legacy operator-fee batch

The same harness covers the two positive operator cases behind the
`MESSAGEBOX_OPERATOR_FEE_CASE` selector (`combined` and `operator-only`).
Each tests one blocked quote row and two submitted rows. At 37 sats per
selected delivery the transaction has one 74-sat operator output at index 0.
The combined case adds recipient outputs of 19 and 23 sats at indexes 1 and 2.

`prepare_legacy_batch` keeps the caller's explicit origin and checks the
authenticated quote identity, fee cap and recipient scope. Check the reported
operator identity against the application's trust policy and use the same
sender identity for wallet key derivation and authentication. The caller owns
wallet approval and supplies BEEF. `send_legacy_batch` binds successful and
partial responses to their reported recipient/ID pairs. Transport failures
use the crate's typed error. `send_recipient_batch` keeps the existing strict
all-results contract.

Run from the client checkout with `case_name` set to either selector, and
`fixture` and `capture` set to new paths.

```sh
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=false MESSAGEBOX_OPERATOR_FEE_CASE="$case_name" MESSAGEBOX_PAID_BATCH_OUTPUT="$fixture" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/recipient_batch_driver.ts
MESSAGEBOX_PAID_BATCH_FIXTURE="$fixture" MESSAGEBOX_PAID_BATCH_OUTPUT="$capture" cargo test --locked --offline --test recipient_batch legacy_batch_matches_pinned_ts -- --ignored --exact
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=false MESSAGEBOX_OPERATOR_FEE_CASE="$case_name" MESSAGEBOX_PAID_BATCH_INPUT="$capture" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/recipient_batch_driver.ts
```

Set `MESSAGEBOX_LEGACY_RECOVERY=1` with the generated Rust input to additionally
inject one replay-write failure into the pinned TS route. The exact retry
must reuse the wallet acceptance, with no partial delivery after the failure.
The fixtures use synthetic identity, balance, BEEF and wallet results.

## Legacy operator-fee single send

`prepare_legacy_single_payment` takes one `SendRequest` and reads the single
quote. It binds the configured origin, authenticated signer and fee cap
before deriving the output plan. The caller checks the reported signer
against its trust policy, supplies the Atomic BEEF and retains the bound
request for an exact retry with `send_legacy_single_payment`.

Run from the client checkout with the same pinned setup, and use
`case_name=operator-only` or `case_name=combined`.

```sh
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=false MESSAGEBOX_SINGLE_CASE="$case_name" MESSAGEBOX_PAID_SINGLE_OUTPUT="$fixture" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/operator_single_driver.ts
MESSAGEBOX_PAID_SINGLE_FIXTURE="$fixture" MESSAGEBOX_PAID_SINGLE_OUTPUT="$capture" cargo test --locked --offline --test legacy_single legacy_single_matches_pinned_ts -- --ignored --exact
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=false MESSAGEBOX_SINGLE_CASE="$case_name" MESSAGEBOX_SINGLE_RECOVERY=1 MESSAGEBOX_PAID_SINGLE_INPUT="$capture" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/operator_single_driver.ts
```

The companion Rust server test accepts both source client requests. The
`split` driver mode sends a raw TS handler case tagged for two recipient
outputs and exercises Rust's list/accept/ack path using the resulting fixture.
The canonical client plan emits one output per payee. These checks use
unsigned BEEF, fabricated funds and synthetic acceptance in the post-auth
handlers.

## BRC-105 header-mode request

At the same pin, the actual TS SDK `AuthFetch` and the priced TS `/listMessages`
route exchange a `402` challenge and a 55-sat receipt in-process. A fixture
wallet checks the `noSend` preparation and returns a synthetic submission
result. The Rust `RequestPaymentPlan` checks the expected authenticated
operator and cap, derives the one payee output and binds wallet-provided BEEF
to the original request. An embedding transport must supply authenticated
response metadata and retry the identical bound request/header.

Run from the client checkout after the pinned setup. Use new absolute
paths for the captures. In the following command `ts_fixture` can point to
the versioned server fixture or a fresh TS capture.

```sh
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=true MESSAGEBOX_BRC105_TS_OUTPUT="$ts_fixture" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/brc105_header_driver.ts
MESSAGEBOX_BRC105_CHALLENGE="$ts_fixture" MESSAGEBOX_BRC105_RUST_PAYMENT="$rust_wire" cargo test --locked --offline --test brc105_header -- --ignored
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=true MESSAGEBOX_BRC105_RUST_CHALLENGE="$rust_challenge" MESSAGEBOX_BRC105_RUST_PAYMENT="$rust_wire" MESSAGEBOX_BRC105_TS_RECEIPT="$ts_receipt" MESSAGEBOX_BRC105_TS_OUTPUT="$ts_wire_for_rust" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/brc105_header_driver.ts
MESSAGEBOX_BRC105_CHALLENGE="$ts_fixture" MESSAGEBOX_BRC105_RECEIPT="$ts_receipt" cargo test --locked --offline --test brc105_header -- --ignored
```

Create `rust_challenge` with the Rust server test before the reverse driver run.
Run the same client test against that challenge to make `rust_wire_for_rust`.

```sh
MESSAGEBOX_BRC105_RUST_CHALLENGE="$rust_challenge" cargo test --locked --offline --test brc105_header
MESSAGEBOX_BRC105_TS_RUST_CHALLENGE="$ts_wire_for_rust" MESSAGEBOX_BRC105_RUST_PAYMENT="$rust_wire_for_rust" MESSAGEBOX_BRC105_RUST_RECEIPT="$rust_receipt" cargo test --locked --offline --test brc105_header
```

These fixtures exercise the post-auth header seam and list handler. Mounted
authentication, multipart, and a funded wallet lifecycle require separate
acceptance.

### Authenticated loopback and mixed fees

The loopback uses existing BRC-103/104 SDK authentication and public
fixture identities. It drives TS to the Rust HTTP adapter with header
and explicitly opted-in multipart requests. The pinned TS MessageBox
mount uses header mode. The TS server fixture runs its ordinary header
middleware and routes, then gives the authenticated `402` to the Rust
test. The Rust sender verifies the paid response and exact-replay `409`
with each transport. For multipart, the fixture calls the existing Rust SDK
Peer and HTTP transport with the exact BRC-104 frame. The high-level SDK
AuthFetch strips the boundary from Content-Type, so the application cannot
use that method for multipart. `BoundRequestPayment::multipart` produces
the body and full Content-Type to sign and send together. Keep the same
encoded body and boundary for an exact retry.

When the application has explicitly selected BRC-105 request pricing,
`RecipientPaymentPlan::for_request_pricing` produces just the recipient's
body output. The raw quote on this route still reports the stored legacy
operator fee. The fixture checks the 7/19-sat raw quote, a separate 55-sat
request receipt, the original BEEF and single 19-sat recipient remittance,
and acknowledgement after synthetic acceptance.

Build the server example `http_auth_fixture` and this Rust test binary,
then set `server_fixture` and `rust_test` to their absolute paths. Use the
same pinned TS setup described above.

```sh
cargo test --locked --offline --features experimental-auth --test brc105_authenticated --no-run
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=true MESSAGE_BOX_ROUTE_PRICES_JSON='{"/sendMessage":55}' MESSAGEBOX_BRC105_HTTP_FIXTURE="$server_fixture" MESSAGEBOX_BRC105_RUST_CLIENT="$rust_test" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/brc105_loopback.ts
```

The test listeners bind exclusively to 127.0.0.1. Wallet preparation,
submission and acceptance use fabricated transactions and synthetic
results.

### Automatic payment from the typed Client

`PaidAuthFetch` is the explicit request-payment transport under
`experimental-auth`. The application supplies the expected origin and
authenticated server key and a BRC-100 wallet. Without a grant, the
transport returns the authenticated `402` without invoking a spending
operation. To authorize a single 55-sat poll:

```rust,ignore
let grant = RequestChargeAuthorization::new(
    "POST", "/listMessages", 55, PaymentTransport::Automatic,
)?;
let auth = PaidAuthFetch::new(origin, server_identity, wallet)?.authorize_once(grant)?;
let client = Client::new(origin, auth)?;
let page = client.list(&request).await?;
let receipt = client.request_payment_receipt()?;
```

The transport uses the SDK Peer for authentication, preserves the full
multipart Content-Type and keeps each exchange on the configured origin.
After validating the signed challenge and cap, it asks the wallet to
prepare the output with `noSend`, verifies the BEEF, then requests
`sendWith` for that transaction. It reuses the saved HTTP payment and
verifies the signed paid amount. If the outcome is uncertain, the grant
stays consumed and the error carries the transaction ID. After confirmed
wallet submission, `repeat_submitted_request` sends the saved evidence
and body without another spending operation.

Build the test below and set `paid_test` to the reported test binary path.
Use the same pinned TS setup and `server_fixture` as above.

```sh
cargo test --locked --offline --features experimental-auth --test brc105_paid_client --no-run
ENABLE_FIREBASE=false MESSAGE_BOX_MONETIZATION_ENABLED=true MESSAGE_BOX_ROUTE_PRICES_JSON='{"/sendMessage":55}' MESSAGEBOX_BRC105_HTTP_FIXTURE="$server_fixture" MESSAGEBOX_BRC105_PAID_CLIENT="$paid_test" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/brc105_loopback.ts
```

Before spending, a priced send rejects a body that still carries a legacy
operator remittance. A recipient-only body payment remains eligible.

This runs ordinary Client list and mixed-fee send against the pinned TS
and Rust loopback adapters with public test identities. It covers no
grant, an insufficient cap, a single synthetic payment, signed receipts
and exact replay. The pinned app uses mutual authentication without an
application certificate request. Explicit certificate disclosure remains unsupported.

The paid request defaults to three attempts. Use `with_payment_attempts(1)`
on the grant to disable automatic repeats, or select two or three attempts.
Only an identical signed challenge or an exchange timeout permits a repeat.
A changed price, prefix, version or transport requires reconciliation.
The TS fixture repeats the signed challenge twice before normal admission,
then checks a separate changed-price refusal. It also injects the optional
signed `x-bsv-payment-known-txids` hint. The wallet receives up to 256
unique lower-case IDs in order. Stock MessageBox does not send this hint.

On a host configured for raw capture, opt into `PaidAuthFetch::with_form_list()`
for URL-encoded list fields. Numeric pagination requires JSON. The harness
checks this form profile in both directions over multipart, including the
signed 55-sat receipt and 409 replay. Mixed sends retain JSON and a separate
19-sat recipient payment. Generic binary and text payloads, explicit
certificate exchange and funded settlement are untested.

### Timeout after payment admission

Rebuild the companion server fixture and the paid client test above.
Prefix the same loopback command with `MESSAGEBOX_LOST_RECEIPT=1` to
select only the two lost-receipt checks. Allow at least 40 seconds.
Both exercise header payment on POST /listMessages. The TS host withholds
a completed 200 carrying a signed 55-sat receipt until Rust times out.
The Rust host delays the equivalent response past the TS AuthFetch deadline.
Each sender submits once and repeats identical payment evidence. TS AuthFetch
returns 409 with no receipt. Rust reports `RequestPaymentOutcomeUnknown`
with the original transaction ID and no receipt. Reconcile that ID before
considering any separate authorization. No payment-status endpoint is assumed.

The [pinned typed client](https://github.com/bsv-blockchain/ts-stack/blob/0eb7779e792bfe724a8ec5c7076c59704eccc414/packages/messaging/message-box-client/src/MessageBoxClient.ts#L1105)
constructs AuthFetch without a certificate request. Its POST methods use JSON,
even when the message contains encrypted data. Explicit certificate exchanges
and general-purpose raw bodies belong to the lower SDK and middleware.
The Rust adapter does not grant certificate disclosure.

### Request pricing and restart evidence

The pinned [route registry](https://github.com/bsv-blockchain/ts-stack/blob/0eb7779e792bfe724a8ec5c7076c59704eccc414/infra/message-box-server/src/routes/index.ts)
places health endpoints before the payment mount. The [price function](https://github.com/bsv-blockchain/ts-stack/blob/0eb7779e792bfe724a8ec5c7076c59704eccc414/infra/message-box-server/src/config/pricing.ts#L74)
returns zero on all nine authenticated routes by default. With only
`MESSAGE_BOX_MONETIZATION_ENABLED=true`, each route charges without an override.
The earlier 55-sat mixed send used an explicit override. Body fees remain separate.

| HTTP or ledger case | Evidence at 0eb7779e |
| --- | --- |
| GET /health, /healthz, /ready | Outside payment middleware by registration |
| POST /sendMessage | Both directions, 61 sat for one recipient and one byte, including 1 sat storage |
| POST /listMessages | Both directions, 55 sat for limit 1 |
| POST /acknowledgeMessage, /registerDevice, /permissions/set | Both directions, 50 sat each |
| GET /devices, /permissions/get, /permissions/list, /permissions/quote | Both directions, 50 sat each. The quote separately reports 19 sat recipient fee |
| Rust restart | Same SQLite file, fresh authenticated session, original acknowledgement payment rejected with 409 |
| Body payment intent store | Reopen preserves prepared, wallet accepted and completed. A new attempt cannot take over an unresolved intent |
| BRC-105 settlement | Open. A replay claim cannot reconstruct a lost receipt or resolve a wallet effect before the claim. Client submission state is in memory |

Both directions use synthetic wallets, the pinned TS AuthFetch against Rust
and the typed Rust Client against TS middleware and route handlers. Each
direction checked nine signed receipts and nine submissions. The TS fixture
uses in-memory SQLite. Only the Rust process was restarted. No funded wallet,
chain, Testnet or production deployment was exercised.

Rebuild both fixtures as above. Run this mode without pricing variables
so the harness can check the disabled baseline before enabling pricing.

```sh
env -i PATH="$PATH" ENABLE_FIREBASE=false MESSAGEBOX_ALL_ROUTES=1 MESSAGEBOX_BRC105_HTTP_FIXTURE="$server_fixture" MESSAGEBOX_BRC105_PAID_CLIENT="$paid_test" interop/node_modules/.bin/tsx --tsconfig interop/tsconfig.local.json interop/brc105_loopback.ts
```
