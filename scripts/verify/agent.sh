#!/usr/bin/env bash
source scripts/verify/common.sh
cd node-agent
run "Rust formatting" cargo fmt --all --check
run "Rust clippy" cargo clippy --workspace --all-targets -- -D warnings
# CI's command, counted: it ends with the tests that skipped themselves here, by reason (#1785).
run "Rust Linux unit tests" bash ../scripts/verify/ci-count.sh node-agent cargo test --workspace
skip "GPU/media live tests require the lab host or the aux host; run the applicable scripts/harness/run-*-acceptance script on that host"
