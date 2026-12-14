"""Point tsx at local public dependencies and a clean ts-stack checkout."""
import json
from pathlib import Path
import subprocess
import sys

root = Path(sys.argv[1]).resolve()
here = Path(__file__).resolve().parent
modules = Path(sys.argv[2]).resolve()
assert subprocess.check_output(["git","rev-parse","HEAD"],cwd=root,text=True).strip() == "0eb7779e792bfe724a8ec5c7076c59704eccc414"
paths = {
    "@bsv/sdk": ["packages/sdk/mod.ts"],
    "@bsv/sdk/*": ["packages/sdk/src/*"],
    "@bsv/payment-express-middleware": ["packages/middleware/payment-express-middleware/mod.ts"],
    "@bsv/authsocket": ["packages/messaging/authsocket/mod.ts"],
    "@reference/compose": ["infra/message-box-server/src/compose.ts"],
}
for name, version in [("socket.io","4.8.3"), ("express-rate-limit","8.7.0")]:
    directory = modules / name
    assert json.loads((directory/"package.json").read_text())["version"] == version
    paths[name] = [str(directory)]
(here / "tsconfig.local.json").write_text(json.dumps({"compilerOptions":{"baseUrl":str(root),"paths":paths}},indent=2))
