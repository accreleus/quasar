#!/usr/bin/env bash
cd "$(dirname "${BASH_SOURCE[0]}")/../../.." || exit
bash scripts/verify/test-ci-local.sh || exit
exec python3 scripts/verify/ci-parity.py
