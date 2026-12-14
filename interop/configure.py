"""Configure only an isolated upstream checkout; never use a working server repo."""
import json, subprocess, sys
from pathlib import Path
root = Path(sys.argv[1]).resolve()
pins = {
    "free": "52d36a5ab1ae7cb9e3243ff4147558bcccde3c07",
    "recipient-only-v1": "0eb7779e792bfe724a8ec5c7076c59704eccc414",
}
expected = pins[sys.argv[2] if len(sys.argv) > 2 else "free"]
assert subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip() == expected
here = Path(__file__).resolve().parent
paths = {
 "@bsv/sdk": ["packages/sdk/mod.ts"],
 "@bsv/sdk/primitives": ["packages/sdk/src/primitives/index.ts"],
 "@bsv/sdk/overlay-tools": ["packages/sdk/src/overlay-tools/index.ts"],
 "@bsv/sdk/script/templates": ["packages/sdk/src/script/templates/index.ts"],
 "@bsv/sdk/transaction": ["packages/sdk/src/transaction/index.ts"],
 "@bsv/sdk/wallet": ["packages/sdk/src/wallet/index.ts"],
 "@bsv/sdk/*": ["packages/sdk/src/*"],
 "@bsv/auth-express-middleware": ["packages/middleware/auth-express-middleware/mod.ts"],
 "@reference/auth": ["packages/middleware/auth-express-middleware/mod.ts"],
 "@bsv/authsocket-client": ["packages/messaging/authsocket-client/mod.ts"],
 "@reference/messagebox-client": ["packages/messaging/message-box-client/src/MessageBoxClient.ts"],
 "@reference/payment-intents": ["infra/message-box-server/src/migrations/2026-09-21-001-message-payment-intents.ts"],
 "@reference/payment-replay": ["infra/message-box-server/src/security/KnexPaymentReplayStore.ts"],
 "@reference/runtime": ["infra/message-box-server/src/runtimeDeps.ts"],
 "@reference/payment": ["packages/middleware/payment-express-middleware/src/index.ts"],
 "@reference/pricing": ["infra/message-box-server/src/config/pricing.ts"],
 "@reference/routes": ["infra/message-box-server/src/routes/index.ts"],
}
(here / "tsconfig.local.json").write_text(json.dumps({"compilerOptions":{"baseUrl":str(root),"paths":paths}}, indent=2))
link = root / "node_modules"
if not link.exists() and not link.is_symlink(): link.symlink_to(here / "node_modules", target_is_directory=True)
else: assert link.resolve() == (here / "node_modules").resolve(), "Use a fresh isolated checkout; will not replace existing dependencies"
