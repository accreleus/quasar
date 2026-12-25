# Developer tooling catalogue

The complete inventory of Quasar's developer-facing tooling: the `make` interface, the
canonical scripts it delegates to, the acceptance/diagnostic harnesses, and the repo
skills. `make help` is always the live source of truth for targets; `AGENTS.md` holds the
operating contract (verification levels, isolation, authorization rules); this page is the
reference map of what exists and when to reach for it.

## Layering

```
make <target>                  ← discoverable façade (root Makefile, zero logic)
  └── scripts/dx/*.sh          ← testable orchestration (RESULT lines, guards, isolation)
        └── canonical scripts  ← scripts/verify.sh · scripts/dev/dev.sh · deploy/build-images.sh
                                 deploy/redeploy.sh · scripts/harness/run-*.sh
skills (.claude/skills/)       ← judgment-heavy remote workflows, hosts addressed by ROLE
```

Conventions every dx script follows: `PASS/FAIL/WARN <check> — <hint>` lines, exactly one
final `RESULT status=ok|degraded|failed target=<t> <k=v…>` machine line, exit codes
0 (ok/degraded) / 1 (failure) / 2 (usage or guard violation), no secret values in output.
Two deliberate deviations, both documented at their call sites: `session_soak.sh` exits 3
for "this encoder cannot live-resize", and the `make session-*` verbs use
0 ok / 1 degraded / 2 tool error / 3 usage so a caller can tell "the stream is bad" apart
from "I could not read the stream".
Every worktree gets an isolated `QUASAR_INSTANCE` (compose project, 10-port block,
ephemeral test database) so parallel checkouts and agents never collide.

## Make targets

