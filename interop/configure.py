"""Configure only an isolated upstream checkout; never use a working server repo."""
import json, subprocess, sys
from pathlib import Path
root = Path(sys.argv[1]).resolve()
expected = "52d36a5ab1ae7cb9e3243ff4147558bcccde3c07"
if sys.argv[2:] == ["discovery"]:
    expected = "0eb7779e792bfe724a8ec5c7076c59704eccc414"
assert subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip() == expected
here = Path(__file__).resolve().parent
paths = {
 "@bsv/sdk": ["packages/sdk/mod.ts"],
 "@bsv/sdk/primitives": ["packages/sdk/src/primitives/index.ts"],
 "@bsv/sdk/*": ["packages/sdk/src/*"],
 "@bsv/auth-express-middleware": ["packages/middleware/auth-express-middleware/mod.ts"],
 "@reference/auth": ["packages/middleware/auth-express-middleware/mod.ts"],
 "@reference/runtime": ["infra/message-box-server/src/runtimeDeps.ts"],
 "@reference/routes": ["infra/message-box-server/src/routes/index.ts"],
}
if sys.argv[2:] == ["discovery"]:
    paths.update({
        "@reference/messagebox-client": ["packages/messaging/message-box-client/src/MessageBoxClient.ts"],
        "@reference/host": ["packages/messaging/message-box-client/src/host.ts"],
        "@bsv/authsocket-client": ["packages/messaging/authsocket-client/mod.ts"],
    })
    for module in ("overlay-tools", "script/templates", "transaction", "wallet"):
        paths["@bsv/sdk/" + module] = ["packages/sdk/src/" + module + "/index.ts"]
(here / "tsconfig.local.json").write_text(json.dumps({"compilerOptions":{"baseUrl":str(root),"paths":paths}}, indent=2))
if sys.argv[2:] == ["discovery"]:
    link_target = here / "discovery" / "node_modules"
else:
    link_target = here / "node_modules"
link = root / "node_modules"
if not link.exists() and not link.is_symlink(): link.symlink_to(link_target, target_is_directory=True)
else: assert link.resolve() == link_target.resolve(), "Use a fresh isolated checkout; will not replace existing dependencies"
