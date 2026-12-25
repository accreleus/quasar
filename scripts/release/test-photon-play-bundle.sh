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

pins = {}
for line in pin_env.splitlines():
    s = line.strip()
    if not s or s.startswith("#"):
        continue
    k, v = s.split("=", 1)
    pins[k] = v

assert pins.get("PHOTON_PLAY_REQUIRED") == "1", f"PHOTON_PLAY_REQUIRED must be 1, got {pins.get('PHOTON_PLAY_REQUIRED')!r}"
assert pins.get("PHOTON_PLAY_URL", "").startswith("https://"), f"PHOTON_PLAY_URL must be an https URL, got {pins.get('PHOTON_PLAY_URL')!r}"
assert re.fullmatch(r"[0-9a-f]{64}", pins.get("PHOTON_PLAY_SHA256", "")), f"PHOTON_PLAY_SHA256 must be 64 lowercase hex chars, got {pins.get('PHOTON_PLAY_SHA256')!r}"

for key in ("PHOTON_PLAY_REQUIRED", "PHOTON_PLAY_URL", "PHOTON_PLAY_SHA256"):
    assert re.search(rf"(?m)^\s*ARG\s+{key}=", prod), f"Dockerfile.control.prod missing global ARG {key}="
    assert not re.search(rf"(?m)^\s*ARG\s+{key}\b", dev), f"Dockerfile.control (dev) must keep /play optional (unexpected ARG {key})"

assert "COPY deploy/photon-play.env /tmp/photon-play.env" in prod, "Dockerfile.control.prod must read checked-in deploy/photon-play.env"
assert "sha256sum -c -" in prod, "Dockerfile.control.prod must verify PHOTON_PLAY_SHA256 via sha256sum -c -"
assert "play.html|play|play/|play/*" in prod, "Dockerfile.control.prod must restrict unpack to play.html and play/*"
assert "org.quasar.pins.photon-play=" in prod, "Dockerfile.control.prod missing org.quasar.pins.photon-play label"
assert "COPY --from=photon-play /play-bundle/ /app/web/" in prod, "Dockerfile.control.prod must copy /play-bundle/ into /app/web/"

ctrl = contract["roles"]["control"]
req_paths = set(ctrl["paths"]["required"])
for p in ("/app/web/play.html", "/app/web/play/assets", "/etc/quasar/photon-play.sha256"):
    assert p in req_paths, f"image-contract.json control.paths.required missing {p}"
assert "org.quasar.pins.photon-play" in set(ctrl["labels"]["required"]), "image-contract.json control.labels.required missing org.quasar.pins.photon-play"
cmds = ctrl.get("commands", {}).get("must_succeed", {})
assert not any("= pending" in k for k in cmds), "image-contract.json must not carry a pending bypass once pinned"
assert any("/app/web/play.html" in k for k in cmds), "image-contract.json control.commands.must_succeed must verify readable /app/web/play.html"
assert any("/app/web/play/assets" in k for k in cmds), "image-contract.json control.commands.must_succeed must verify non-empty /app/web/play/assets"
PY

# build-images.sh must read deploy/photon-play.env by default (no flags needed)
# and pass PHOTON_PLAY_* to control ONLY, never runtime/recovery.
out="$(bash "$repo/deploy/build-images.sh" runtime control --dry-run 2>&1)"
ctrl_line="$(printf '%s\n' "$out" | grep 'Dockerfile.control.prod' || true)"
rt_line="$(printf '%s\n' "$out" | grep 'Dockerfile.vulkan' || true)"
[ -n "$ctrl_line" ] || fail "missing control dry-run command"
[ -n "$rt_line" ] || fail "missing runtime dry-run command"
printf '%s' "$ctrl_line" | grep -qF "PHOTON_PLAY_REQUIRED=1" || fail "control build missing default PHOTON_PLAY_REQUIRED=1"
printf '%s' "$ctrl_line" | grep -qF "PHOTON_PLAY_URL=https://" || fail "control build missing default PHOTON_PLAY_URL"
printf '%s' "$ctrl_line" | grep -qF "PHOTON_PLAY_SHA256=" || fail "control build missing default PHOTON_PLAY_SHA256"
if printf '%s' "$rt_line" | grep -q "PHOTON_PLAY_"; then
  fail "runtime build must not receive PHOTON_PLAY_* args"
fi

# The prod image must fail the build when /play and the web app disagree on the
# tab-only sign-in note (quasar.auth.signed_in_at), in EITHER direction. Guard
# against a future edit silently dropping that check.
prod="$repo/deploy/Dockerfile.control.prod"
grep -qF 'grep -rqF quasar.auth.signed_in_at /app/web/play' "$prod" || fail "Dockerfile.control.prod missing the /play signed_in_at read check"
grep -qF 'grep -rqF quasar.auth.signed_in_at /app/web/assets' "$prod" || fail "Dockerfile.control.prod missing the web-app signed_in_at write check"
grep -qF '[ -e /app/web/play.html ] && [ "$play_reads" != "$app_writes" ]' "$prod" || fail "Dockerfile.control.prod missing the two-way sign-in-note mismatch guard"

echo "PASS photon-play-bundle: pinned release asset, tightened contract, two-way sign-in-note guard, and build-images defaults"