| Target | What it does | Notes |
|---|---|---|
| `make help` | Lists all targets (default target) | Greppable; shows knobs + this worktree's instance/ports |
| `make init` | First-time setup: protocol submodule, devtools image, git hooks, doctor | Idempotent; **never overwrites `.env`** |
| `make doctor` | Environment check: docker, go, node, submodule, disk, remote reachability | Remote check is ADVISORY → `degraded`, not failure |
| `make config-check` | Parses every compose file set (the contributor lane's); diffs `.env` keys vs `docs/configuration.md`; flags keys the retired Compose updater read | Key diff and retired keys are advisory WARN |
| `make ci` | The gates CI runs on a pull request for the changed areas, with each suite's executed and skipped test counts — `[BASE=<branch>] [ALL=1]` | The baseline for ANY change. Prints what only CI runs (real uinput, three engine modes) and where it differs. Floors and ceilings in `scripts/verify/ci-floors.txt`. Ends with one `RESULT` line, kept in `quasar-ci-result` in the git directory |
| `make hooks` | Copy the pre-commit and pre-push hooks from origin/develop into the clone's `.git/hooks` | Every linked worktree shares them; a foreign hook is left alone; `make doctor` reports a missing or stale copy |
| `make verify` | The DX tooling's self-tests only | No DB, no network; builds and tests no component |
| `make test` | All unit suites | = test-go + test-rust + test-web |
| `make test-go` | Go build/vet/test | DB integration tests SKIP without a database — green here ≠ DB-tested |
| `make test-rust` | cargo fmt/clippy/test in the `quasar-devtools` container | Ends with the tests that skipped themselves there, by reason; `bash scripts/verify/ci-gate.sh live` runs the ones that need the toolchain image |
| `make test-uinput` | Node-agent virtual input devices against this host's real `/dev/uinput`, read back through evdev | Needs a host with uinput (`sudo modprobe uinput`); the tests are `#[ignore]`d in `test-rust`. CI runs them on every PR |
| `make test-web` | Web typecheck/test/build | |
| `make test-db` | Go integration tests vs a FRESH ephemeral Postgres | Per-instance port + name; `-p 1` enforced; container always reaped |
| `make docs-metrics-sync` | Copy `docs/session-trace/metrics.json` (the metric manifest) to its Go embed and web bundle copies | Both copies are byte-equality tested; a stale copy fails `go test ./...` |
| `make docs-trace` | Sync the manifest, then regenerate the `trace-format.md` §2 metric table from it | Edit the manifest, never the table; `make verify` fails if the table is stale |
| `make preflight` | doctor + config-check + `make ci` | The pre-merge-to-develop gate |
| `make bench-check` | `qbench check`: HEAD vs the last benched ancestor — `[BASE=<sha> WINDOW=impaired]` | The streaming-path landing gate. Exit 0 clean, 3 regressed (blocks), 4 nothing comparable (**not a pass**), 5 key, 6 not like for like (**not a verdict**). Read-only |
| `make bench-status` | Bench reports waiting on review — `[SPRINT=<slug>]` | Read-only; run it when resuming work. Server + key from `BENCH_URL`/`BENCH_KEY` or `~/.config/qbench/` |
| `make up` / `down` / `restart` | Local agentless stack (postgres + control-plane + web) | No node-agent locally (needs a Linux GPU host); volumes survive `down`. Sign in on the `https://` address it prints (self-signed): the HTTP port refuses sign-in (#604) |
| `make rebuild` | Local: compose build. Remote (`HOST=<role-or-host>`): delegates to `build-images.sh` + `redeploy.sh` | Remote requires typing `HOST=<role-or-host>`, e.g. `HOST=gpu-test` |
| `make status` / `health` | Container state (healthy/degraded/stopped/failed) / endpoint probes | Read-only; safe with a remote `HOST=<role-or-host>` |
| `make logs S=<svc> N=<n>` | Bounded log tail (default 200) | `S=` takes the compose service name on both hosts |
| `make logs-follow S=<svc>` | Streaming logs | The ONLY streaming target — deliberate use only |
| `make dev-web` / `dev-cp` | Native fast loops: vite dev / `go run` vs ephemeral PG | |
| `make diagnose` | One page: git state, instance, stack, health, versions, recent errors | |
| `make diagnose-bundle` | Sanitized tar under `.diagnostics/` (gitignored, 0700) | Redacted (secrets/URL creds/PEM/JWT/bearer); MANIFEST lists inclusions AND exclusions |
| `make session-list` | Every session on a stack, running first — `HOST=` | Read-only |
| `make session-verdict` | The session's **Verdict** — state, reason, evidence tier, clock, and the falsifier table (name/estimator/value/condition/n/holds) — `SID=<id>\|latest HOST=` | Prefers `GET .../verdict`, falls back to the diagnostic bundle on a 404 (older control plane). exit 1 when degraded; an unrecognised verdict is exit 0 + a note. `JSON=1` returns the Verdict verbatim |
| `make session-metrics` | Recent telemetry as a table — `SID= HOST= [SINCE= N=]` | Read-only |
| `make session-trace` | Trace window + events — `SID= HOST= [WINDOW=]` | Read-only |
| `make session-bundle` | Raw diagnostic-bundle JSON to a file — `SID= HOST= [OUT=]` | Written 0600 under `.diagnostics/` by default |
| `make session-capture` | ONE bounded observation of a live session — the encode graph, the encoder's live properties, or a dense burst of encode timings — decoded to a file — `SID= HOST= KIND=pipeline_dot\|encoder_props\|burst_stats\|all [OUT= WINDOWS= WINDOW_MS=]` | Arms, then polls (a 404 while in flight is the poll signal). Written 0600 under `.diagnostics/`; a `.dot` also renders `.svg` when graphviz is installed. Single-flight per session — `KIND=all` runs sequentially. exit 2 names the next command; **501 means the host's agent predates captures → `make rebuild`** |
| `make session-logs` | `quasar-sess-<sid>` / `quasar-pulse-<sid>` / node-agent logs — `SID= HOST=` | Over ssh; on devbox prefer the dozzle MCP |
| `make session-diagnose` | Full smoothness analysis (the former `qdiag`) — `SID= HOST=` | |
| `make admin-token` | Print an admin bearer for a stack — `HOST= [ARGS='--fresh']` | THE one ladder; stdout is the token, stderr the diagnostics |
| `make clean` | Build artifacts only | |
| `make reset CONFIRM=reset` | Remove THIS instance's local containers | Volumes preserved; `CONFIRM=reset-data` also removes them; **never remote** |

## Canonical scripts

| Script | Role |
|---|---|
| `scripts/dx/*.sh` | All make-target logic; `scripts/dx/tests/run.sh` is its deterministic self-suite (guards, redaction goldens, isolation, degraded paths, exit codes) |
| `scripts/dx/admin_token.sh` | **THE admin-bearer ladder** for the whole repo: `$QUASAR_ADMIN_TOKEN` → cached token → mint on the host. Every other script delegates; none carries a second copy |
| `scripts/dx/session.sh` | The live-session reader behind `make session-*`. Fetches; never mints |
| `scripts/dx/session_diagnose/` | The analysis package (bundle analysis, HTML report, IR/FEC experiment runners). Fed a bundle FILE; owns no credentials and no verdict vocabulary |
| `scripts/verify.sh` | Containerized verify runner (`quick`/`web`/`control`/`agent`/`db`/`full`) on the devtools image |
| `scripts/dev/dev.sh` | Container build/test wrapper (`image`/`build`/`test`/`check`/`cargo`/`go`/`go-check`/`go-test-db`/`run <name>`/`shell`) |
| `deploy/build-images.sh` | **The only supported image build path** — forces explicit `--target`, rejects undeclared build-args, validates against `deploy/image-contract.json` before promoting `:latest`. Never relax an assertion to make a build green. `--deploy` additionally recreates this host's node-agent and proves the deployment (below) |
| `deploy/validate-image.sh` | Assert any image against the contract. `--pull --require-digest-ref` validates an artifact that lives in a registry, addressed by digest — that is how `.github/workflows/images.yml` gates a GHCR publish before promoting any tag (`deploy/test-validate-image-refs.sh` covers the reference handling) |
| `deploy/redeploy.sh` | Canonical full-stack redeploy for one environment (web + control-plane + agent from one ref, post-deploy drift-verified) |
| `deploy/db-backup-restore-drill.sh` | Postgres backup/restore drill against disposable containers |
| `deploy/seed-tls-hosts.sh` | Idempotent TLS-host seed (operator path; run automatically by `redeploy.sh`) |
| `scripts/dev/seed-*.sh` | Idempotent catalog seeds for development (benchmark apps, diagnostics app) |
| `scripts/release/release-preflight.sh` · `generate-release-sbom.sh` · `scan-release-image.sh` | Release-evidence gates — deliberately separate artifacts, shared `release-supply-chain-lib.sh` |
| `scripts/release/changelog-section.sh` | Prints one version's `CHANGELOG.md` section — the release notes. The tag-push workflow refuses a tag whose section is missing or empty, before any build |
| `scripts/release/generate-platform-release-manifest.sh` · `validate-platform-release-manifest.sh` | Write and check `platform-release-manifest.v2.json` (the validator also reads the format-1 `platform-release-manifest.json` of older releases), the GitHub Release asset naming each component image by digest and the floor ([schema](../scripts/release/platform-release-manifest.md)). Not `scripts/release/release-manifest.json`, which is the preflight's committed INPUTS file |
| `scripts/release/publish-preview-manifest.sh` · `preview-rules.sh` | Push the preview manifest (`generate-…`/`validate-… --preview`) as a one-layer OCI artifact to `quasar-release-manifest:preview`, refusing to move the tag back, then read it back; `preview-rules.sh` decides which runs write the tag and that it only moves forward ([schema](../scripts/release/platform-release-manifest.md)) |
| `scripts/release/check-release-compatibility.sh` · `collect-release-compatibility-inputs.sh` | The release-time check (#365, ADR 0008): refuses a release whose recovery actor cannot render its images' recipe revisions, whose recipe window does not reach the floor, or whose floor lies above the previous format-2 release. The collector gathers its inputs in the release job (published v2 manifests, `org.quasar.recipe` labels, `quasar-recovery recipes`) |
| `scripts/release/new-release-signing-key.sh` · `sign-platform-release-manifest.sh` · `verify-platform-release-manifest.sh` | The optional detached release signature ([schema](../scripts/release/platform-release-signature.md), #120). Keygen refuses to write inside the repo; the signer takes its key from `$QUASAR_RELEASE_SIGNING_KEY` and verifies its own output before exiting 0. The normative verifier is the updater's Go one — this trio is the producer and the by-hand check |
| `scripts/release/release-cut.sh` (`make release VERSION=x.y.z`) | Cuts a release in one command (#109): moves `## Unreleased` into a dated section, commits + tags `vX.Y.Z` on `main`, pushes both — the push is what fires the tag-push lane above. `--dry-run` previews; `--transform` is the pure changelog rewrite (fixture-testable, no git) |
| `scripts/harness/udprelay` (`redirect.sh`) | User-space UDP impairment relay for a WebTransport flow where the kernel has no netem/tbf/ifb: rate cap with queue (tbf), policer, delay and jitter, loss, outages and burst drops, reorder, shaped at run time over a loopback HTTP control and logged as JSON lines; `redirect.sh` sends one local user's UDP to it with a nat REDIRECT ([guide](testing-e2e-suite.md#shaping-without-kernel-netem-the-udp-relay)) |
| `scripts/harness/lib/harness.sh` (+ `harness-selftest.sh`) | PASS/FAIL/SKIP/report core every `run-*.sh` harness builds on |
| `scripts/validate/stream/bundle.mjs` | Says whether a directory is a valid run bundle of the end-to-end streaming test suite ([guide](testing-e2e-suite.md)) |
| `scripts/validate/stream/run.mjs` (`make e2e-run`) | Runs a plan of scenarios from a test client (launched or attached over CDP) with an ordinary user's sign-in, runs the caller's hook scripts (`HOOKS=<dir>`) for a fault or shaping step, and writes a run bundle ([guide](testing-e2e-suite.md)); `WEB_DIST=<dir>` serves a local web build in its own browser context, for an A/B of a web change |
| `scripts/validate/stream/collect.mjs` (`make e2e-collect`) | Completes a run bundle with its host half, by session id, through the admin API — the diagnostic bundle, the session row, the host's effective settings and both builds ([guide](testing-e2e-suite.md)) |
| `scripts/validate/stream/review.mjs` (`make e2e-review BUNDLE=<dir>`) | Writes `review/summary.json` and `review/REVIEW.md` inside a run bundle: the derived result and counts, each scenario's failed and not-judged criteria as rows (passed ones on one line), the five worst one-second windows, the anomalies each rule can honestly report from `docs/session-trace/thresholds.json`, what was not recorded and why, and the evidence files for a scenario that did not pass ([guide](testing-e2e-suite.md)) |
| `scripts/validate/stream/post.mjs` (`make e2e-post BUNDLE=<dir> HOST=<role>`) | Puts a suite run on quasar-bench: one run per scenario through `scripts/dx/bench_submit.py`, with the bundle's build as the commit, the suite run, client, transport, codec, profile and `clock=raw` as tags, the criteria in the notes, and the review, the scenario files, its pictures and (once) the bundle as artifacts; a skipped scenario posts nothing and posting twice updates the same runs ([guide](testing-e2e-suite.md)) |
| `scripts/validate/stream/compare.mjs` (`make e2e-compare A=<dir> B=<dir> [OUT=<dir>]`) | Compares two run bundles and writes `COMPARE.md` and `compare.json` beside B: what differed about the runs first (each build component, the client, the plan, the runner, the network, one table of the field and both values), then per paired scenario the criteria that changed (regressed, fixed, now judged, no longer judged, observed value changed, only one side), the metric medians after the review's warm-up with B − A and the percent change and no judgement, and the `shots/*.png` pairs by label (identical bytes and sizes, not pixel by pixel); it refuses an invalid bundle and never writes into a bundle or over an existing directory, and the JSON holds only values in a known shape ([guide](testing-e2e-suite.md#comparing-two-run-bundles)) |
| `scripts/validate/stream/pack.mjs` (`make e2e-pack [OUT=<path>]`) | Writes the client half of the end-to-end suite as one `.tar.gz` and one `.zip` for a remote tester who has only Node 22 and Chrome: the runner and its computed import closure, the plans, the thresholds and metric manifest, a `playwright-core` lockfile, a launcher per OS, a README and the commit it was made from. The archive's own entry, `pack-run.mjs`, runs `doctor`, the plan and the bundle validator, then zips the bundle to send back ([guide](testing-e2e-suite.md#the-pack-for-a-remote-tester)) |

### Where things live

`deploy/` holds only what an operator installing Quasar needs (compose files, Dockerfiles,
the image contract and pins, the build/redeploy/validate entrypoints, `patches/`). Everything
else moved out on 2026-08-27:

| Directory | Holds |
|---|---|
| `deploy/overlays/` | Situational compose overlays, none of them part of a normal install: `dev` (the build-from-source shape — `redeploy.sh` applies it), `local`, `multiagent`, `cores`, `profiling`, and `console` (the one operator-facing member — local display). [`deploy/overlays/README.md`](../deploy/overlays/README.md) has the table |
| `scripts/dev/` | `dev.sh`, the compose-overlay test, the volume migrator, the local-audio validator, the dev seeders and the diagnostics-app image |
| `scripts/verify/` | The verify stage scripts plus the devtools image they run on |
| `scripts/harness/` | Acceptance harnesses (`run-*.sh`), `lib/`, `checks/`, `fixtures/`, the `apitest` Go module, and `peer-driver.mjs` (the headless WebRTC peer driver, formerly `p4-troubleshoot.mjs`) |
| `scripts/release/` | Release preflight, supply-chain lib + manifest, SBOM, image scan, the Vulkan encoder runtime probe, the tag-push release lane's changelog/manifest scripts, and their offline contract tests |

### Deploying and proving the agent on a host

`deploy/build-images.sh runtime --deploy`, run on the host itself (`qhost --host <role> sh`,
or a plain shell on the box), builds the agent image and then recreates and verifies the
deployment. The `--deploy` checks are, in order: the running container's image ID equals the
fresh build (the 2026-07-14 wrong-tag trap); the agent process resolves to the image's
**baked** binary at `/usr/local/bin/quasar-node-agent` and not a workspace-compiled one (a
re-introduced compose `command:` override); and `QUASAR_PULSE_IMAGE` names an image that
actually has the PipeWire audio sidecar (the 2026-07-26 silent-audio outage). It absorbed the
former `deploy/build-agent-host.sh`, which was already a thin wrapper over this script.

The companion check is `scripts/dev/validate-local-audio.sh [--capture N]` — PASS/FAIL/SKIP
checks for a session's PulseAudio sidecar: socket/cookie permissions, non-root auth,
sink/source defaults, log scan, optional amplitude capture.

### The harness library

`scripts/harness/lib/harness.sh` is the shared pass/fail/skip/report core for
`scripts/harness/run-*.sh` (extracted from the pass/fail/counter/JSON-report block every
harness used to reimplement under a different variable name — `TOTAL_PASS`, `ST_PASS`,
`PASS_COUNT`). Source it, call `harness_init <name>`, then `pass`/`fail`/`skip`/`harness_note`
your way through a script and finish with `harness_report` (prints `PASS: n FAIL: n SKIP: n`,
writes `deploy/results/<name>-<ts>.json`, exits 1 on any FAIL). The file's header comment has
the full API; `scripts/harness/lib/harness-selftest.sh` is a runnable, stack-free proof it
works (`bash scripts/harness/lib/harness-selftest.sh`).

Two harnesses built on it, for issue #383 (admission on encode slots + live free-VRAM veto):

- `scripts/harness/checks/vram-telemetry.sh [--stack=<name>] [--staleness=SECS]` — standalone,
  idempotent, read-only: is live VRAM telemetry flowing right now? For every GPU on every
  online host it asserts `vram_sampled_at` is fresh and `vram_mb_free` is plausible, and skips
  (not fails) a GPU whose control plane predates #383. Sourceable —
  `scripts/harness/run-admission.sh` calls its `vram_telemetry_check` function directly as its
  own precondition step.
- `scripts/harness/run-admission.sh [--stack=<name>]` — the end-to-end admission harness:
  exhausts encode slots and expects `503 capacity_exhausted` with no session row persisted,
  confirms releasing a session re-admits, drives the live-VRAM veto by direct DB mutation of
  `gpus.vram_mb_free` (snapshotted and restored by its cleanup trap — never a control-plane
  restart, which would drop every agent websocket mid-run), proves a stale sample fails open,
  and confirms an app with no declared VRAM field launches fine. Runs **on the host** (not via
  `dev.sh run`, which mounts only the repo with no docker socket) since it needs `docker exec`
  against the postgres/control-plane containers. Refuses to run against a stack with foreign
  active sessions unless `ADMISSION_ALLOW_SHARED=1`.

## Acceptance / diagnostic harnesses (`scripts/harness/run-*.sh`, via `scripts/dev/dev.sh run <name>`)

This corpus is deliberately curated — one-off investigation harnesses are culled once their
issue closes (precedent: 2026-07-17; recover any from git history). Current set:

| Harness | Proves |
|---|---|
| `scripts/harness/run-admission.sh` | Encode-slot + live-VRAM admission (503 path) |
| `scripts/harness/run-apitest.sh` | OpenAPI conformance vs `protocol/openapi.yaml` |
| `scripts/harness/run-codec-validate.sh` | Per-codec encode/decode validation (h264/h265/av1) |
| `scripts/harness/run-nvenc-fallback-smoke.sh` | Vulkan → vendor-encoder per-session fallback |
| `scripts/harness/run-st-trace.sh` | Session tracer end-to-end (Observability v2) |
| `scripts/harness/run-takeover-peers.sh` | Takeover negotiation with real Chrome pages and no GPU host or control plane (#535): a second browser gets the stream, the first stops, a page that keeps its peer connections keeps its transport. The `spa-*` scenarios drive the real web client (a built `web/dist`, `/v1` mocked) through it: input channel, microphone, tracks, the displaced page's notice. Drives the `browser_host` test in `node-agent` with `takeover-peers/` |
| `scripts/harness/run-spt06-certify.sh` | Encoder certification bench (rung × bitrate, real peer) |
| `scripts/harness/run-soak-profile.sh` | Leak detection: session-cycle soak → CSV → verdicts (LEAK/SUSPECT/FLAT…); `scripts/harness/lib/soak_report.py` |
| `scripts/harness/run-readiness-faults.sh` | RH-02 host-readiness fault injection (#264): runtime stopped, homes root unwritable / exhausted, input withheld, GPU path broken per vendor, proxy and indeterminate results, refusal classification, the override lifecycle including a launch that succeeds, host-local honesty, and reclaim of a SIGKILLed agent's udev export (row 10). Runs **on a docker host** against a disposable stack it creates and owns (compose project and label `quasar.harness.owner=<run id>`, host paths under `/var/lib/<run id>`, and a root-read snapshot of the agent's fixed `/run/quasar-agent` runtime path so cleanup can catch leftovers a kill scenario drops there), never a shared stack: `--control-image=REF --agent-image=REF --role=ROLE [--only=…] [--keep]`. Results are `pass` / `fail` / `unperformed`; exit `0` only when everything passed, `1` on a fail, `4` when something was unperformed, `3` with no docker (so under `dev.sh run readiness-faults` every row is `unperformed`, never passed). Writes a sanitized `deploy/results/readiness-faults-<ts>.json` and `.md`. Matrix: `docs/superpowers/plans/2026-09-19-rh02-264-harness-matrix.md` |
| `scripts/harness/readiness-fixture/` | Test-only Go module (relay rewriting agent readiness on wire, scripted host); never built into images; `make verify` guards this via `readiness-faults:*` checks |
| `scripts/harness/checks/vram-telemetry.sh` | Live VRAM telemetry is flowing (read-only; sourceable) |
| `scripts/harness/peer-driver.mjs` | The headless WebRTC peer the shell harnesses drive |
| `scripts/dev/validate-local-audio.sh` | Session Pulse sidecar audio |
| `scripts/release/probe-vulkan-encoder-runtime.sh` | Vulkan encoder actually registered on this GPU |
| `scripts/release/test-*.sh` | Offline contract tests for the release scripts (mock docker, fixtures). `test-release-preflight.sh`, `test-release-supply-chain.sh`, `test-probe-vulkan-encoder-runtime.sh`, `test-changelog-section.sh`, `test-platform-release-manifest.sh`, `test-release-cut.sh` (git-dependent cases run against a throwaway repo + bare "origin" under `mktemp`, never the real remote), `test-images-changed.sh` (the table behind `images-changed.sh`, which decides whether an Images run builds anything, and with `--pr` which images a pull request builds; a docs-only change builds no image), `test-release-publication-gate.sh` (publication waits for validation, and a pull request publishes nothing). Run them by hand — no verify stage does (a pull request's Images run does run `test-images-changed.sh` and `test-release-publication-gate.sh`), except `test-platform-release-signature.sh` (`release:signature-contract`) and `test-images-changed.sh` (`release:images-changed`), which `make verify` runs |
| `deploy/db-backup-restore-drill.sh` | Postgres backup/restore drill (disposable containers) |

The phase-era harnesses (`run-p1-10-demo`, `run-p3-multihost`, `run-p5-home`,
`run-p4-troubleshoot`, `run-as06-abr-netem`) and the overlap repro were culled 2026-08-27
along with their phases; recover any from git history.

## Skills (`.claude/skills/` — judgment-heavy workflows)

Hosts are addressed by **role** — `gpu-test`, `aux-infra`, `deploy-only` — resolved from
`_shared/hosts.json` (schema + placeholders: `_shared/hosts.example.json`). Skill prose and
script defaults contain no deployment-specific hostnames or hardware; box facts live in each
host's `notes[]`. The `aux-infra` role is the sanctioned infrastructure host (network
impairment, headless browser peer) even where it is not a test target.

| Skill | Use for | Pairs with |
|---|---|---|
| `quasar-host` | Anything that must run ON a fleet host: container build/test loops, stack ps/up/down/logs/health, redeploy, drift between hosts, shell/file staging, GPU checks | everything below |
| `quasar-session` | Launch/observe/tear down a real WebRTC session; headless browser peer (on aux-infra); decode verification; metric series | quasar-netem, quasar-host |
| `quasar-netem` | Network impairment: shape the impairment host's loopback/ingress or the streaming host's egress (`sender`/`ingress` verbs) | quasar-session |
| `quasar-diagnose` | Multi-run smoothness work: soaks, run comparison, the ABR/IR/FEC experiment matrices, the HTML report. Reading ONE live session is `make session-*`, not this skill | quasar-session, quasar-netem |
| `quasar-image` | Fleet image audit/validate/build/re-pin/deploy; wraps the build-images contract flow | quasar-host |
| `quasar-ticket` | Per-ticket discipline vs frozen `protocol/` contracts: TDD, container builds, acceptance line, develop-branch flow (no PR) | — |
| `ship-milestone` | Drive a GitHub milestone end-to-end (issue DAG, tiered subagents, done-gates, report) | quasar-ticket |

Rule of thumb: **mechanical + local → `make`; judgment + remote → a skill.** When both could
work, prefer `make` — its output contract and guards are cheaper to reason about.
