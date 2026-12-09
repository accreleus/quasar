#!/usr/bin/env bash
# Contract test for the Photon /play browser bundle pin (#1780).
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fail() { echo "photon-play-bundle test: $*" >&2; exit 1; }

python3 - "$repo" <<'PY'
import json
import re
import sys
from pathlib import Path

root = Path(sys.argv[1])
prod = (root / "deploy/Dockerfile.control.prod").read_text()
dev = (root / "deploy/Dockerfile.control").read_text()
pin_env = (root / "deploy/photon-play.env").read_text()
contract = json.loads((root / "deploy/image-contract.json").read_text())

for key in ("PHOTON_PLAY_REQUIRED", "PHOTON_PLAY_URL", "PHOTON_PLAY_SHA256"):
    assert re.search(rf"(?m)^{key}=", pin_env), f"deploy/photon-play.env missing {key}="
    assert re.search(rf"(?m)^\s*ARG\s+{key}=", prod), f"Dockerfile.control.prod missing global ARG {key}="
    assert not re.search(rf"(?m)^\s*ARG\s+{key}\b", dev), f"Dockerfile.control (dev) must keep /play optional (unexpected ARG {key})"

assert "COPY deploy/photon-play.env /tmp/photon-play.env" in prod, "Dockerfile.control.prod must read checked-in deploy/photon-play.env"
assert "sha256sum -c -" in prod, "Dockerfile.control.prod must verify PHOTON_PLAY_SHA256 via sha256sum -c -"
assert "play.html|play|play/|play/*" in prod, "Dockerfile.control.prod must restrict unpack to play.html and play/*"
assert 'org.quasar.pins.photon-play="${PHOTON_PLAY_SHA256:-pending}"' in prod, "Dockerfile.control.prod missing org.quasar.pins.photon-play label"
assert "COPY --from=photon-play /play-bundle/ /app/web/" in prod, "Dockerfile.control.prod must copy /play-bundle/ into /app/web/"

ctrl = contract["roles"]["control"]
req_paths = set(ctrl["paths"]["required"])
assert "/etc/quasar/photon-play.sha256" in req_paths, "image-contract.json control.paths.required missing /etc/quasar/photon-play.sha256"
assert "org.quasar.pins.photon-play" in set(ctrl["labels"]["required"]), "image-contract.json control.labels.required missing org.quasar.pins.photon-play"
cmds = ctrl.get("commands", {}).get("must_succeed", {})
assert any("/etc/quasar/photon-play.sha256" in k and "/app/web/play.html" in k and "/app/web/play/assets" in k for k in cmds), (
    "image-contract.json control.commands.must_succeed must verify /app/web/play.html and /app/web/play/assets"
)
PY

# build-images.sh must read deploy/photon-play.env by default and forward overrides
# to control ONLY, never runtime/recovery.
hex="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
url="https://example.invalid/play-web-test.tgz"
out="$(bash "$repo/deploy/build-images.sh" runtime control --dry-run \
  --photon-play-url "$url" --photon-play-sha256 "$hex" 2>&1)"

ctrl_line="$(printf '%s\n' "$out" | grep 'Dockerfile.control.prod' || true)"
rt_line="$(printf '%s\n' "$out" | grep 'Dockerfile.vulkan' || true)"
[ -n "$ctrl_line" ] || fail "missing control dry-run command"
[ -n "$rt_line" ] || fail "missing runtime dry-run command"
printf '%s' "$ctrl_line" | grep -qF "PHOTON_PLAY_URL=$url" || fail "control build missing PHOTON_PLAY_URL"
printf '%s' "$ctrl_line" | grep -qF "PHOTON_PLAY_SHA256=$hex" || fail "control build missing PHOTON_PLAY_SHA256"
if printf '%s' "$rt_line" | grep -q "PHOTON_PLAY_"; then
  fail "runtime build must not receive PHOTON_PLAY_* args"
fi

echo "PASS photon-play-bundle: Dockerfile, pin file, contract, and build-images wiring"
