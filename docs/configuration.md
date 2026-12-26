# Quasar — Configuration reference

Every runtime knob, as actually read by the code (control-plane Go `os.Getenv`,
node-agent Rust `env::var`). Defaults and accepted values are taken from the call
sites, not from memory — if you change a default in code, update the matching row
here.

Configuration is **environment variables only** (no config files). In a compose
deployment they live in `deploy/.env` and are wired to each service in
`deploy/docker-compose.yml` — the single base file every deployment uses, plus
whichever overlays that host needs (`docker-compose.nvidia.yml`,
`overlays/docker-compose.console.yml`, ...; see `deploy/README.md`). A few
are **compose-interpolation only** (consumed by compose, never read by the apps) —
those are in the last section.

For the node-agent settings that `deploy/docker-compose.yml` passes through as bare keys
(`QUASAR_GOP:`, no value), an empty or whitespace-only value, such as an `X=` line in
`deploy/.env`, means the same as unset.

> **Per-session vs. process config.** The node-agent's `QUASAR_BITRATE_KBPS` and
> `QUASAR_H264_PROFILE` feed only the agent's **probe subcommands**. On a
> control-plane assignment the per-app catalog values (`default_width`, `runtime_spec`, …) and
> the negotiated tier override them — see [the launch-resolution note](#note-launch-resolution).
> The encoder/GPU/ABR/container knobs below apply to every session on that agent.

---

## Control plane

Read in `control-plane/internal/config/config.go` (and storage in
`internal/storage/storage.go`). `LISTEN_ADDR`/`LOG_LEVEL`/`AUTH_TOKEN_TTL` have
defaults; a database (`DATABASE_URL`, or the `QUASAR_DATABASE_*` parts below) is
**required** (startup fails without one). On an owned install the recovery actor sets the
control plane's inputs from its recipe (the Seed section): the password and the secret key
then arrive as files.

| Variable | Default | Values / notes |
|---|---|---|
| `DATABASE_URL` | — (**required**) | Postgres DSN, `postgres://user:pass@host/db?sslmode=…`. |
| `QUASAR_DB_STATEMENT_TIMEOUT` | `30s` | Postgres `statement_timeout`, applied as a `RuntimeParams` on every connection in the pool (#416) — a lock pile-up or a runaway query now surfaces as a returned error instead of parking the caller (and eventually the whole 20-conn pool) forever. Any positive Go duration; a non-positive or unparseable value fails startup. |
| `QUASAR_DB_LOCK_TIMEOUT` | `10s` | Postgres `lock_timeout`, same mechanism as `QUASAR_DB_STATEMENT_TIMEOUT` above (#416) — bounds how long a statement waits to acquire a row/table lock (e.g. a `FOR UPDATE` behind another transaction) before erroring, rather than queuing indefinitely. Any positive Go duration; a non-positive or unparseable value fails startup. |
| `QUASAR_DATABASE_PASSWORD_FILE` | unset | A file holding the database password: the file twin of `QUASAR_DATABASE_PASSWORD`, which an owned install's recovery actor gives the control plane in its secrets volume (`/run/quasar-secrets`). Trailing whitespace is trimmed. Completes only the `QUASAR_DATABASE_HOST` form. Startup fails if the file is unreadable or empty, if `QUASAR_DATABASE_PASSWORD` is also set, or if `DATABASE_URL` is set. |
| `QUASAR_SECRET_KEY_FILE` | unset | A file holding the `QUASAR_SECRET_KEY` value (same format): its file twin. Trailing whitespace is trimmed. Startup fails if the file is unreadable or empty, or if `QUASAR_SECRET_KEY` is also set. An owned install generates the key at install. |
| `QUASAR_LOCAL_ENROLLMENT_FILE` | unset | A combined host: the single-use **local enrollment token** its recovery actor generated for this machine's own node agent. At boot the control plane stores it hashed in `host_enrollments` (single use, no expiry, no minting admin, bound to `QUASAR_LOCAL_ENROLLMENT_NODE_NAME`); a token already present is left as it is, so a restart never re-arms a spent one. Set together with `QUASAR_LOCAL_ENROLLMENT_NODE_NAME`; an empty file fails startup. |
| `QUASAR_LOCAL_ENROLLMENT_NODE_NAME` | unset | The node name the local enrollment token is bound to; no other node can redeem it. Set together with `QUASAR_LOCAL_ENROLLMENT_FILE`. |
| `QUASAR_RECOVERY_CONTROL_SOCKET` | unset | An owned machine only (the recipe sets `/run/quasar-recovery/control.sock`): its recovery actor's control socket. When set, the control plane reads its own machine's identity from it (`install_mode`, `recovery_actor_version`, `recovery_actor_source_commit`, `seed_version`, `database_mode` on `GET /v1/admin/platform/identity` and the release view), at most every 30 s; the control-plane target's `updater_socket` preflight check checks this socket. The control plane applies itself over this socket: the fleet run's control-plane step and a developer apply to the control plane are submitted to the recovery actor. Unset: not an owned machine, no socket is read, and nothing can replace this control plane (its target reads `updater_absent`, and its `updater_socket` check fails naming that it was not installed with the seed). |
| `QUASAR_IMAGE_REGISTRY_HOSTS` | `ghcr.io` | Comma-separated registry-host allowlist for the image-management digest resolver (P3): manifest HEADs and token-realm fetches are refused for any other host, which is the SSRF containment on catalog-supplied registry refs (enforced by the shared `internal/outbound` client since #105). The allowlist names the hosts actually contacted, so a Docker Hub ref needs `docker.io,registry-1.docker.io,auth.docker.io` — the ref's registry, its API endpoint, and its token realm. **Also gates catalog-supplied artwork URLs (#456):** a provider app's `cover_url` is accepted only when it is an `https` URL on one of these hosts; anything else (relative path, plain http, off-allowlist host) falls back to the shipped gradient tile. **The edge release channel reuses this list** for the platform component images, with `QUASAR_PLATFORM_REGISTRY` added to it automatically. **A registry that serves blobs by redirect needs its blob host on this list too:** reading an image's labels fetches a config blob, and GHCR answers that with a `307` to `pkg-containers.githubusercontent.com`, which is followed only if allowed. `ghcr.io` implies that host automatically; any other redirecting registry must have its blob host added here by hand, or edge detection fails with a refused redirect. **The control plane connects directly: `HTTPS_PROXY` / `HTTP_PROXY` are ignored (#1107)** for the registry digest resolver and the GitHub context lookup behind it, so a control plane that reaches the internet only through a proxy cannot use it. |
| `QUASAR_LIBRARY_PROVIDERS` | `steam` | Comma-separated allowlist of `library_provider` names the P5 auto-ensure may install on a discovery enable. The local trust boundary on catalog-declared providers: a catalog image marking itself a provider outside this list is never auto-installed. Passed through the base compose file. |
| `LISTEN_ADDR` | `:8080` | HTTP listen address; must contain a port. Agent-facing surface (`/agent/ws` enrollment, `/v1/agent/*`, `/health`) always serves here in plain HTTP. When the HTTPS listener is on (default), **browser-facing routes on this listener redirect to HTTPS** instead of being served — see `QUASAR_HTTP_REDIRECT`. |
| `QUASAR_TLS` | `auto` | HTTPS listener (#376). `auto` = serve the same handler over TLS on `QUASAR_TLS_ADDR`; `off` = HTTP only (prior behaviour). A misconfiguration (bad addr, port in use, unwritable cert dir) is a **fatal** startup error when not `off`. HTTPS gives the browser a secure context, required for in-game Esc capture (Keyboard Lock) and the Gamepad API. With `off`, first-run setup, sign-in, registration and password change work only through a TLS-terminating proxy named in `QUASAR_TRUSTED_PROXIES`: all four are refused over plain HTTP. `BOOTSTRAP_ADMIN_*` creates an admin, but that admin cannot sign in either, so `off` with no named proxy cannot sign anyone in, and the boot log says so in a `WARN`. |
| `QUASAR_TLS_ADDR` | `:8443` | Address:port for the HTTPS listener. Must contain a port. Published to the host as `${QUASAR_TLS_PORT:-8443}` (nv stack: `18443`). |
| `QUASAR_TLS_DIR` | `/var/lib/quasar-control/tls` | Where a generated self-signed cert/key pair is persisted so an accepted browser exception survives restarts (regenerating every boot would re-prompt). Compose backs this with the `quasar-control-tls` named volume (`quasar-nv-control-tls` on the `nv` stack). In `auto` mode an **unwritable** dir is a clear fatal ("mount a writable volume"). Ignored when `QUASAR_TLS_CERT`/`_KEY` are set. **The pair is generated once and then reused for ~10 years, so SAN changes are not picked up.** Adding a name to `QUASAR_TLS_HOSTS` after first boot therefore does nothing until you re-issue: delete `cert.pem` + `key.pem` from this dir and recreate the container (`docker compose exec quasar-control-plane rm -f /var/lib/quasar-control/tls/{cert,key}.pem` then `docker compose up -d --force-recreate quasar-control-plane`). The new cert is a **new leaf with a new fingerprint**, so every client that already trusted the old one must accept/trust the new one again, including any OS/browser trust store the operator installed it into. `deploy/redeploy.sh` warns (never fails) when the served cert lacks a SAN that `QUASAR_TLS_HOSTS` lists, since re-issuing is the operator's call. |
| `QUASAR_TLS_CERT` / `QUASAR_TLS_KEY` | unset | Operator-provided PEM cert + key (set **both** or neither — setting one is a startup error). When both are set, the self-signed generator is bypassed and these are served as-is. For a browser-trusted cert this is one option; the hardened Caddy overlay (`deploy/docker-compose.hardened.yml`) is the other and remains the recommended real-cert / ACME path. |
| `QUASAR_TLS_HOSTS` | unset | Comma-separated SAN hostnames/IPs baked into the **self-signed** cert (e.g. `play.lan,192.0.2.10`). `localhost`, `127.0.0.1`, `::1`, `QUASAR_PUBLIC_HOST`, and the **control-plane process's own** non-loopback interface IPs are always included. **In a containerised deploy (the default compose stack) that last set is the container's bridge address (e.g. `172.21.0.3`), never the host's LAN IP**, whose addresses live in a namespace the process cannot enumerate. So **LAN access requires this variable**: put the host's LAN IP (and any hostname clients use) in it, or `https://<host-lan-ip>:8443` fails hostname validation with `ERR_CERT_COMMON_NAME_INVALID` permanently. That is a *name* mismatch rather than a trust failure, so trusting the cert does not clear the interstitial. `deploy/seed-tls-hosts.sh` seeds it from the host's primary LAN address and `deploy/redeploy.sh` runs that automatically; a plain `docker compose up -d` operator should run it (or set the variable) **before first boot**, because the cert is generated once and reused. See `QUASAR_TLS_DIR` for the re-issue/re-trust cost of adding names later. Ignored when an operator cert is provided. **Browser note:** with the default self-signed cert the first visit shows a one-time "not secure" warning; accept the exception and the page is then a secure context (`window.isSecureContext === true`). **Three ways out of this, all supported and none mandatory** (first-run wizard v2 §S6-0): (a) keep the self-signed cert and trust it — `GET /v1/tls/certificate.pem` serves it for download, and its SHA-256 fingerprint is logged at startup so the trust step can be verified out of band; (b) mount your own certificate at `QUASAR_TLS_CERT`/`QUASAR_TLS_KEY`; (c) put a reverse proxy (the bundled Caddy hardened overlay) in front — Quasar then keeps its self-signed cert as an internal detail, which is **correct**, and `GET /v1/admin/access-check` detects that topology and stops reporting the cert as a problem. |
| `QUASAR_PUBLIC_HOST` | unset | Single hostname/IP the control plane always folds into the **self-signed** cert's SAN list, alongside whatever `QUASAR_TLS_HOSTS` lists (see above — it is one of the names always included there). On the plain/`nv` compose stacks that is its only effect, and it is optional. The hardened Caddy overlay (`deploy/docker-compose.hardened.yml`) additionally **requires** it (`${QUASAR_PUBLIC_HOST:?Set QUASAR_PUBLIC_HOST}`) and interpolates it to derive `PUBLIC_BASE_URL`, `QUASAR_ALLOWED_ORIGINS`, and the value Caddy itself serves on — that overlay hard-fails to start without it. |
| `QUASAR_HTTP_REDIRECT` | `auto` | HTTP→HTTPS redirect on the plaintext listener. `auto` = when the HTTPS listener is on, browser-facing routes (SPA, `/v1/auth`, sessions, signaling) hit over plain HTTP get a **308** to the HTTPS port (method+body preserved), and plain-HTTP WebSocket upgrades get **426 Upgrade Required**; agent-facing routes (`/agent/ws`, `/v1/agent/*`, `/health`) are exempt and always serve. Rationale: plain HTTP is not a secure context, so the SPA's Keyboard Lock (in-game Esc) and Gamepad APIs silently fail — better to never serve browsers HTTP at all. Requests carrying `X-Forwarded-Proto: https` (hardened Caddy overlay) serve normally, so the redirect never loops behind a TLS-terminating proxy. The header only lifts the redirect, from any peer; it is not proof of TLS, and `POST /v1/setup/claim` and the dev-only `POST /v1/dev/agent-session` take it only from a `QUASAR_TRUSTED_PROXIES` peer, as do `POST /v1/auth/login`, `POST /v1/auth/register` and `POST /v1/me/password`. `off` = serve everything on both listeners (dev escape hatch), except those five routes, which stay refused over plain HTTP. No-op when `QUASAR_TLS=off`. |
| `QUASAR_TLS_REDIRECT_PORT` | port of `QUASAR_TLS_ADDR` | The **external** HTTPS port written into the redirect `Location` header. Needed when the host publishes the HTTPS listener on a different port than the container's (e.g. nv stack maps host `18443` → container `8443`; the compose files wire this to `${QUASAR_TLS_PORT}` automatically). `443` is omitted from the URL. |
| `QUASAR_PLAY_DOCUMENT` | `true` | The off switch for the second web document (#1766). Does nothing unless `QUASAR_WEB_ROOT` holds a `play.html`; then `/play` and `/play/*` serve it (`no-cache`), with its files under `play/` (content-hashed ones under `play/assets/`, cached immutably). Those responses alone get `script-src 'self' 'wasm-unsafe-eval'`, `worker-src 'self'` and cross-origin isolation (COOP/COEP/CORP), so the build must use absolute `/play/...` URLs, no inline scripts, and no cross-origin subresources without CORS or CORP. Static files with precompressed `.br` or `.gz` siblings are negotiated by `Accept-Encoding` when `QUASAR_COMPRESSION` is on (whether or not `play.html` is present), and a static download gets 10 s plus its size at 64 KiB/s instead of the 10 s write timeout. `false` answers `/play` with the app and `/play/assets/*` with 404; restart to apply. It covers `/play` only, and it cannot reach a service worker, so the play build must not register one that caches its document. Compose and source installs set it in `deploy/.env`; an owned install sets it as a seed input or with `quasar-recovery reconfigure` ("Seed" below), which needs a control-plane image of recipe revision 5 or later. |
| `QUASAR_COMPRESSION` | `true` | Response compression (#386): precompressed `.br`/`.gz` siblings shipped alongside static SPA/play assets plus live on-the-fly gzip for an allowlist of text types (HTML, CSS, JS, JSON, SVG, wasm) over 1400 bytes; already-compressed media (artwork PNG/JPEG/WebP, `woff2`), WebSocket upgrades, and responses already encoded pass through untouched. Set `false` to disable all compressed responses (both live gzip and prebuilt `.br`/`.gz` siblings) — e.g. when a compressing reverse proxy already sits in front (the hardened Caddy overlay does `encode zstd gzip`) or while debugging; note the plain and `nv` compose overlays have **no** such proxy, which is why the default is on. The web client's bandwidth probe (`?probe=<ts>`) is always served identity-encoded so its throughput sample stays the size the tier gates were calibrated against (#146). |
| `QUASAR_ACCESS_LOG` | `errors` | `off` \| `errors` \| `all`, independent of `LOG_LEVEL` (#517). One `msg=http` line per matching request: method, path, status, `dur_ms`, `bytes_out` (compressed, on-the-wire), `enc`, `remote` (resolved by the `QUASAR_TRUSTED_PROXIES` policy — the direct peer unless a trusted proxy forwarded the request). `/health` is excluded so the compose healthcheck does not bury the log. `all` logs every request (the original #386 behavior, added because the web UI being unusable over a VPN once left **no** server-side evidence at all). `errors` logs only 5xx responses, preserving that forensic value while staying silent on routine traffic. `off` disables the access log completely. Default `errors`: the #517 readiness audit measured 60-120 routine lines/minute for a single active session from browser polling alone (two independent 1 s client polls plus admin polling), before any other traffic, drowning `docker logs` for a self-hoster — with no knob short of `LOG_LEVEL`, which also silences every lifecycle line an operator actually wants. Booleans are still accepted for backward compatibility: `true` maps to `all`, `false` maps to `off`. |
| `QUASAR_TRUSTED_PROXIES` | unset (empty) | Comma-separated CIDRs (or bare IPs, widened to `/32`/`/128`) naming the reverse proxies **you operate** (#438). This is the only thing that makes `X-Forwarded-For` believable: `internal/ratelimit.ClientIP` reads the header **if and only if** the direct peer falls inside one of these networks, then walks the chain **right-to-left** to the first address that is not itself trusted — everything further left is attacker-supplied and discarded. A malformed or empty chain from a trusted proxy falls back to the peer. `X-Real-IP` is never read (the bundled Caddy overlay does not send it and strips any inbound copy). Governs every per-IP limiter and per-IP log line: login/register (`internal/auth`), signaling (`internal/signal`), agent enrollment (`internal/agentws`), first-run setup claim (`internal/setup`), and the `QUASAR_ACCESS_LOG` `remote` field. **It also decides whose `X-Forwarded-Proto` is believed (#593).** `POST /v1/setup/claim` is served only when the request arrived on the HTTPS listener, or a proxy named here forwarded it with `X-Forwarded-Proto: https`. Anything else gets a `401` that names this variable, before the token is looked at, and a `WARN` (`setup claim: refused over plain HTTP`, bounded to about 10 a minute per source). The token in a refused request crossed the network in clear: restart the control plane to rotate it. From any other peer the header is ignored; only `X-Forwarded-Proto` is read (not RFC 7239 `Forwarded`), every value in it must be `https`, and a named proxy that reports `http` is refused even when it reaches the control plane over TLS. So a proxy pointed at the HTTP port must be named here before first-run setup can be finished through it (the proxy must set the header itself, not pass the client's through); a proxy pointed at the HTTPS port needs nothing. `POST /v1/auth/login`, `POST /v1/auth/register` and `POST /v1/me/password` use the same rule (#604): anything else gets a `403 forbidden` whose message the sign-in, registration and password forms show, before the body is read or the login limiter is charged, and a `WARN` (`credential-route-plaintext`, with the route and source, bounded to about 10 a minute per source). So nobody can sign in through a proxy on the HTTP port until it is named here. Other bearer-authenticated routes and the agent routes (`/agent/ws`, `/v1/agent/*`) are not gated. **A request on the plain HTTP port that carries any `X-Forwarded-*` header from a peer not named here logs `forwarded-from-unlisted-peer`** (a `WARN`, once per peer every 10 minutes, nothing refused): if that address is your reverse proxy, name its address here (not a network, and not an address you do not operate: any client can send `X-Forwarded-For` to a published HTTP port), or sign-in through it is refused. **Empty is the default, and right for a direct-LAN deployment**, where `RemoteAddr` already is the client: no forwarded header is ever consulted. **Behind a proxy, empty is safe but not finished:** nobody can spoof a limiter key or a protocol, but every client shares one budget (on `POST /v1/setup/claim` that is a pre-auth lockout DoS — an attacker burns the budget with bad tokens and the operator can never create the first admin), and first-run setup, sign-in, registration and password change through a proxy on the HTTP port are refused until the proxy is named. Set it when running the hardened Caddy overlay: name the **/16 the compose project's own bridge allocates**, read off `docker network inspect <project>_default` (e.g. `172.18.0.0/16`) — **not** the enclosing `172.16.0.0/12`, which spans every Docker bridge on the box including the default bridge and the host gateway and would trust unrelated stacks' containers as this deployment's edge. A `/0` in either family is **rejected at startup** (it would trust every address there is, which disables the limiters and the plain-HTTP refusal outright); anything shorter than `/8` boots with a `WARN`. **Never name a network you do not operate** — anyone on it can then mint unlimited rate-limit budgets and say a plain-HTTP setup claim came over HTTPS. **If every client reaches the control plane from the same address (rootless engines, Docker Desktop), do not list that address:** point the proxy at the HTTPS port, or put it on the stack's own network. A malformed entry **fails startup**; silently dropping it would leave the deployment looking configured and sharing one budget with nothing in the log to say so. Every boot logs which of the two states the deployment is in. |
| `QUASAR_HSTS_MAX_AGE` | unset (off) | Seconds for `Strict-Transport-Security: max-age=<n>` on the HTTPS listener only (#820); empty or `0` sends none, anything but a non-negative integer fails startup. Never `includeSubDomains` or `preload`. **It pins the whole host name, on every port:** once a browser has seen it over a certificate it trusts, any other `http://` service on that name (a NAS web UI, this control plane's own HTTP port) is forced to HTTPS for the max-age. It does nothing until the browser trusts the certificate, and IP addresses are never pinned. After regenerating the certificate, trust the new one (reach the console by IP to download it) or clear the browser's HSTS entry for the name. A reverse proxy that sets its own HSTS can strip this one. Compose and source installs set it in `deploy/.env`; an owned install sets it as a seed input or with `quasar-recovery reconfigure` ("Seed" below), which needs a control-plane image of recipe revision 4 or later. |
| `LOG_LEVEL` | `info` | `debug` \| `info` \| `warn` \| `error`. |
| `AUTH_TOKEN_TTL` | `24h` | Bearer-token lifetime; any positive Go duration (`30m`, `24h`, `168h`). |
| `BOOTSTRAP_ADMIN_EMAIL` | unset | First-admin bootstrap. Set **all three** to provision/promote an admin at boot when none exists (idempotent). Not "first to register wins". Promoting an existing account sets its password to `BOOTSTRAP_ADMIN_PASSWORD` and signs it out everywhere. |
| `BOOTSTRAP_ADMIN_USERNAME` | unset | — |
| `BOOTSTRAP_ADMIN_PASSWORD` | unset | Subject to the same password policy as every other newly-set password (#513, NIST SP 800-63B style): **at least 12 characters** (128 max), rejected if it is on a small embedded list of common/breached passwords, and rejected if it equals or contains `BOOTSTRAP_ADMIN_USERNAME` or the local-part of `BOOTSTRAP_ADMIN_EMAIL` (case-insensitive). No composition rules (no forced symbols/uppercase/digits). A rejected value fails `EnsureBootstrapAdmin` with `ErrValidation` and creates nothing — the same rule enforced on `/v1/auth/register`, `/v1/setup/claim`, and `POST /v1/me/password`. Applies only to newly-set passwords; an existing stored hash is never re-validated. |
| `QUASAR_DEV_AGENT_AUTH` | `0` (off) | **Dev-only, never for production** (#399). `1` registers `POST /v1/dev/agent-session` — mints a throwaway, auto-reaped identity for automated UI-validation tooling (see `protocol/control-api.md` "Dev-only agent auth"). Absent the flag the route does not exist at all (404 from the mux, not a 403 guard). **The control plane refuses to boot** (`fatal`) when this is `1` and `QUASAR_ENV=production`. Every boot with the flag on emits a `WARN` startup banner naming it. A per-boot random secret (crypto/rand, ≥32 bytes hex) is generated at startup — never persisted across boots — and written to the container log **and** to `/run/quasar/dev-agent-key` (mode `0600`); callers authenticate with it via the `X-Quasar-Dev-Key` header (constant-time compare; wrong/missing key is a bare `401`, no message or timing distinction). The route is served over HTTPS, through a `QUASAR_TRUSTED_PROXIES` proxy that forwards `X-Forwarded-Proto: https`, or to a loopback peer (a caller inside the container); any other request gets a `401` before the key is compared (#594). A published HTTP port is not loopback: see `QUASAR_DEV_AGENT_INSECURE_HTTP`. `make agent-creds` (`scripts/dx/agentcreds.sh`) reads that file via `docker exec` for a local stack. `ttl_seconds` on the request defaults to `1800` (30 min) and is capped at `28800` (8 h); the token TTL is clamped to the identity TTL. The reaper that deletes expired identities runs **regardless of this flag**, so turning the flag back off never strands an identity that was minted while it was on; it deletes them through the same guarded path as `DELETE /v1/users/{id}`, so an expired identity that is still holding a live session survives until that session goes terminal. |
| `QUASAR_DEV_AGENT_INSECURE_HTTP` | `0` (off) | **Dev-only.** `1` (exactly) serves `POST /v1/dev/agent-session` over plain HTTP to any peer. For a stack whose HTTP port is published on the machine's loopback only (`127.0.0.1:<port>:8080`), so the DX verbs (`make agent-creds`, `make admin-token`, `make validate`) can call it from that machine: a published port reaches the control plane from the engine's bridge gateway, never from loopback, so the route cannot tell that tooling from the network. `deploy/overlays/docker-compose.local.yml` and the local stack of `make validate` set it. **Never set it where the network can reach the HTTP port.** Does nothing without `QUASAR_DEV_AGENT_AUTH=1`; the boot banner reports it. |
| `QUASAR_ENV` | unset (= non-production) | Names the deployment environment. Today it gates exactly one thing: `production` makes `QUASAR_DEV_AGENT_AUTH=1` a **fatal boot refusal** (#399) — the control plane exits before it serves a request, rather than running with a dev-only mint endpoint. Any other value (or unset) is treated as non-production. Case-insensitive. `deploy/docker-compose.hardened.yml` — the production TLS-ingress overlay — sets it to `production`, as does an owned install's control-plane recipe (#361), so a real deployment carries it by default; set it explicitly on any other production-shaped stack. |
| `QUASAR_DEV_AGENT_KEY_PATH` | `/run/quasar/dev-agent-key` | Where the per-boot dev-agent key (#399) is written (mode `0600`, directory `0700`). Only read when `QUASAR_DEV_AGENT_AUTH=1`. Override it when `/run` is not writable by the runtime user or is masked by a tmpfs mount; a write failure is **not** fatal — the control plane logs the error and keeps serving with the key available in the log only, but `make agent-creds`' `docker exec` fetch then stops working. |
| `QUASAR_SETUP_TOKEN_PATH` | `/run/quasar/setup-token` | Where the per-boot **first-run setup token** is written (mode `0600`, directory `0700`). The token gates `POST /v1/setup/claim`, the one call that creates the very first admin through the UI instead of the `BOOTSTRAP_ADMIN_*` env dance (`protocol/control-api.md` "First-run setup"). It is minted **only when no admin exists at boot** — a fresh 32-byte `crypto/rand` value, hex-encoded, written to **this file only, never the container log** (the boot log carries the file path and the per-boot rotation note, not the token: unlike the dev-only `QUASAR_DEV_AGENT_KEY_PATH` key, this token creates a production instance's first admin, and log aggregation exposes the WARN stream to principals without host access). Never persisted across boots (restarting before the claim rotates it, so an unclaimed token cannot outlive the process). Once any admin exists — env bootstrap or an earlier claim — **nothing is minted and this file is removed at boot**, so its presence is itself the signal that the instance is still unclaimed. Read it with `docker exec <control-plane> cat /run/quasar/setup-token`; anyone who can do that already has host access, which is the whole trust model. Override when `/run` is not writable by the runtime user or is masked by a tmpfs mount; the write is **mandatory** — because the file is the only place the token exists, a write failure fails the boot with a clear error instead of silently degrading. The token is never returned by any API response and never reaches the SPA. Claim rejections are constant-time, give no missing-vs-wrong distinction, and are rate-limited per source IP (10 failures / minute, bounded in-flight) so a public instance cannot be used to flood the operator's log. The claim is served only over HTTPS, or through a proxy named in `QUASAR_TRUSTED_PROXIES` (see that row). |
| `REGISTRATION_MODE` | `closed` | **First-boot seed only** (LP-SEC-01). Seeds `instance_settings.registration_mode` (`closed` \| `invite_only` \| `open`) once, on a fresh DB. `closed` = the invitation system is off; nobody self-registers until an admin turns it on in the UI (`PATCH /v1/admin/settings`). After the row exists this env is **ignored** — the persisted value is authoritative. An existing open-registration deployment keeps that behaviour only if the operator seeds `open` at the upgrade boot. |
| `PUBLIC_BASE_URL` | unset | Optional (LP-SEC-01). When set (e.g. `https://play.example.com`), the invite-mint response includes a ready-to-send magic link (`<base>/register?invite=<code>`). When unset the field is omitted and the admin UI composes the link from `window.location.origin`. **Also authoritative for the `signaling_url` handed to a PROXIED client.** A launch response tells the browser where to open the signaling WebSocket; that address is normally derived from the request's `Host`. A reverse proxy that rewrites `Host` to its upstream address (the nginx default, and easy to end up with in Caddy) therefore makes the control plane advertise its own private listener — the client leaves the proxy, dials that listener directly, and behind a self-signed cert or from outside the network never connects. The page loads while signaling silently never starts, which reads as a launch that hangs forever rather than as a proxy misconfiguration. Set this to the URL users actually type and a Host-rewriting proxy can no longer produce an unreachable signaling address; only the scheme and host are used, so the invite-link path may keep its own. Resolution order for a proxied request is `PUBLIC_BASE_URL` → `X-Forwarded-Host` → `Host`. The page's Content-Security-Policy lists the same origin (`docs/operations/hardened-deployment.md`). **A request carrying no `X-Forwarded-*` header is not proxied and keeps its own `Host` regardless**, so setting this for invite links cannot break direct LAN access on a deployment whose public name does not resolve internally. |
| `QUASAR_MIN_CLIENT_VERSION` | unset | Native-client hard floor (P9-08 / #236). Strict `MAJOR.MINOR.PATCH` semver (a `v` prefix is tolerated). When set, a native client sending a `client_version` below it at `POST /v1/auth/login` is rejected with **426 `client_too_old`** before authenticating; a value the server cannot parse as ≥ floor is also rejected (it cannot be proven current). A client that sends **no** version (every web / Phase-1 client) always logs in — the additive baseline is preserved. Echoed to clients as `min_client_version`. Unset = permissive (no floor advertised, no gating). An invalid non-empty value fails startup. **Do not set it to `0.6.1` yet.** The newest Photon alpha is macOS only at first, so that floor refuses the only published Linux build, and any `/play` bundle not rebuilt from the newer Photon. Wait for the new Linux build. Restart to change. **#380 extends the same floor past login onto every bearer-authenticated endpoint** — a client may send `X-Quasar-Client-Version: <semver>` on any authenticated request, and the shared `RequireAuth` middleware answers the identical **426 `client_too_old`** below the floor, so raising the floor now takes effect on clients holding a cached token instead of waiting for that token to expire. Absent header = no gate (web/legacy, unchanged). A **malformed** header value is treated as absent and logged once per distinct value, deliberately unlike the login body (which gates it): the header rides every request, so gating a typo would brick an already-signed-in client on every call it makes, and the gate is cooperative anyway — omitting the header evades it just as effectively. |
| `QUASAR_LATEST_CLIENT_VERSION` | unset | Native-client advisory "latest available" version (P9-08 / #236). Strict `MAJOR.MINOR.PATCH` semver. Echoed to clients as `latest_client_version`; a client below it shows a **non-blocking** "update available" soft-warn — the server never blocks on it (soft-warn is client-side). Unset = field omitted. An invalid non-empty value fails startup. Restart to change. |
| `QUASAR_MIN_GSTREAMER_VERSION` | unset | Minimum GStreamer version of a client's media runtime, for compatibility (#1878; `control-api.md` "Media engine"). Strict `MAJOR.MINOR.PATCH` with no leading `v`; an invalid value fails startup; restart to change. Unset = no floor, and nothing below applies. **It refuses new launches only** (`POST /v1/sessions`): never a running session, a reconnect, or a session launched from the web app and attached by a native client. A client states its runtime with `X-Quasar-Media-Engine: gstreamer/1.28.8` (or `browser`, or `none`). GStreamer below the floor, or with no readable version, gets **426 `media_engine_too_old`** with `media_engine` and `min_media_engine_version`; each refusal is logged at INFO with the user and the reported version. A launch that states nothing is read as a browser when it carries `Origin` (`/app`, and `/play` in a browser), and as GStreamer of unknown version when it carries only `X-Quasar-Client-Version`. **Leave it unset for now: no released Photon build states its engine yet, alpha 3 included, so a floor refuses every one of them. Until one does, use `QUASAR_MIN_CLIENT_VERSION`, and read its row first: it can refuse the Linux build.** Those builds show their own "requires a newer version" text, not the server's message. A request read as `browser`, `none` or an unknown engine is never refused. A GStreamer floor says nothing about the other libraries in a client; `QUASAR_MIN_CLIENT_VERSION` is the floor that covers a whole build. The value is the client's own statement: a compatibility check, never access control. Compose and source installs set it in `deploy/.env`; an owned install cannot set it yet (it needs a recipe revision, as `QUASAR_MIN_CLIENT_VERSION` does). |
| `QUASAR_ALLOWED_ORIGINS` | unset | Comma-separated browser origins allowed to open `/v1/signal`, e.g. `https://play.example.com,http://admin.lan:8080`. Each entry must be an exact `http(s)://host[:port]` origin: no path, query, fragment, credentials, or other scheme; an invalid non-empty entry fails control-plane startup without echoing its value. **Since migration 0064 this is an OVERRIDE, not the only source** (first-run wizard v2 §S6e): the allow-list is now an admin-editable column (`instance_settings.allowed_origins`, `PATCH /v1/admin/settings`), and this variable — **when set, including to the empty string** — wins outright and the column is not consulted. Setting it to `""` is therefore the way to pin the list off from the environment. **Leave it unset to manage the list from the admin UI**; existing deployments that set it keep their exact current behaviour. `GET /v1/admin/access-check` reports which source is in force. When neither is configured, only same-origin browser requests are allowed — which is not "deny all", and is why a plain LAN install works with nothing set. Missing `Origin` remains allowed for browserless tooling and still requires a valid single-use signaling token. |
| `QUASAR_ICE_SERVERS` | unset (no ICE servers) | **EXPERIMENTAL, UNSUPPORTED, OFF BY DEFAULT.** ICE servers handed to the browser (#509), as a JSON array of W3C `RTCIceServer` objects, served on `signaling.ice_servers` with every launch and reconnect. **Unset or `[]` is the default and the only supported configuration**: host candidates only, which is what a shared LAN or a VPN joining the two ends needs, and what Quasar did before this knob existed. Nobody gets a relay without setting it explicitly. It is listed here because the variable exists in the code and is read at startup, not because relaying is a capability Quasar offers or supports: it has never been operated outside our own LAN, Quasar ships no TURN server, and the single static `username`/`credential` pair it carries reaches every user who launches a session. A malformed value, a non-ICE scheme, a `turn:` entry missing credentials, or a `stun:` entry carrying them all fail the boot with a message naming the problem, because the failure this validation prevents is otherwise silent. Startup logs the resolved list with credentials redacted, or says none is configured. |
| `QUASAR_WEB_ROOT` | unset | When set, serve the built SPA from this dir for non-API paths (same-origin deploy). Compose points it at `web/dist` mounted as `/app/web`. |
| `QUASAR_ENROLL_SEED_IMAGE` | unset (the installed release's `recovery-actor` image) | Overrides the seed image Admin → Fleet → Add host installs on a new GPU host, as `repository@sha256:<digest>` (the `quasar-recovery` image; a tag fails startup). See "Add host" below. |
| `QUASAR_ENROLL_AGENT_IMAGE` | unset (the installed release's `node-agent` image) | Overrides the node-agent image Add host installs, as `repository@sha256:<digest>` (a tag fails startup). See "Add host" below. |
| `QUASAR_ENROLL_FALLBACK_SEED_IMAGE`, `QUASAR_ENROLL_FALLBACK_AGENT_IMAGE` | unset | The last resort for Add host's seed and node-agent images, below the installed release's and those the control plane's own machine runs (#385): an owned machine's recovery actor sets them to the images it was installed with (control-plane recipe revision 2, #365). Same `repository@sha256:<digest>` rule. See "Add host" below. |
| `QUASAR_PLACEMENT_POLICY` | spread | `""` \| `spread` \| `least-loaded` → spread (default); `locality` → prefer the host holding the user's home (P3-02/P5-07). Unknown value = startup error. |
| `QUASAR_SESSION_GRACE_SECS` | `120` | **Control plane.** How long a host may be silent before the stale-host sweep fails its sessions and marks it offline (#128). A disconnect no longer reaps `running` sessions — the agent holds them across a control-plane restart and re-reports them on its first heartbeat — so this is the backstop for a host that never returns. Measured from `max(last_heartbeat_at, control-plane boot)`: the boot term stops a control plane that restarts after a quiet period from reaping every session before any agent can reconnect. **Must exceed the agent's own grace plus its maximum reconnect backoff (30 s)**; with the agent default of 90 s, 120 s meets that exactly. `0` disables the sweep entirely (a host that never returns then holds its sessions and their reservations indefinitely) — it is a deliberate kill switch, not a shorter window. The sweep ticks at a quarter of this (minimum 5 s), and is inert when agent connectivity is not wired — a backstop that cannot tell a live host from a dead one must reap nothing rather than everything. |
| `QUASAR_VRAM_MIN_FREE_MB` | `1024` | Live free-VRAM admission floor (#383). A GPU accepts a new session only if its most recent agent-reported free-VRAM sample, debited for launches the sample cannot see yet, is at least this. **Advisory, not a reservation** — encode slots remain the race-safe reservation; this only refuses a GPU that is *already* out of memory. `0` disables the veto entirely (slots-only admission) and is the kill switch. Fails **open** in every unknown case: no sample, stale sample, or a card whose `vram_mb_total` is ≤ this floor (an AMD APU's UMA carve-out). A veto rejection is a retryable `503 capacity_exhausted` and logs the GPU plus every number it judged on. Note a floor above a card's total does **not** make that card unusable: the veto abstains, the card stays servable, and any rejection there is ordinary encode-slot exhaustion. |
| `QUASAR_VRAM_INFLIGHT_ESTIMATE_MB` | `QUASAR_VRAM_MIN_FREE_MB` | Per-session debit for sessions admitted too recently for the current sample to show their allocation (#383). Split from the floor so raising the floor for safety does not also multiply the burst debit. Applied to sessions in `{assigned, starting, running, stopping}` whose `started_at` is null or newer than the sample minus one staleness window. |
| `QUASAR_VRAM_STALENESS_SECS` | `20` | How old a VRAM sample may be and still be acted on (#383) — 4× the 5 s heartbeat, matching the agent read-deadline convention. Also the grace margin on the in-flight debit. Beyond this the veto abstains and encode slots decide alone. Must be ≥ 1; an invalid value fails startup. |
| `QUASAR_AGENT_REGISTER_TIMEOUT_S` | `5` | Seconds a new agent connection may stay silent before its `register` (#674); the socket holds a pre-auth admission slot until then, so the window stays short. Whole seconds, 5 to 30; anything else, including `0`, logs a warning and uses 5. An owned agent before 0.5.0 can wait up to 10 s on a slow recovery actor before `register`, so it is dropped on every attempt while its actor stays slow, and the retries can lock out new agent connections from the same address for a minute: set `11` while any host runs one. A Compose install sets it in `deploy/.env`; a control plane started directly (`make dev-cp`) reads it from its process environment; an owned install sets it as a seed input or with `quasar-recovery reconfigure` ("Seed" below), which needs a control-plane image of recipe revision 6 or later, so on an update it can only be set after the update. |
| `QUASAR_READINESS_STALE_SECS` | `60` | Readiness gate freshness window (seconds). Admission excludes a host or GPU that a failing evidence-based readiness check blocks only while the host's last readiness report is no older than this; past it, or when the host has never reported readiness, the gate abstains and nothing is excluded, failing open. Prevents stale evidence from stranding the fleet. Default is four missed 15-second reports. An unparseable, zero or negative value falls back to the default with a startup warning. |
| `QUASAR_STORAGE_PROVIDER` | auto | **First-boot seed / fallback only** (storage-config). `auto` \| `local`. Seeds `instance_settings.storage_provider` semantics but is now a *fallback*: the authoritative value is the admin setting via `PATCH /v1/admin/settings` (read fresh at every launch). **THE PER-HOST STORAGE ROOT IS THE CONTROL** (operator decision 2026-08-10): `auto` and `local` are the SAME behaviour — managed homes go under the session host's effective home root, and **no root is a loud launch error naming the host and the remedy**, never a silent fallback. **`volume` (the docker-volume driver) was HARD-REMOVED (#473, operator direction 2026-08-25)** — Quasar was unreleased at the time, so this is a clean removal with no back-compat owed to an existing volume-backed home: `PATCH /v1/admin/settings` now rejects `storage_provider=volume` with "the docker-volume home driver was removed; use a mount path (QUASAR_HOME_ROOT)", and migration `0068` coerced any instance still on it to `local`. Unknown (including `volume`) = startup error / 400. The admin UI has **no storage-provider picker** (its two remaining options resolved identically before the removal, and its third is gone); the Storage page states the driver in effect and points at Admin → Hosts. `deploy/redeploy.sh` seeds `QUASAR_HOME_ROOT` on a **fresh** install so `auto` resolves to `local`. (History: the wire enum `protocol/openapi.yaml`/`schema.md` still lists `volume` as a schema value — a frozen contract this control-plane-only removal did not touch — but no runtime path accepts or produces it any more; migration `0065`'s volume-fallback pin predates this removal and is superseded by it.) |
| `QUASAR_HOME_ROOT` | unset | Host directory that holds managed homes (`{root}/{user}/{app}`). **This env is now the lowest-priority fallback.** The control plane resolves a session host's *effective* home root per launch: the per-host `home_root` knob override (admin, `PATCH /v1/admin/config/hosts/{id}`) → the host's last-reported `effective_settings.home_root` (the agent's own `QUASAR_HOME_ROOT`) → this control-plane env → empty. Different hosts may therefore use different roots (v1's uniform-root constraint is relaxed by the per-host knob). Absolute path; must exist (or be creatable by docker) on the node-agent host. Any persistent path works. Recommended per-OS: unraid `/mnt/cache/appdata/quasar/homes` (bypasses the `/mnt/user` FUSE overlay; on unraid-style appliance OSes `/var/lib` is RAM-backed and lost on reboot, so use the persistent data share), generic Linux e.g. `/var/lib/quasar/homes`. **Fresh installs are seeded** with `/var/lib/quasar/homes` by `deploy/redeploy.sh` (see `QUASAR_STORAGE_PROVIDER` above). Since 2026-08-10, a host that ends this resolution with an empty root **cannot run managed-home apps at all** — the launch fails naming the host and pointing at Admin → Hosts. **Mount-path (local) storage is the only driver as of #473 (2026-08-25) — there is no fallback docker-volume driver to fall back to at all any more.** |
| `QUASAR_ARTWORK_DIR` | `/var/lib/quasar-control/artwork` | UI-P7 cover-artwork cache root. Fetched/uploaded images are stored here **content-addressed** (`<sha256>.<jpg\|png\|webp>`, sharded by the first two hex characters) and served at `/v1/artwork/<name>`. Deliberately **not** inside `web/dist`: that is a bind mount rebuilt from scratch on deploy, and a `rm -rf dist` swaps the directory inode (see CLAUDE.md #131), which would delete every cached image on every web deploy. Back it with a persistent volume — art is meant to survive a redeploy. If the directory is unwritable, startup **still succeeds**: artwork is disabled with a warning, the artwork routes answer `503`, and the library renders its gradient tiles. |
| `QUASAR_ARTWORK_PROVIDER` | `steamgriddb` | `steamgriddb` \| `none`. `none` disables the third-party lookup even if a key is set — **including one set from the admin UI**, so an operator who switched the provider off does not get it switched back on by someone typing a key in. An unknown value **fails startup** rather than silently leaving the feature dark, so an operator who set a key and mistyped this gets told. **The control plane connects directly: `HTTPS_PROXY` / `HTTP_PROXY` are ignored (#1107)** for SteamGridDB lookups, so a control plane that reaches the internet only through a proxy cannot use it. |
| `QUASAR_STEAMGRIDDB_API_KEY` | unset | **The FALLBACK source for the artwork provider credential** — still fully supported, no longer the only one. The key can now also be set from the **admin UI** (app editor → Artwork), which stores it encrypted (see *Encrypted secrets* below); a stored key **takes precedence** over this variable, and clearing it in the UI falls back here. An existing deployment that set this keeps working untouched. With **neither** source set (the default) the feature is SHIP DARK: no outbound request is ever made, no artwork row is written for a game, and every app keeps `cover_url`/`hero_url` `NULL` — the gradient tile, byte-for-byte the pre-UI-P7 behaviour; the admin API reports `provider_configured: false` and the provider-backed routes answer `409`, which is a documented state, not an error. The admin UI shows which source is in effect (`provider_origin`), so neither direction is silent. **Read the terms before setting this** — see the note below. The value is never logged. |
| `QUASAR_ARTWORK_MAX_BYTES` | `8388608` (8 MiB) | Cap on a single fetched **or** uploaded image. Enforced by the server's own reader, not by a client-declared `Content-Length`. Box art and hero banners are a few hundred KB, so the default is generous. Independently of this cap, an image over 16 megapixels (width × height) is refused before it is stored, since a small file can declare a huge picture. |
| `QUASAR_ARTWORK_SWEEP_INTERVAL` | `15m` | How often the background resolver looks for apps with no artwork record. Any positive Go duration; an invalid value fails startup. The sweeper now runs whenever the interval is positive and resolves the credential on each tick — so a key set from the admin UI is picked up **without a restart** — but a tick with no credential returns as soon as it has looked for one, so an unconfigured deployment makes **no third-party request, queries no apps and writes no rows**. Looking for the credential does read the `instance_secrets` row, so the tick is not entirely free of database work — one indexed lookup per interval is what buys a key set in the admin UI taking effect without a restart. The sweep only ever considers apps with **no record at all**, so resolved art, a cached "no match", and an admin override are each looked at exactly once — art is cached, never re-fetched at browse time. |
| `QUASAR_LIBRARY_SCAN_INTERVAL` | unset (env), `360` minutes / `6h` (database default) | Steam library discovery: how often the control-plane janitor enqueues a scan per (user, provider app, host). **This is the period of the `library.discovery` job** (#536): the job runs on the resolved interval, re-read every dispatcher tick, so an edit moves the next pass with no restart; `GET /v1/admin/jobs` reports it as the job's `interval_secs`, always `locked` (`locked_by` is this env var while it is set, else `instance_settings.library_discovery_interval_minutes`); a `PATCH` of a different `interval_secs` on that job is `422` below 60 and otherwise `409 schedule_locked`; one equal to the reported value is accepted and not stored. A period saved on the job before this change is ignored. It is also the least distance between the two scans that must both miss a game before it is removed (#521, `protocol/schema.md` `library_observations.missing_since`). **Admin-libraries amendment (2026-08-01): this is now an OVERRIDE, not a default.** The operator-UI path is `instance_settings.library_discovery_interval_minutes` (bounds 15..10080 minutes, editable via `PATCH /v1/admin/settings`, admin UI: Settings → Libraries → Scan interval). When this env var is **set**, it wins over the database column — read once at boot, since an env var cannot change without a process restart. Any **non-negative** Go duration is accepted when set. **`0` disables discovery entirely, regardless of the database column or the `library_discovery_enabled` master switch** — the kill switch, unchanged from before this amendment, so an operator can guarantee a control plane makes no scan and no third-party call without needing database access. An invalid or negative value **fails startup**. When **unset** (the recommended path for a normal deployment), the database column is read on every dispatcher tick, so an admin's edit in the UI re-dates the next pass within seconds with no restart (lowering it runs an overdue pass at once; raising it pushes the pass back, never forward) — the same guarantee the master switch already makes. `GET /v1/admin/library/status` reports the **resolved** interval (`scan_interval_secs`) and `interval_overridden_by_env` (true when this env var is the reason), so an operator can always see which source is actually in effect and the UI can grey a control the environment has pinned. Note the interval is only half the gate: the master switch is `library_discovery_enabled` on the `instance_settings` singleton (default **false**, edited via `PATCH /v1/admin/settings`), read **per pass**. Discovery is also inert when no registered host has a managed-home storage root — there is no host path for the node-agent to walk — and `GET /v1/admin/library/status` reports which of these reasons applies, because with auto-publish "nothing appeared" and "nothing ran" look identical otherwise. (The docker-volume driver this inertness used to also name explicitly was hard-removed, #473, 2026-08-25 — it can no longer be configured at all, so the rootless case is now the only one.) |
| `QUASAR_STEAM_APPDETAILS_LOOKUP` | unset (env), `false` (database default) | Opt-in supplement to the built-in Steam denylist. When resolved true, the reconciler consults Valve's undocumented store `appdetails` endpoint for the appids the denylist ladder **would publish**, and suppresses any whose `type` is not `game`. The same answer also fills each tile's description and store details (genres, developer, publisher, release date, controller support; amendment 38), once per tile, so with this off the library has no genres. **This discloses to a third party exactly which Steam appids this instance has installed** — the same privacy class as artwork hotlinking, which UI-P7 explicitly rejected — which is why it stays off by default and why turning it on is an operator's decision, never a default. **Admin-libraries amendment (2026-08-01): this is now an OVERRIDE, not a default.** The operator-UI path is `instance_settings.library_discovery_appdetails_enabled`, editable via `PATCH /v1/admin/settings` (admin UI: Settings → Libraries → App details lookup). When this env var is **set**, it wins over the database column — a privacy-hardened deployment can pin it off (or on) in the environment regardless of what an admin later sets in the UI. When **unset**, the database column is read **per scan report** — never cached — so enabling it in the UI takes effect on the very next report with no restart. `GET /v1/admin/library/status` reports the **resolved** value (`appdetails_lookup`) and `appdetails_overridden_by_env`, same UI treatment as the interval above. It is a *supplement*, never a replacement: it is appended below the denylist ladder, so it can never override an operator-written `allow`/`ignore` rule, and a Valve outage, a rate-limit or an unrecognised appid degrades to "the denylist alone decided" — which is the default behaviour anyway. Bounded at 40 lookups per scan. Accepts `1/0`, `true/false`; anything else **fails startup**. **The control plane connects directly: `HTTPS_PROXY` / `HTTP_PROXY` are ignored (#1107)** for Steam store lookups, so a control plane that reaches the internet only through a proxy cannot use it. |
| `QUASAR_SECRET_KEY` | unset | **Master key for the encrypted-secrets facility.** Base64 of exactly **32 bytes** (`openssl rand -base64 32`), optionally prefixed `"<version>:"` (e.g. `2:<base64>`) — a bare value is version 1. Standard or URL-safe base64, padded or not. **Unset is a supported state and the default:** the control plane boots normally, everything unrelated works, and secret-backed features report themselves unavailable in the admin UI (`master_key_configured: false`). It is deliberately **never generated and persisted** on first boot — a generated key would diverge across a multi-node deployment and make a database backup unrestorable without the node that happened to invent it. A **malformed** value (not base64, wrong length, bad version prefix) **fails startup**, so a truncated paste is caught at boot rather than when a secret you already saved turns out to be unreadable. Never logged; never returned by any endpoint. **Back it up with your deployment secrets — see the warning below.** |
| `QUASAR_SECRET_KEY_PREVIOUS` | unset | Comma-separated **decrypt-only** predecessor keys, each `"<version>:<base64>"`. Exists so key rotation is possible: give the new key a higher version in `QUASAR_SECRET_KEY`, keep the old one here, and rows written under the old key keep decrypting while new writes use the new one. Setting this **without** `QUASAR_SECRET_KEY` fails startup (a decrypt-only key alone cannot store anything). A duplicate version fails startup. |
| `QUASAR_PPROF_ADDR` | `127.0.0.1:6060` | **Operator debug/profiling listener (PROF-01, #388) — ships ENABLED in production.** A second `http.Server`, separate from the application mux, serving `net/http/pprof` plus the Quasar-specific endpoints below. The **loopback default is the security control**: the port is published in no compose file, so the surface is reachable only from a shell on the host (`docker exec`) or a container sharing the namespace. Must contain a port; a portless value **fails startup** rather than silently leaving profiling off. Set to `off` (or explicitly to the empty string) to run no debug listener at all — note this is the one control-plane knob where set-but-empty means "off" rather than "use the default". A bind failure is **not** fatal: it is logged at `error` and the control plane serves on. Full surface and access recipe below. |
| `GOMEMLIMIT` | `1GiB` (compose) | Go runtime soft heap ceiling. Above it the GC works harder instead of letting RSS drift up toward a container memory cap, which is the failure mode the profiling campaign exists to catch. **Soft** — exceeding it costs CPU, it never causes an OOM kill and it is not a quota. Not read by `config.go`; it is a runtime variable set in the compose files, so raise it there if a deployment legitimately needs a bigger heap. |
| `QUASAR_IMAGE_CATALOG_REPO` | `accreleus/quasar-images` | App-image catalog P1 (image-management spec). `owner/name` of the GitHub repo `POST /v1/admin/images/sync` fetches the manifest from, via `raw.githubusercontent.com/<repo>/<ref>/<path>`. `<ref>` is `instance_settings.image_catalog_ref` (a branch, tag or commit; default `stable`). **No API route or console control sets it** (`/v1/admin/settings` does not carry it): to move an install, for example to try an image before it reaches `stable`, run `UPDATE instance_settings SET image_catalog_ref = '<ref>' WHERE id = true;` on the control plane's Postgres. Every sync reads it afresh, so the next sync (`POST /v1/admin/images/sync`) fetches at the new ref; a ref that does not exist leaves the cached catalog serving: the sync answers `200` with the error in `sync_error` (`GET /v1/admin/images` shows it too) and logs the attempted URL at `WARN`. This env is the deploy-time "which repo" the ref is resolved against, for an operator running a private fork or mirror. Read once at boot (`internal/images.NewHTTPFetcher`). **The control plane connects directly: `HTTPS_PROXY` / `HTTP_PROXY` are ignored (#1107)** for the catalog fetch, so a control plane that reaches the internet only through a proxy cannot use it. |
| `QUASAR_IMAGE_CATALOG_PATH` | `quasar-manifest.json` | The manifest's path within `QUASAR_IMAGE_CATALOG_REPO`. Override when a fork renames or relocates the file. **A fetch that 404s** (wrong ref, wrong path, or the manifest not yet published at the pinned ref) never fails a launch — the cached catalog keeps serving and the error surfaces as `sync_error` in the `GET /v1/admin/images` response, with the exact URL attempted logged at `WARN`. **The control plane connects directly: `HTTPS_PROXY` / `HTTP_PROXY` are ignored (#1107)** for the catalog fetch, so a control plane that reaches the internet only through a proxy cannot use it. |
| `TEST_DATABASE_URL` | unset | DB integration tests only — they `t.Skip()` unless set (see `scripts/dev/dev.sh go-test-db`). |
| `QUASAR_JOBS` | `1` | Background-jobs framework master switch. `0` stops the dispatcher entirely: adopted jobs then do not run at all (they no longer have their own tickers), the admin Jobs page reports `scheduler_disabled`, and nothing is scheduled on any host. This is an operator kill switch for a misbehaving job framework, not a way to run jobs the old way — use per-job `enabled` to stop a single job. |
| `QUASAR_JOBS_TICK_SECS` | `10` | How often the dispatcher materializes due runs, claims control-plane runs, reaps abandoned claims and prunes history. Lower bounds manual-trigger latency for control-plane jobs; agent-plane latency is bounded by `QUASAR_JOB_POLL_SECS` on the agent instead. Any positive integer; an invalid value fails startup. |
| `QUASAR_JOBS_TIMEZONE` | `UTC` | IANA timezone used as the seed default for a newly registered job's run window (`jobs.timezone`). Per-job values are admin-editable afterwards and this variable is never re-applied to an existing row. Set it to the site's zone so that "02:00-06:00" means what an operator means by it. An unknown zone name fails startup. |
| `QUASAR_JOBS_RUN_RETENTION` | `50` | Per-job run-history cap. Rows beyond this per (job, host) are pruned by the dispatcher. Also the per-job default for `jobs.history_limit`, which an admin may raise to 500 for a job under investigation. |
| `QUASAR_JOBS_RUN_RETENTION_DAYS` | `30` | Age cap on run history, applied in addition to the row cap: a run older than this is pruned even if the job is below its row cap. The newest finished run of each job and target is kept whatever its age: it is what the schedule measures from. `0` disables the age rule. |
| `QUASAR_JOBS_CLAIM_TIMEOUT_SECS` | `3600` | How long a claimed (running) run may go without a report before the dispatcher marks it `aborted` and re-materializes. Covers an agent that died mid-run. Must exceed the longest expected job; the #488 warm-up's own bound is `QUASAR_TEMPLATE_WARMUP_TIMEOUT_SECS` (600), so the default has 6× headroom. |
| `QUASAR_TELEMETRY_ROLLING_WINDOW` | `1h` | **Session-telemetry retention, rule 1.** While a session is **non-terminal**, its `session_metrics` samples and `session_trace_events` older than this are swept — the bound on a long-lived session. Any positive Go duration; `0`, a negative value, or an unparseable one **fails startup** (unbounded telemetry is not an option an operator gets by typo). Measured against the server-side `created_at` (the ingestion clock), never a reporter's `ts_unix_ms`, so a skewed reporter clock cannot evade the cap. Distinct from the *read* window an admin trace/bundle request asks for (2-10 min, `contract-amendment.md`): that is what a caller wants to see, this is what the server still has. |
| `QUASAR_TELEMETRY_POSTMORTEM_RETENTION` | `24h` | **Session-telemetry retention, rule 2.** When a session reaches a terminal state its telemetry is **frozen, not deleted** — the rolling window stops being applied to it — and kept for this long so `GET .../verdict` and `GET .../diagnostic-bundle` (and `make session-verdict` / `make session-bundle`) still answer on a session that failed hours ago. After it expires the session's samples, its non-capture events, and its `session_trace_clock` row are swept. **Must be >= `QUASAR_TELEMETRY_ROLLING_WINDOW`**, validated at boot: a post-mortem shorter than the window it preserves would delete the evidence it exists to keep. Capture results (`diag.*`) are exempt from this rule and from the rolling window — they leave only with the session row's `ON DELETE CASCADE`. |
| `QUASAR_PLATFORM_RELEASE_REPO` | `accreleus/quasar` | **Platform-release detection (#104/#110).** The `owner/name` repository whose GitHub Releases the `platform.release_detect` job reads. Point it at a fork to follow that fork's releases. **The control plane connects directly: `HTTPS_PROXY` / `HTTP_PROXY` are ignored (#1107)**, so the address check sees the real target, and a control plane that can reach GitHub only through a proxy cannot run detection. Set it to **`off`** (or `none` / `disabled`) to turn detection off entirely: the job still exists in the Jobs page but every run is `skipped` with a reason, no outbound request is made, and the admin Releases page simply reports nothing available. **Empty means the default, not off** — compose forwards every knob as `${VAR:-}`, so a stock install hands the process an empty string and reading that as "off" would disable self-update everywhere. |
| `QUASAR_PLATFORM_RELEASE_API` | `https://api.github.com` | API base for the same job, for a GitHub Enterprise host or a test double. Its host is added to the release client's egress allowlist automatically, so pointing at a different API needs no second knob. Must be `https` — the shared outbound client refuses anything else. |
| `QUASAR_PLATFORM_RELEASE_ASSET_HOSTS` | `github.com,objects.githubusercontent.com,release-assets.githubusercontent.com` | Comma-separated egress allowlist for **release asset downloads**, and the only hosts the download's single redirect may point at. The asset URL and its `Location` are both remote-supplied, so a host outside this list is refused **by name** — the job summary names it and this variable, which is the whole remedy. Separate from the API host because GitHub serves assets from a CDN, and **that CDN moves**: the 302 target was `objects.githubusercontent.com` and is now `release-assets.githubusercontent.com`. Both stay listed; an entry GitHub has stopped using costs nothing, while a missing one stops detection dead (seen live on `v0.2.0-rc.1`). If a future move breaks detection again, the fix is to add the host the summary names. **The control plane connects directly: `HTTPS_PROXY` / `HTTP_PROXY` are ignored (#1107)** for release asset downloads, so a control plane that reaches the internet only through a proxy cannot use it. |
| `QUASAR_UPDATER_ALLOWED_NAMESPACES` | `ghcr.io/accreleus/quasar` | **Developer apply (#360).** Read by the control plane too: `POST /v1/admin/platform/developer-apply` refuses an image outside these namespaces (`409 namespace_rejected`) before any registry is contacted, with the recovery actor's matching rules ("Release trust" below). Each machine's own recovery actor still enforces its own list. The namespaces' registry hosts are added to the developer apply's registry egress automatically. |
| `QUASAR_PLATFORM_INSECURE_REGISTRIES` | — (off) | **Developer apply only (#360), for a test or private registry.** Comma-separated `host[:port]` the control plane reads a developer apply's image labels (`org.quasar.source.commit`) from over **plain HTTP, private addresses allowed**. Only the named hosts; every other registry keeps the hardened client (HTTPS, public addresses only). The images must also be under `QUASAR_UPDATER_ALLOWED_NAMESPACES`. **Digest-bound:** the manifest must hash to the requested digest, an index's chosen child manifest to its descriptor's digest, and the config blob to the manifest's config digest; any mismatch refuses the apply `409 image_unresolvable`, so neither the registry nor the unencrypted link can substitute labels. Plain HTTP still exposes what is read to the network. Leave unset in production. |
| `QUASAR_PLATFORM_REGISTRY` | `ghcr.io` | **Edge channel (#111).** The registry the platform's three component images (`<registry>/<QUASAR_PLATFORM_RELEASE_REPO>/quasar-control-plane`, `.../quasar-node-agent` and `.../quasar-recovery`) are published to. Used while `release_channel` is `edge` or `preview` (which reads `<registry>/<QUASAR_PLATFORM_RELEASE_REPO>/quasar-release-manifest:preview`). On `edge` detection resolves the branch's tag (`o2-<branch>`, the RH06 edge tag family; a control plane that predates RH06 resolves the bare `<branch>` tag, which RH06-era builds no longer move) to a digest and reads the build's identity from the image labels — the stable channel reads a release manifest instead and never touches a registry. This host is added to the `QUASAR_IMAGE_REGISTRY_HOSTS` egress allowlist **automatically**, so repointing the platform images at another registry is one knob, not two. A registry that needs credentials is not supported here: resolution is anonymous-pull only. **The control plane connects directly: `HTTPS_PROXY` / `HTTP_PROXY` are ignored (#1107)** for the edge and preview manifest and image reads, so a control plane that reaches the internet only through a proxy cannot use it. |
| `QUASAR_PLATFORM_RELEASE_TOKEN` | unset | Optional bearer token for the releases listing and asset download. A public repository needs none; set it for a private fork or to lift GitHub's unauthenticated rate limit. Never logged. |
| `QUASAR_PLATFORM_RELEASE_DETECT_INTERVAL` | unset; `24h` on the `preview` channel, `168h` (7 days) on every other | Standard job `EnvOverride` for `platform.release_detect`, which by default runs inside a one-hour window opening 02:00 UTC: every day on `preview`, Mondays on every other channel. Unset, the period follows `instance_settings.release_check` (amendment 48) and an interval saved on the Jobs page is ignored. A Go duration that is authoritative over the admin Jobs page while set; `0` stops the job being scheduled at all. "Check now" (`POST /v1/admin/jobs/platform.release_detect/run`) bypasses the window as it does for every job. |
| `QUASAR_PLATFORM_RELEASE_WEBHOOK_SECRET` | unset | **The FALLBACK source for the release-notification signing secret (#123)** — the primary is the encrypted-secrets store (`platform.release_webhook.secret`, admin UI → Secrets), and a stored value takes precedence. With a secret in effect every notification carries `X-Quasar-Signature-256: sha256=<HMAC-SHA256 over "<timestamp>.<raw body>">` alongside `X-Quasar-Timestamp`, so a receiver can verify the POST came from this instance and cannot replay it under a new timestamp. **Optional:** Slack, Discord and ntfy authenticate by URL and need none, and with neither source set the notification is simply unsigned. Never logged; never returned by any endpoint. Where the notification GOES is not an env var at all — it is `release_webhook_url` on `PATCH /v1/admin/settings` (Fleet ▸ Releases ▸ Notifications). |
| `QUASAR_PLATFORM_WEBHOOK_HOSTS` | unset | Optional comma-separated host allowlist **narrowing** where a release notification may be POSTed (#123). Unset means "whatever host the admin configured", which is already contained: delivery is **https only**, refuses a URL carrying credentials, **follows no redirect**, **refuses at dial any host resolving to a non-public address** (loopback, private, link-local, multicast, unspecified, carrier-grade NAT `100.64.0.0/10` such as a Tailscale `100.x`, NAT64 to such a range, documentation and reserved ranges; delivery to a `100.x` or tailnet receiver worked before #1107 and is now refused), and bounds the response body — the same `internal/outbound` containment `QUASAR_IMAGE_REGISTRY_HOSTS` uses. Set it when the destination should be pinned independently of whoever holds an admin token; a URL whose host is not on the list is refused by name, and the refusal names this variable. `PATCH /v1/admin/settings` refuses such a host when the URL is saved too (`400 validation_failed`). **It cannot re-open the private-address guard:** a LAN, tailnet or loopback receiver is unreachable by design, so a script on the same box needs a public https endpoint (a tunnel, a reverse proxy) in front of it. **The control plane connects directly: `HTTPS_PROXY` / `HTTP_PROXY` are ignored (#1107)** for release-notification delivery, so a control plane that reaches the internet only through a proxy cannot use it. |
| `QUASAR_TELEMETRY_RETAIN_INTERVAL` | unset; job default `5m` | How often the `telemetry.retain` job applies the two rules above. A standard job `EnvOverride`: a Go duration that is **authoritative over the admin Jobs page** while it is set (and shown as env-locked there), `0` is the kill switch that stops the job being scheduled at all, and a malformed value falls back to the job row rather than failing startup. One pass deletes in bounded batches, logs one `INFO` line with the counts, and `WARN`s if it took over 30s or could not drain its backlog. **This job is the only thing that deletes session telemetry** — no ingest path prunes, and reaching a terminal state prunes nothing, so with it disabled telemetry grows without bound. |

### Relay URLs in `QUASAR_ICE_SERVERS`

Write a relay as `turn:<host>:<port>?transport=udp`. Without the `transport` parameter a browser
uses UDP only, while a GStreamer-based client (the desktop native client) also tries TCP to the
relay.

`turns:` is protected by TLS between a browser and the relay. A GStreamer-based client reaches the
same URL over TCP without TLS, the same as `turn:...?transport=tcp`, so list a `turns:` or TCP
relay only for networks that block UDP. Name a `turns:` relay by host name, not by IP address, and
give it no `transport` parameter.

Video, audio and input are encrypted between the client and the host whichever relay is used, and
a relay cannot read them. What a leg without TLS leaves readable is the TURN exchange (the
username, the realm, the values that prove knowledge of the credential, and the addresses of the
client and the host) and what the path of a direct session already shows (handshakes, packet
headers, sizes and timing).

The `username` and `credential` you set are one static pair per entry, sent to every user who
launches a session and valid until you change them. Give the relay an account used for nothing
else, make the credential long and random, and change the pair when a user leaves.

### Console disconnect grace (`QUASAR_CONSOLE_DISCONNECT_GRACE`)

| Variable | Default | Meaning |
|---|---|---|
| `QUASAR_CONSOLE_DISCONNECT_GRACE` | unset (never; 10 min for a monitor read as off) | Unset, a console host's auto-started session is never stopped because its connector reads disconnected: some monitors drop their DisplayPort link when powered off, which the connector cannot tell from an unplug, and the desktop handles the display's return itself. One exception: a monitor still connected that the agent reads as powered off over DDC stops the session after 10 minutes. While the console desktop runs, the agent reads it only once the console's local input has been quiet for 10 minutes, then every 5 minutes, so a game with recent input never sees the read. For that it watches `/dev/input` for activity and keeps only the time of the last event (keys, buttons and motion count), and only while a read could happen (`QUASAR_CONSOLE_DDC` on, `ddcutil` present, the display's i2c bus known). Set to a Go duration to stop the session once the connector has been absent that long (`0` stops at once), with stop reason `console_display_disconnected`; a malformed value refuses startup. |

### Launch admission right after an agent (re)connects (#288)

Right after a host's node agent (re)connects — a recreate, an update, a control-plane
restart, or a network blip — that host is not placeable until its first capacity report
arrives, typically well under 3 seconds and never longer than the control plane's 15 s
websocket handshake cap. A launch that lands in that window gets `503 no_host_available`,
same as a fleet with genuinely no eligible host. It is **retryable**: the web client
retries it automatically for up to 20 seconds before showing an error, which comfortably
covers the window plus one retry. No action is needed unless the refusal persists past
that — then check that the host's agent is connected. Each such refusal is logged by the
control plane as `launch refused: no host available`, with the counts of online hosts,
hosts still awaiting their capacity report, unreported GPUs and hosts registered in the
last 15 s, so the log says which case it was.

### Platform release channel (`release_channel`, admin setting, not an env var)

Which platform releases the admin console offers is an **instance setting**, not a
knob in `deploy/.env`: Admin › Fleet › Releases › Channel, stored in
`instance_settings.release_channel` and settable through
`PATCH /v1/admin/settings`. Accepted values, **default `stable`**; anything else
is `400 validation_failed`. Every install starts on `stable`, owned installs
included: amendment 16's `edge` start for owned installs was withdrawn with the
first stable release of owned installs. An install that started on `edge` stays
there until an admin switches it:

| Value | What it offers | Source |
|---|---|---|
| `stable` | tagged releases with notes, **prereleases excluded** | GitHub Releases + the `platform-release-manifest.json` asset |
| `beta` | the same tagged releases **and the prereleases among them** | the same — beta stores no rows of its own, it lists the ones stable hides |
| `edge` | whatever was last published from `release_edge_branch` (default `develop`), with no notes | the registry (`QUASAR_PLATFORM_REGISTRY`), by image label |

Switching channels **changes what is listed, never what is installed**, and never
starts a check — detection is the `platform.release_detect` job, and "Check now"
is that job's run-now action. `release_edge_branch` is stored and validated
whatever the channel is, and selects nothing on `stable` or `beta`.

**Ordering on `beta` is SemVer precedence, not publication order.** `available`
is ordered by `schema_version`, then SemVer 2.0.0 §11 precedence, then
`built_at`: `0.2.0-rc.2` is below `0.2.0`, which is below `0.2.1-rc.1`, and
`0.3.0-rc.9` is below `0.3.0-rc.10`. Beta is the only channel that needs this,
because an rc cut from `develop` and a patch cut from `main` arrive out of
version order.

**Leaving `beta` never rolls the instance back.** A release whose version orders
below an installed prerelease at the same schema version is not listed on any
channel, so an instance on `0.3.0-rc.1` that switches to `stable` is offered
nothing until `0.3.0` ships — every target reads `no_release` and the instance
stays where it is. See `docs/upgrading.md` "Release channels".

### Encrypted secrets — the master key, and what losing it costs

Operator credentials that are set from the **admin UI** (today: the SteamGridDB
artwork key; more are coming) are stored **encrypted** in Postgres, in the
`instance_secrets` table. The construction is AES-256-GCM with a fresh random
nonce per encryption and the secret's own name bound in as additional
authenticated data, so a ciphertext copied onto another row fails to decrypt
rather than silently becoming that other secret.

**The master key is `QUASAR_SECRET_KEY` and it lives only in the environment.**
It is never written to the database, which is the entire point: a database dump
is not enough to read a stored credential.

Three states, and they are deliberately distinguishable:

| state | what happens |
|---|---|
| **Unset** | Supported and the default. The control plane boots; the admin UI says storing credentials is unavailable on this deployment and points at this variable; any env-var fallback (e.g. `QUASAR_STEAMGRIDDB_API_KEY`) keeps working. Nothing panics and nothing else is affected. |
| **Correct** | Secrets store and read normally. The admin UI shows *configured / not*, a masked hint (the last 4 characters, and nothing at all for a short value), and which source is in effect. |
| **Wrong or changed** | Decryption fails **loudly and specifically**: "the master key does not match the stored secret". It is never reported as "not configured", because the operator's fix is completely different — restore the original key, or re-enter the secret to re-encrypt it under the current one. A stored-but-unreadable secret also does **not** silently fall back to its env var: quietly using a different credential than the one an admin configured is precisely what this facility is built to prevent. |

> **Back up `QUASAR_SECRET_KEY` with your deployment secrets.**
> **If you lose it, every value stored through the admin UI is unrecoverable** —
> there is no recovery path by design, and no copy anywhere in the database or
> on disk. The affected secrets must be re-entered (and, for API keys, possibly
> re-issued at the provider). A database backup restored onto a control plane
> with a different master key will show those secrets as *configured but not
> readable*, with that exact message.

**Rotation** is not implemented, but is not designed out: every row records the
key version that wrote it, and `QUASAR_SECRET_KEY_PREVIOUS` supplies
decrypt-only predecessors, so a rotated deployment keeps reading rows written
under the old key. A re-encrypt sweep can be added later with no schema change
and no wire change.

**Precedence.** A secret stored in the database **wins** over its declared
environment variable. That direction is chosen so a key typed into the admin UI
is never silently overridden by a stale env var — a control that appears to save
and then does nothing is the worst outcome available. Because the env var stays
the *fallback*, an existing deployment upgrades with no change at all, and
clearing a secret in the UI falls back to the env var rather than off a cliff.
The admin UI shows which source is live either way.

### Cover artwork — bring your own API key

**Quasar ships no API key and never fetches artwork on anyone's behalf.** Quasar is
self-hosted, not a SaaS: an operator supplies their own SteamGridDB key, and the
relationship with the provider is theirs. That is why the feature is off by default
— not because the project is blocked on anything, but because there is nothing for
it to use until you provide a key.

**Where to put the key.** Either the `QUASAR_STEAMGRIDDB_API_KEY` environment
variable (unchanged, still supported), or the **admin UI** — app editor →
Artwork → *SteamGridDB API key* — which stores it encrypted (see *Encrypted
secrets* above) and takes effect **immediately, with no restart**. A key stored
that way takes precedence over the environment variable; clearing it falls back
to the variable. The panel always states which of the two is in effect.

Notes from SteamGridDB's public documentation, so an operator knows what they are
agreeing to when they create their own account (read without an account; anything
behind a login could not be verified):

- **Attribution:** the site terms state **no attribution requirement**. Quasar stores
  and can render "Artwork via SteamGridDB" beside the art anyway, so a deployment's
  source is visible rather than implicit.
- **Redistribution / caching:** the terms are **site-wide, not API-specific**, and bar
  distributing "any part or parts of the Site or the Service" without written
  permission, with no API-specific caching carve-out. Quasar caches locally by design
  — it must not hotlink, both so browsing does not depend on a third party being
  reachable and so the library contents are not leaked to them. A personal
  deployment caching art for its own users is the ordinary use of the API; a
  deployment that redistributes it more widely is the operator's call to make.
- **Commercial use:** the terms limit use to "personal, non-commercial" purposes.
  A commercially operated deployment should take that up with the provider.
- **Rate limits:** **none are published**, logged in or out. The client therefore
  self-throttles (one request per 500 ms) and treats a `429` as a distinct,
  named error rather than a generic outage.
- **Images are served from `cdn2.steamgriddb.com`** and reportedly carry no CORS
  headers — another reason art is cached and re-served locally rather than
  hotlinked.

None of the above is legal advice. The key is the operator's, and so are the terms
attached to it. `QUASAR_ARTWORK_PROVIDER=none` disables the third-party half
outright while keeping admin upload and explicit-URL override working, which is the
right setting for a deployment that would rather supply its own art.

### Debug / profiling listener (`QUASAR_PPROF_ADDR`)

`control-plane/` had no profiling hooks at all until PROF-01 (#388): no `pprof`,
no `expvar`, no `runtime/metrics`. There was no way to answer "why has this box
grown to 4 GB after three weeks" on an operator's own hardware.

**It ships enabled** (decision, Michael 2026-07-31). Diagnosing a long-uptime box
on somebody else's machine, without asking them to rebuild an image, is the whole
point of having it.

**The listener is a separate `http.Server`, never a route on the application
mux.** That is deliberate and load-bearing:

- The application mux is internet-reachable on a hardened deploy. A loopback bind
  is a *network-level* guarantee that no future routing or middleware mistake can
  widen.
- `RegisterRoutes` feeds the OpenAPI drift test, which asserts the registered
  `/v1` surface matches `protocol/openapi.yaml` exactly. A separate server touches
  none of that.
- The `RequireAuth` → `RequireAdmin` gate is unchanged. pprof is not admin
  surface, it is *operator* surface, and the operator has shell.

Two unit tests hold this shape in place: one asserts `RegisterRoutes` registers
nothing under `/debug`, the other asserts no compose file publishes 6060.

**Access.** There is no host port. Use a shell in the container:

```bash
# heap, the one that answers "what is growing"
docker exec quasar-control-plane wget -qO- 127.0.0.1:6060/debug/pprof/heap > heap.pb.gz
go tool pprof -http=: heap.pb.gz

# two snapshots hours apart, diffed — this is how a leak shows itself
go tool pprof -base heap-t0.pb.gz heap-t1.pb.gz

# a leaked goroutine names its own bug in the blocked stack
docker exec quasar-control-plane wget -qO- '127.0.0.1:6060/debug/pprof/goroutine?debug=2'

# 30 s CPU profile
docker exec quasar-control-plane wget -qO- '127.0.0.1:6060/debug/pprof/profile?seconds=30' > cpu.pb.gz
```

The production image is built `-trimpath -ldflags="-s -w"`, which strips DWARF and
the ELF symbol table but **not** Go's `pclntab`. `go tool pprof` symbolises Go
frames from `pclntab`, so profiles off the shipped binary resolve to function
names and line numbers with no build change.

**Quasar-specific endpoints** on the same listener:

| Endpoint | Purpose |
|---|---|
| `GET /debug/quasar/pool` | `pgxpool.Stat()` as JSON. Pool exhaustion is invisible otherwise and is the most likely Go-side production stall: `acquired_conns` pinned at `max_conns` with a rising `empty_acquire_count` is the signature. Answers `503` if no pool is wired. |
| `GET /debug/quasar/runtime` | Goroutine count, `GOMAXPROCS`, `GOMEMLIMIT`, and the heap counters, without downloading and parsing a profile. This is what the soak harness samples per cycle. |
| `POST /debug/quasar/mutexprofile?fraction=N` | Arms mutex profiling (`0` disables, `1` samples every event, `N>1` samples 1/N). Returns the fraction that was in force before. |
| `POST /debug/quasar/blockprofile?rate=N` | Arms block profiling (`0` disables, `1` tracks every blocking event, `N>1` samples one event per N ns blocked). |

**Mutex and block profiling are off at boot and are runtime toggles, not boot
config**, because both carry a real steady-state cost. Arm one for a ten-minute
window, capture `/debug/pprof/mutex` or `/debug/pprof/block`, then disarm.

**Threat model**, stated because the folklore is wrong in both directions:

- A Go **heap profile does not contain memory contents.** It is aggregated
  allocation stacks and counts. It cannot leak a token or a password hash.
- What *does* disclose: `/debug/pprof/cmdline` (argv),
  `/debug/pprof/goroutine?debug=2` (full goroutine stacks, i.e. internal structure
  plus partial argument values as raw words), `/debug/pprof/trace` (an execution
  timeline).
- The availability risk is an unbounded `?seconds=`: anyone who can reach the
  endpoint can hold a profile open indefinitely.

The loopback bind answers all three, which is why it is the default and why the
port is published nowhere. The listener also answers `403` to any
request with an `Origin` header, a `Sec-Fetch-Site` header (every current browser
sends one to loopback, on navigations and `<img>`/`<script>` loads too) or a
`Host` that is not `127.0.0.1`, `[::1]` or `localhost`, so a web page on the host
cannot drive it (cross-site POST, image GET, DNS rebinding). The IPv4-mapped
`[::ffff:127.0.0.1]` is refused as well, because a browser sends no
`Sec-Fetch-Site` to it. `wget`, `curl` and `go tool pprof` send none of these. A
browser too old to send `Sec-Fetch-Site` or `Origin` (Chrome before 76, Firefox
before 90, Safari before 16.4) is not stopped.
**If a profile is needed from a remote box, pull it
over SSH — do not widen the bind address:**

```bash
ssh operator@host 'docker exec quasar-control-plane wget -qO- 127.0.0.1:6060/debug/pprof/heap' > heap.pb.gz
```

Note the listener is on the *container's* loopback, so a plain `ssh -L` port
forward to the host reaches nothing: the hop has to go through `docker exec` (or a
container sharing the namespace).

---

## Node agent — connection & identity

Read in `node-agent/src/config.rs`. `CONTROL_PLANE_URL` is **required**.

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_ENROLLMENT` | unset | **The one-paste way to join a second host (#12).** Admin → Fleet → Add host also prints a one-line installer (`deploy/enroll-host.sh`, served by the control plane itself at `/enroll-host.sh`; a self-signed control plane is fetched with `curl --pinnedpubkey`) that hands this string to the seed on the new machine, whose recovery actor gives it to the agent as `QUASAR_ENROLLMENT_FILE` — see "Add host" below. The enrollment string itself: `qenr1.<FINGERPRINT>.<base64url(wss-url)>.<token>`. It supplies the control-plane URL, the certificate fingerprint to pin, and a minted single-use enrollment token in one value — the fingerprint is first and verbatim (uppercase colon-separated SHA-256, exactly as the control plane logs it) so you can compare it by eye before pasting. The agent refuses a string carrying a `ws://` URL. Precedence when other variables are also set: `CONTROL_PLANE_URL` overrides the URL inside it (logged at WARN — split-horizon deployments) **but only with another `wss://` address — a `ws://` override is fatal even with `QUASAR_ALLOW_PLAINTEXT_AGENT=1`**, because it would send the string's own token in cleartext (unset `QUASAR_ENROLLMENT` and use `ENROLLMENT_TOKEN` if cleartext is really intended); `CONTROL_PLANE_FINGERPRINT` overrides the fingerprint inside it (WARN — the certificate-rotation path); an `ENROLLMENT_TOKEN` that *differs* from the token inside it is fatal; a saved pin that differs from the configured one is superseded with a WARN. An empty fingerprint segment (`qenr1..`) means the control plane is behind a real-CA certificate and is logged as such at connect, so a mispasted string is visible. Once enrolled, the pin is saved beside the node secret (`NODE_SECRET_PATH` + `.tls`) and this variable can be removed. |
| `QUASAR_ENROLLMENT_FILE` | unset | The file twin of `QUASAR_ENROLLMENT` (#357): a path whose contents (trimmed) are the enrollment string, with exactly the same meaning. On an owned install the recovery actor sets it to `/run/quasar-secrets/enrollment`, a read-only file in the agent's secrets volume, so the string never enters the container environment. Setting both variables is a startup error; an unreadable file is a startup error naming the path, never the contents; an empty file is the same as no enrollment string. Unset, `QUASAR_ENROLLMENT` behaves exactly as before. |
| `QUASAR_RECOVERY_SOCKET` | unset | Set only by the recovery actor's recipe (#357): the agent socket, `/run/quasar-recovery/agent.sock`. Its presence makes this an **owned** install: before every `register` the agent reads the actor's `GET /v1/status` there and registers `install_mode: "owned"`, `updater_present` = whether the actor answered, and the actor's `recovery_actor_version`, `recovery_actor_source_commit` and `seed_version` (agent-api.md amendment 14). No answer logs `token="install-actor-unreachable"` and registers `updater_present: false`. Unset (a Compose or source install), the host has no recovery actor: the agent registers `updater_present: false` and its `install_mode` from its own image reference (a registry host or a bare local tag), and its `updater_socket` readiness check reads not applicable. Do not set it by hand. |
| `QUASAR_BUILT_AT` | set by the image | The agent image's build time (RFC3339), set at the bottom of `deploy/Dockerfile.vulkan`'s runtime stage beside the `org.quasar.built.at` label. The agent reports it as `built_at` on `register`; unset, empty or `unknown`, the host reads as identity-unknown and is never offered a platform release. It is read at run time rather than compiled in so a rebuild of an unchanged tree reuses the cached agent compile (#866). Do not set it by hand. |
| `QUASAR_CONSOLE_ACCESS` | unset | Set only by the recovery actor's recipe (RH-07 #395), to `1`, on an owned agent created with console mode's additions. From recipe revision 4 they are only what the agent launches and watches a console session with: a device rule for i2c-dev (major 89; on a rootless engine each host `/dev/i2c-N` passed as a device instead), logind's seat and session state read-only, `/dev/tty8` (console mode's own virtual terminal) when the host has it, and `QUASAR_HOST_UDEV_DATA`/`QUASAR_HOST_SOUND`; no capability and no sound device, which the console session's container is given instead. A revision-3 agent (one an actor puts back) also gets `SYS_ADMIN`, `/dev/snd`, `/proc/asound` and the ALSA rule. The agent asks for them on its agent socket (`POST /v1/console`); the actor replaces the agent with verify-and-restore, on a host whose `/dev/dri` its device probe found, in either engine mode. Unset, the container has none of them. Do not set it by hand. |
| `QUASAR_HOST_SOUND` | unset | Set by the recovery actor on a recipe-revision-4 console agent (#461): `1` when the host has a sound device, `/dev/snd`, which a console session's container is given, `0` when it has none. Read only when console mode is turned on, never at the actor's own start, so a sound card that appears during a live console session re-creates no agent; turn console mode off and on to pass it. Until a console host's console mode is turned off and on after the upgrade to revision 4 the variable is unset and `console_sound` reads `unknown`. On Podman, `1` is also what proves the console container's `/dev/snd` bind exists, as the agent has no view of it. The agent holds no sound device itself; unset, it looks for the host's `/dev/snd` at `/host/dev` (a Compose install binds the host's `/dev` there, and the console overlay sets no sound fact), then in its own `/dev`. Do not set it by hand. |
| `QUASAR_HOST_FUSE` | unset | Set by the recovery actor's recipe from revision 3: `1` when the host has `/dev/fuse`, `0` when it does not, since the agent no longer sees the host's `/dev`. Any other value, or unset, makes the agent look for `/dev/fuse` itself. Not an operator knob. |
| `QUASAR_HOST_UDEV_DATA` | unset | Set by the recovery actor on a console agent (#460): `1` when the host has udev's device database, `/run/udev/data`, which a console session's container is given read-only, `0` when it has none. The actor reads it only when console mode is turned on, never at its own start, so an upgrade alone re-creates no agent: until a console host's console mode is turned off and on after the upgrade the variable is unset and `console_udev` reads `unknown`. On Podman it is also what proves the console container's `/run/udev/data` bind source (the runtime refuses a bind source the agent cannot see, `token=application-bind-source-missing`), so there a console launch is refused until it reads `1`. The Compose console overlay sets `1`; set `0` there on a host without systemd-udevd. |
| `CONTROL_PLANE_URL` | — (**required** unless `QUASAR_ENROLLMENT` supplies it) | Control-plane WebSocket, e.g. `ws://localhost:8080` or `wss://cp.example:8443` (HTTP base for the agent pull channels is derived from it: `ws→http`, `wss→https`, strips `/agent/ws`). **`wss://` works (#12)** and both agent clients — the websocket and the node-secret HTTP polls — verify the same way: **pinned** to the control plane's leaf certificate when a fingerprint is known (from `QUASAR_ENROLLMENT`, `CONTROL_PLANE_FINGERPRINT`, or the saved pin), else against the bundled WebPKI roots (a real certificate, e.g. the Caddy overlay). Under a pin, SAN and expiry are not checked — the pin is the identity, and the self-signed default routinely lacks the LAN name or IP you dial. **`ws://` is cleartext**: the enrollment token and the node secret cross it as plain JSON. It is allowed without ceremony only to loopback (`localhost` / `127.0.0.0/8` / `::1`, the single-host compose default); to any other host the agent refuses to start unless `QUASAR_ALLOW_PLAINTEXT_AGENT=1`. |
| `QUASAR_SESSION_GRACE_SECS` | `90` | **Node agent** (the control plane has its own setting of this name, default `120`). How long the agent keeps its sessions running after it loses the control plane before it stops them (#128). `0` stops them as soon as the connection drops; a value that is not a number means the default. Keep it below the control plane's value minus 30 s. Neither Compose nor an owned install passes it to the agent. |
| `CONTROL_PLANE_FINGERPRINT` | unset | Manual certificate pin: the SHA-256 the control plane logs at startup (`fingerprint=…`, also on the admin Access panel and `GET /v1/admin/access-check`). Accepts `AB:CD:…`, lowercase, bare hex, or a `sha256:` prefix. Use it to **rotate**: after a control-plane certificate is re-issued every pinned agent stops connecting (it logs `token="cp-tls-pin-mismatch"` with the expected and observed values) until this is updated — one value per host, no re-enrollment, the node secret and host row survive. Overrides the fingerprint inside `QUASAR_ENROLLMENT` and the saved pin. Does nothing on a `ws://` URL (logged at WARN). |
| `QUASAR_ALLOW_PLAINTEXT_AGENT` | unset (off) | `1`/`true` permits a `ws://` control-plane URL to a **non-loopback** host. Only for a network you own end to end (a VPN or private link) and only as a transition: the credentials are on the wire. Every connect logs the policy. Existing single-host installs dial loopback and never need this. |
| `ENROLLMENT_TOKEN` | unset | Presented on first enrollment: a token this control plane minted (Admin → Fleet → Add host; the token part of the enrollment string, after its last `.`), or a combined host's local token. There is no fleet-wide static token: the control plane redeems nothing else. Optional once the node secret is persisted (`NODE_SECRET_PATH`). An empty/whitespace-only value is treated as unset. **#519: if there is no persisted node secret AND this is unset/empty, the agent cannot ever register — it logs `token="boot-enrollment-unconfigured"` naming this variable and the admin Hosts page, then exits non-zero** (after a short delay, so a `restart: unless-stopped` compose policy crash-loops visibly rather than hot-spinning) instead of idling forever in the reconnect loop while the engine shows it healthy. Get a token from Admin → Fleet → Add host (a minted per-host token, or the whole enrollment string via `QUASAR_ENROLLMENT`). |
| `ENROLLMENT_TOKEN_FILE` | unset | The file twin of `ENROLLMENT_TOKEN` (#361): a path whose contents (trimmed) are the token, with the same meaning. A combined host's recovery actor gives its own agent the machine's single-use local enrollment token this way, from the agent's secrets volume. Setting both is refused at start; an unreadable file names the variable, never its contents. Read by agents of recipe revision 2 or later. |
| `NODE_NAME` | system hostname | Stable identity for the host; also scopes the default secret path. |
| `NODE_SECRET_PATH` | `/tmp/quasar-{NODE_NAME}-secret` | Where the per-node secret (issued at enrollment) is persisted. In compose this is a named volume so it survives restarts. The certificate pin learned at the first verified `wss://` connection is saved next to it as `<path>.tls` (0600, created atomically, never following a symlink). On a **reconnect** it is refreshed only when `CONTROL_PLANE_FINGERPRINT` supplies a different pin — the operator-driven rotation path; a pin arriving via the enrollment string never overwrites an existing file. A register that **mints a node secret** (a first enrollment, or the #199 re-enrollment below) does refresh it whatever named the pin: that register replaces the identity the saved pin belonged to, and the pin being written is the one that just verified the handshake — otherwise a host re-enrolled onto a second control plane keeps the first one's fingerprint and cannot connect at all once `QUASAR_ENROLLMENT` is removed. The managed-image state is `<path>.images.json`. **#199 — this file outlives the control plane that minted it.** The agent presents the saved secret in preference to `ENROLLMENT_TOKEN`/`QUASAR_ENROLLMENT`, so a machine re-enrolled against a *different* control plane arrives holding a credential that one has never issued and is refused `host_not_found`. The agent recovers on its own: it re-registers **once per reject** with the configured enrollment token, which mints a fresh identity and overwrites this file (logged `token="cp-register-stale-identity"`). Once per reject, not latched — a control plane that is merely mid-restore still gets the saved secret offered on the next attempt. With no token configured there is nothing to fall back on: the agent logs `token="cp-register-stale-identity-unresolvable"` naming this path and the reset route, and `deploy/enroll-host.sh --reset-identity` (or `QUASAR_RESET_IDENTITY=1`) does the clearing. Container ownership is persisted in `<path>.container-owner` (0600), locked for the agent process lifetime. Keep it with the node state: a concurrent agent sharing this state or a malformed owner file fails startup with `boot-container-ownership-unavailable`. Startup cleanup removes only matching-owner session/audio containers; foreign and legacy unlabelled containers are preserved for manual review. Never delete or replace the owner file while an agent runs. |
| `RUST_LOG` | `info` | `tracing` env-filter (e.g. `debug`, `quasar_node_agent=debug,info`). `info,quasar.wt.send_times=debug` adds one line every 5 s per WebTransport client (`token="webtransport-send-times"`): for the window's video frames, p50, p98 and max of the time from encoder output to the first and to the last datagram handed to QUIC, FEC repairs included. Time spent inside QUIC after that (its pacer, its window) is not in it. Not for PyroWave frames. |
| `QUASAR_LOG_FORMAT` | `text` | `text` \| `json`. `text` is the human format operators read out of `docker logs`; a session's lines carry a `session{id=<session_id> host=<node_name>}` span prefix. `json` emits one object per line with the event's own fields flattened to the top level and the open spans under `spans` — for a log shipper, not for reading. An unrecognised value warns (`token="log-format-unrecognised"`) and falls back to `text`. Logs go to stderr either way; a fatal signal's crash report (thread, fault address, stack words, mappings, return addresses) is plain text there in both. Every WARN/ERROR line also carries a stable `token=<kebab-name>`; see `.claude/rules/agent-logging.md`. |
| `QUASAR_JOB_POLL_SECS` | `60` | How often the agent polls `GET /v1/agent/jobs/pending` for work the control plane has scheduled for this host. Also the worst-case latency of an admin "Run now" on an agent-plane job, which the API response says out loud. `0` disables the job client on this host: scheduled agent-plane jobs are then never claimed and show as overdue in the admin viewer. |
| `QUASAR_WT_PORT` | `4433` | UDP port of the agent's WebTransport listener (transport #2, `protocol/transport-webtransport.md`). One port per host serves every session; open or forward it for browsers that reach the agent directly. To reach it from the internet, forward this UDP port and set the host's public URL with certificate `agent`; a reverse proxy is not supported in 0.6 (site page *Reaching Quasar remotely*, section "WebTransport from the internet"). `0` turns the listener off, and the agent then reports WebRTC only. A port it cannot bind leaves it WebRTC-only with `token="webtransport-bind-failed"`. The listener presents a self-signed ECDSA P-256 certificate valid 13 days, made at start and rotated with a 72 h / 24 h overlap; its hashes go to the control plane in every capacity report. |
| `QUASAR_WT_UNAUTH_PER_SOURCE` | `4` | How many not-yet-authenticated WebTransport connections one source may hold, out of the listener's 64. A source is an IPv4 address or an IPv6 /64, and it is validated with a QUIC Retry before it counts. `0` removes the per-source cap. That is a trade-off: only the global 64 then bounds a flood, and a source behind one shared address (a NAT, or a proxy, which 0.6 does not support for WebTransport) is then not limited per client. The /64 grouping has two edges of its own: on a SLAAC home or office LAN every client shares one /64, so the whole LAN shares this cap (raise it, or set `0`, there), and `fe80::/64` merges link-local peers across interfaces. A connection is closed if no `hello` arrives 5 s after its QUIC accept, and every write on its way to authentication is bounded by the same 5 s. A client whose QUIC stack offers datagrams under 1100 bytes, or none, is closed `4400` before its token is spent. |
| `QUASAR_WT_REF_RECOVERY` | `off` | `1`, `true` or `on` → a WebTransport session's encoder holds anchor frames (`num-anchors`: Vulkan H.264 2, Vulkan HEVC and AV1 4, NVENC HEVC 4; NVENC H.264 and AV1 0), and a late frame from a client that reports `decoded` is repaired with a recovery frame coded from the newest anchor that client decoded instead of a keyframe (`transport-webtransport.md` §Loss recovery 6); each repair logs `token="webtransport-ref-recovery"` with `outcome=recover` or `keyframe`. Off (the default, also `0`, `false`, `off`) → `num-anchors` stays 0, so every encoder's output is unchanged, and every repair is a keyframe. Off by default because a hardware decoder this was not checked on decodes a wrong reference silently. Anything else warns (`token="wt-ref-recovery-unrecognised"`) and stays off. Read once at agent start. |
| `QUASAR_HOTLOAD_CROSS_TRANSPORT` | `off` | `1`, `true` or `on` → the agent advertises `adopt_restream_transport_v1` in `register` (beside `adopt_restream_v1`, when the launch helper is installed) and moves an adopted warm Steam runtime across WebRTC and WebTransport (amendment 106, `protocol/agent-api.md` §`session_assign` step (d)). Off (the default, also `0`, `false`, `off`) → the capability is omitted and cross-transport adoption is refused on both the control plane and the agent, so Hot Loading stays WebRTC-only. Anything else warns (`token="hotload-cross-transport-unrecognised"`) and stays off. Read once at agent start. |

---

## Node agent — encoder & GPU

Intel inventory does not require AMD's `mem_info_vram_total` attribute. The agent
uses the DRM card's `lmem_total_bytes` when available, then sums exposed
`device/tile*/physical_vram_size_bytes` values. Without a local-memory figure it
reports **half of host `MemTotal` as an estimated shared-memory capacity**, logged
as `token=intel-shared-memory-capacity`. This supports iGPUs without dedicated
VRAM; it is neither reserved memory nor a measured free-VRAM value. Intel live
used/free VRAM remains unknown. A driver that omits local-memory attributes on a
discrete Intel GPU also takes this estimate; inspect that log when validating
capacity on new hardware. Malformed local-memory data, incomplete tile readings,
or an unavailable host-memory fallback keep detection fail-closed.

Inventory success does not establish encoder support. Intel's default remains
`va`, and explicit encoder settings still win. The runtime must provide a working
Intel VA driver for that path; selecting Vulkan requires hardware/driver support
for Vulkan Video encode. The Vulkan resolver has no automatic OpenH264 fallback.

Read in `node-agent/src/session/mod.rs` (`SessionConfig::from_env`). Apply to every
session the agent runs. Integer knobs use a parser that **ignores junk/≤0 and falls
back to the default** (except `QUASAR_CUDA_DEVICE`, which allows `0`).

**Multi-GPU and the Vulkan path (#268).** For Vulkan the scheduler follows
`QUASAR_RENDER_NODE` / the host's reported render node exactly as it does for VA and
NVENC — there is no GPU-ordinal condition, so a host whose only usable GPU sits at a
non-zero index schedules normally. A host with **two** usable GPUs on the Vulkan path
has not been validated live; only the single-GPU-at-a-non-zero-index case has.

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_ENCODER` | unset → **auto-detect** | Unset or empty → the agent detects the GPU vendor (configured render node's sysfs vendor, then `/dev/nvidia*` device nodes, then a `/dev/dri/renderD*` scan) and defaults **nvidia → `vulkan`, amd → `vulkan`, intel → `va`, no GPU → `openh264`** (nvidia on driver 620.70.06 → `nvenc`, #1783) (logged at startup as `token=encoder-autodetect`). If a `vulkan` default crashes in a GPU's media probe, the GPU [falls back to the vendor's own encoder](#when-the-default-encoder-crashes). Explicit values select the encoder family (codec compatibility exclusions still apply): `va`/`vaapi` → AMD/Intel VA-API HW; `nvenc`/`nvidia` → NVENC HW; `vulkan` → `vulkanh264enc` (zero-copy NV12 `memory:VulkanImage` from `waylanddisplaysrc vulkan=true`); `openh264` → software. Any other non-empty value falls back to `openh264` with a `token=encoder-env-unrecognized` warn. Compose passes the var through unset by default (`docker-compose.yml`; the NVIDIA overlay sets nothing — see [NVIDIA hosts default to Vulkan](#nvidia-hosts-default-to-vulkan)). An explicit `QUASAR_ENCODER=nvenc` in `deploy/.env` (or an admin host override) selects NVENC for eligible codecs; it does not bypass the known RTX 5090 / 595.99.02 AV1 exclusion below. |
| `QUASAR_RENDER_NODE` | `software` | DRM render node for the HW compositor/encode. Recommend the stable `/dev/dri/by-path/pci-<addr>-render` form over a raw `/dev/dri/renderD1xx` — render-node numbering is PCI-enumeration order and can flip across reboots (e.g. after a kernel/driver update reorders GPU probing). The agent canonicalizes a `by-path`/symlink value to its resolved `renderD*` target at load (host-observability), logging `render_node <raw> -> <canonical>`; this is what's reported in `effective_settings` and used to pin the VA encoder. A Vulkan-encode session also picks its encode-src image layout from this node's GPU vendor and logs it once (`token=encode-src-layout`): LINEAR on AMD, the driver's own layout on NVIDIA and Intel. A vendor that cannot be read is treated as AMD, with a warning (`token=encode-src-vendor-unknown`). Leave `software` only for the SW path. |
| `QUASAR_REQUIRE_HW_RENDER` | `1` (require) | #378 W2.3 fail-closed knob. The compositor bus can post a **Warning** — not an Error — when it silently falls back to software rendering (gst-wayland-display's `wolf-renderer-degraded` bus marker (the historical `quasar-renderer-degraded` spelling is still matched), emitted only from its dmabuf-import failure path). Default `1`/unset **fails the session closed** on a *repeat* of that signal (debounced: a single marker only warns + arms a 30s window; a second marker within the window trips the fail-closed path — a one-off transient during compositor warmup does not) instead of streaming a silently software-rendered picture (black, for GL clients). `0`/`false` permits the degraded mode and lets the session keep running. The default is global (not gated on GPU assignment) but is safe as such: the marker is only ever emitted from the dmabuf-import path, which a `render-node=software` session's compositor never takes — a software session simply never has anything to trigger on. |
| `QUASAR_CUDA_DEVICE` | `0` | NVENC GPU index (≥0). Pins the CUDA device for multi-GPU NVENC boxes. |
| `QUASAR_SYNTHETIC_GPU_CAPACITY` | off | **Dev-only.** `1`/`true`/`yes` (case-insensitive); anything else, including unset, is off. When real GPU capacity detection (`/sys/class/drm`) fails to find anything, the off (default) path reports zero GPUs and logs `token="gpu-capacity-unavailable"` — the host is unschedulable for GPU work. With this on, a failed real detection instead fabricates one synthetic `unknown`-vendor GPU (`vram_mb_total: 8192`, `encode_slots_total: 1`) and logs `token="synthetic-gpu-capacity"`, so a GPU-less dev box can still be admitted sessions for pipeline/API testing. Read once at capacity detection (agent startup). |
| `QUASAR_GOP` | `60` | Keyframe interval, in frames **at the 60 fps reference** — the agent scales it to the session's real fps so the keyframe cadence in TIME is constant (`60` ⇒ one keyframe per second at 30/60/120 fps alike; a 120 fps session gets `idr-period=120`). Unscaled frame counts halved the period at 120 fps, and AV1's whole-frame-intra keyframe burst under tight CBR then reads as a 2 Hz micro-glitch. |
| `QUASAR_SLICES` | `8` | H.264 slices per frame — a lost packet damages one strip, not the whole frame. |
| `QUASAR_TARGET_USAGE` | `6` | VA encoder quality/speed: `1`=quality … `7`=speed/lowest-latency. |
| `QUASAR_QUEUE_BUFFERS` | `3` | Encode-path queue depth (latency vs. burst smoothing). |
| `QUASAR_ZEROCOPY` | off | `1`/`true` → full zero-copy VA (compositor emits `memory:DMABuf`, no system-memory hop). **VA encoder only**, and only on a non-deep-trace session (ZC-03). |
| `QUASAR_LATENCY_PROBE` | off | `1`/`true` arms the **host-stage latency probe**: the always-on encode pad probes additionally time each frame across compositor emit → encoder input → encoder output → payloader → the post-`rtpbin` egress seam, and publish per-window p50/p95 as additive `probe_*` keys on `session_metrics` (`probe_capture_to_enc_in_*`, `probe_enc_out_to_send_*`, `probe_pay_to_send_*`, `probe_pts_to_emit_*`, `probe_compositor_frame_interval_p95_ms`, plus the diagnostic counters `probe_send_desyncs` / `probe_pts_unmatched`). Adds **no element and no new pad probe** — the extra work rides callbacks that already fire, ~5 clock reads per frame — and reads buffer/RTP header metadata only, never pixels (#270). Encoder-agnostic (NVENC/Vulkan/VA). A measurement instrument for attributing the T1 latency residual (the write-up, `docs/reports/2026-08-18-overnight-optimisation/t1-drops-latency.md` §2, was deliberately not carried over to the public repository), **not a production setting**: leave it off unless you are running a latency attribution. Design + drafted protocol amendment was at `docs/superpowers/specs/2026-08-18-latency-probe-design.md`, likewise not recoverable. |
| `QUASAR_H264_PROFILE` | `constrained-baseline` | H.264 profile for the agent's probe subcommands; a session's comes from its assignment. Browsers reject AMD's default High profile, hence the constrained-baseline default. Applies only when the session codec is `h264`; ignored for `h265`/`av1`. |
| `QUASAR_CODEC` | unset (h264) | Agent-side force of the session video codec (`h264` \| `h265` \| `av1`), for harness/diagnostic use. In normal operation the codec is chosen server-side (see [Multi-codec](#multi-codec-hevc--av1)) and sent in `session_assign.stream.codec`; this env only forces the agent when set. `h265`/`av1` require the host's active encoder path to provide the element **and** payloader. |
| `QUASAR_VULKAN_H264` | **on** | **Vulkan encoder only.** Set `0`/`false`/`off` to stop producing H.264 with `vulkanh264enc` on this host; same parsing as the other two knobs. H.264 is the guaranteed codec floor, so disabling it only ever moves H.264 to the vendor HW encoder (`nvcudah264enc`/`vah264enc`). On a host with no vendor H.264 encoder to borrow, the agent logs an **error** and keeps H.264 on `vulkanh264enc` anyway — a host with no H.264 cannot serve any client. |
| `QUASAR_VULKAN_HEVC` | **on** | **Vulkan encoder only.** Set `0`/`false`/`off` to stop producing H.265 with `vulkanh265enc` on this host. Unset (the default), empty, `1`, `true` or `on` all mean enabled; any other value is ignored with a warning and the codec stays enabled. Enabled is what makes a `vulkan`-encoder host report `h265` in its codec set, and it also **sets the compositor's Vulkan encode-src `ring-depth` to 2** (node-agent, no operator action). At the old pin a ring of 4 showed 1-in-4 black H.265 frames on the RTX 5090 and a ring of 2 showed none (lab host, 2026-07-25). Since the #1081 rebuild, 2 is only the starting depth: the compositor grows a ring whose slots are all held downstream, up to 12, and upstream #88 attributes the same 1-in-4 black frame to a repeated dmabuf import, which it now avoids. Whether the pin still matters is open until #1083 measures it. The setting covers every Vulkan session on the host while HEVC is enabled; disabling HEVC removes it. A non-empty `QUASAR_VULKAN_RING` overrides the depth (clamped to `1`..`4`; the compositor raises `1` to 2), e.g. `QUASAR_VULKAN_RING=4` for A/B; on an owned install set it with the recovery actor's `reconfigure`, which takes only `QUASAR_*` names. The older `WOLF_VULKAN_RING` is still read when `QUASAR_VULKAN_RING` is unset. Disabling H.265 here does not necessarily remove h265 from the host: see the fallback table below. |
| `QUASAR_VULKAN_AV1` | **on** | **Vulkan encoder only.** Set `0`/`false`/`off` to stop producing AV1 with `vulkanav1enc` on this host; same parsing as the other two knobs. Enabled needs a build carrying the vendored `vulkanav1enc.patch`; on an unpatched image the element is simply absent from the registry and AV1 resolves to the vendor-HW fallback (`nvcudaav1enc`/`vaav1enc`) exactly as a disabled knob would, provided a compatible vendor encoder exists. **Exception:** RTX 5090 (PCI `10de:2b85`) with NVIDIA **595.99.02** excludes AV1 before either Vulkan or NVENC selection because Vulkan output is corrupt and NVENC AV1 has a separate teardown fault. Setting this knob to `0` cannot bypass the exclusion. The existing profile/client intersection negotiates HEVC or H.264; an AV1-only request with no eligible alternative is refused. The readiness card explains the exclusion. **610.57.04** is validated on this GPU, not a universal minimum; untested versions are not automatically excluded or certified. Recreate the agent after a driver update so codec discovery and injected libraries refresh. AV1 needs **no** ring pin: proven live on the RTX 5090, 2026-08-21, zero black frames at the stock `RING=4`, so this knob does not change `WOLF_VULKAN_RING`. |
| `QUASAR_PYROWAVE_CPU_INPUT` | off | **PyroWave sessions on the Vulkan encode path.** `1`/`true` makes `pyrowaveenc` take the compositor's frames through system memory (download, CPU convert to I420) instead of encoding the compositor's BT.709 NV12 Vulkan images on their own device with no copy (#1104). An escape hatch if a driver mishandles the shared-device path, and an A/B for its cost. Each PyroWave session logs which path it took (`PyroWave pipeline started`, `zero_copy=`) and, every 10 s, its admission-to-encoded times (`pyrowave-encode-stats`). |
| `QUASAR_INTEL_VULKAN_VIDEO` | **on** | **Intel hosts only; inert on AMD/NVIDIA.** Mesa's Intel Vulkan driver (ANV) hides the entire Vulkan Video extension family behind an opt-in instance debug flag, and with it unset the physical device does not advertise `VK_KHR_video_queue` at all. Every other video extension declares that one as a dependency, so GStreamer's device open logs `Could not enable extension VK_KHR_video_queue` and then registers **no** vulkan video element — while `vulkansink` still appears, because the device itself opened fine. The observable symptom is a host whose codec probe reports an empty set and whose `encoder_codecs` readiness check fails with "has a GPU but the encoder advertises NO codecs" (#126). The image therefore ships `ANV_DEBUG=video-encode` baked in, so a `docker exec … gst-inspect-1.0 vulkanh264enc` sees what the agent sees, and the agent reconciles that variable against this knob before `gstreamer::init` — adding the flag if an older image or a compose override left it out, merging with any other `ANV_DEBUG` flags rather than replacing them, and removing the video flags entirely when this knob is off. Only the encode bit is set: Mesa's `KHR_video_queue` needs just one of the two, and Quasar never decodes on the host. Set this knob to `0`/`false`/`off` to turn Vulkan Video back off; unset, empty, `1`, `true` or `on` all mean enabled, and any other value is ignored with a warning and stays enabled. Three things to know before relying on it. **It only matters when the host's encoder is `vulkan`** — Intel's vendor default is VA (see `QUASAR_ENCODER`), and the codec probe is encoder-specific, so on a default Intel host this changes nothing observable. Mesa ships the flag off by default and does not treat ANV Vulkan Video as validated, so this is an opt-in path rather than a supported one. And which Intel parts actually expose a usable encode queue is **not established**: in the pinned Mesa the encode extensions are gated on this flag and on the driver being built with the H.264/H.265 encode codecs, not on a platform generation, and nobody on the project has Intel hardware. Gen12 integrated graphics is the expected target; DG2/Arc is untested, and a host that turns out to have no encode queue still needs VA-API (or software encode) for that. |
| `QUASAR_VULKAN_MAX_SESSIONS` | `2` | Default `2` — the lab-host rung-3 soak (2026-07-25) proved 2 concurrent Vulkan sessions healthy under a twice-repeated per-session kill test (session B held a flat 60fps through session A's kill, no restart): kill-test-validated per-session isolation, not just a happy-path run. Rung 4 (N=4) probed all-healthy (60fps, encode p95 <8ms, ~710MiB VRAM/session) but that was a probe, not a soak — a deeper soak gates raising the default above 2 (see §2d/§4 of `docs/design/plans/2026-07-25-vulkan-multisession-spec.md`, which was deliberately not carried over to the public repository). **Vulkan encoder only.** Sets the advertised `encode_slots_total` — the concurrent Vulkan-encode session ceiling the scheduler admits against — for the GPU the agent's configured render node (`QUASAR_RENDER_NODE`) resolves to, in place of that GPU's per-vendor stub. On a multi-GPU vulkan host, GPUs that don't match the configured render node keep their vendor stub (not the override) — a display-only iGPU sitting alongside a discrete vulkan GPU no longer advertises vulkan capacity it can't serve. If the configured render node can't be resolved to any detected GPU, the override falls back to applying to every GPU (fail-open — a vulkan host must never advertise zero vulkan capacity). Read once at capacity detection (agent startup), not per session. Bounded above by the driver's real cap (the NVENC consumer session cap, currently 8; the RTX 5090 has 3 encode engines). Set it higher than the driver cap and the driver, not Quasar, rejects the surplus session's encoder creation — so keep it at or below the measured ceiling. A non-Vulkan host ignores this knob (keeps the vendor stub). Unset, non-numeric, or non-positive values fall back to the default `2` with a warn log. |
| `QUASAR_VULKAN_RING` | unset | **Vulkan encoder only.** Overrides the compositor's Vulkan encode-src `ring-depth` (clamped to `1`..`4`; the compositor raises `1` to 2). Unset or empty keeps the agent's choice: 2 while H.265 is enabled (see `QUASAR_VULKAN_HEVC`), otherwise the compositor default. An agent variable, so an owned install sets it with the recovery actor's `reconfigure`. The older `WOLF_VULKAN_RING` is still read when this is unset, empty or not a number; a value that is not a number is ignored with a warning (`token=vulkan-ring-depth-unparsed`). |
| `QUASAR_NVENC_MAX_SESSIONS` | unset (vendor stub `3`) | **#489 interim mitigation knob.** When set to a positive integer, caps the advertised `encode_slots_total` on every **NVIDIA** GPU (the admission ceiling the scheduler enforces), replacing the `nvidia:3` vendor stub. The NVIDIA 610-branch driver (610.57.04 **and** 610.43.02, both live-refuted on the devbox 2026-08-11) has a use-after-free in `libnvcuvid` that SIGSEGVs the **whole node-agent** — killing every session on the host — whenever one session's NVENC teardown overlaps another live or starting NVENC session. **Set `1` on multi-session NVENC hosts to make that overlap unschedulable** (single-session hosts are unaffected by the bug): trades host capacity for eliminating the host-wide blast radius. Applies to NVIDIA GPUs regardless of `QUASAR_ENCODER` (NVENC also serves the per-session AV1 fallback on vulkan hosts). Unset, non-numeric, or non-positive values are ignored with a warn log (the vendor stub stands — never a silent zero capacity). Read once at capacity detection (agent startup). Remove the cap once a fixed driver ships. |
| `QUASAR_NVENC_DEFER_TEARDOWN` | `1` (on) | **#489 mitigation, on by default on NVENC hosts.** At session end the encode pipeline is *parked* (kept alive, no state transition, so no NVENC destroy call is made) instead of set to NULL; the real destroy happens once the host holds **zero** live encode leases, serialized so no session can open an encoder mid-drain. Rationale: #489's trigger is destroy-while-another-encoder-is-live (an NVIDIA driver use-after-free in `libnvcuvid`, confirmed on 595.91.07, 610.43.02 and 610.57.04), which otherwise SIGSEGVs the node-agent and loses **every** session on the host. Live result on the devbox (RTX 5090, 610.57.04, 2026-08-12): the overlap repro crashed 2/2 with it off and was clean 10/10 with it on, both sessions streaming green. **Cost:** a parked pipeline holds its NVENC session and ~190 MiB VRAM until the host next goes idle, and the parked list is bounded only by how many sessions end while another is live, so a host under continuous churn accumulates them (5 back-to-back sessions parked 5 pipelines, +959 MiB, draining only at the end; VRAM returned exactly, no leak). The live free-VRAM admission veto (`QUASAR_VRAM_MIN_FREE_MB`, #383) is what stops that becoming unbounded: a creeping host refuses new launches rather than failing. Set `0` to opt out and accept the crash risk. NVENC only; VA/software ignore it, and whether NVIDIA's Vulkan video encode shares the same defect is untested as of 2026-08-12. |
| `QUASAR_NVENC_SOFT_RETARGET` | `0` (off) | **NVENC ABR soft retargets (#1805, opt-in until lab A/B confirms no overshoot regression).** On GStreamer 1.28.8 `nvcodec`, writing `vbv-buffer-size` triggers `RECONFIGURE_FULL` (encoder drain + new session + forced IDR) across H.264, H.265 and AV1, whereas writing `bitrate` alone takes `NvEncReconfigureEncoder` with no IDR. Off (the default, also `false`, `off` or empty) → keep writing both `bitrate` and 1-frame `vbv-buffer-size` on every retarget (today's behaviour). `1`, `true` or `on` → leave `vbv-buffer-size` untouched while it remains inside `[cpb, 2 × cpb]` (where `cpb = bitrate_kbps / fps`, capping worst-case burst at 2 frames = 33.3 ms at 60 fps / 16.7 ms at 120 fps and never under-sizing below 1 frame on ramp-up), and re-center it to `1.4 × cpb` only when it leaves that band. Anything else warns (`token="nvenc-soft-retarget-unrecognised"`) and stays off. Read once at agent start; NVENC only (VA and Vulkan ignore it), including a Vulkan host's per-session `nvcuda*` fallback encoder, which runs as NVENC. On an owned install set it with `quasar-recovery reconfigure`. |
| `QUASAR_CUDA_CONTEXT_SHARED` | on (process-global sharing) | **#489 experiment knob.** `0`/`false`/`no` hands every session its **own** `GstCudaContext` instead of the process-global one every session shares by default — still one per session, so a session's own source and encode pipelines keep sharing it (the ZC-02 cross-interpipe CUDAMemory contract is intact); only the sharing *between different sessions* goes away. Exists to test whether the `libnvcuvid` use-after-free that kills the agent when one session's NVENC encoder is destroyed while another is live (#489) is scoped to the shared CUDA context. Costs ~70ms of extra session start and a second context's VRAM. Any other value keeps the default (shared). |
| `QUASAR_FEC_MODE` | unset (derived) | Send-side ULPFEC/RED operating mode: `off` \| `fixed` \| `auto`. Unset/empty is **derived from `QUASAR_FEC_PERCENTAGE`** for back-compat (`0` ⇒ `off`, `>0` ⇒ `fixed`), so existing deployments are unchanged. `off` → no FEC (transceiver untouched, no `red`/`ulpfec` lines). `fixed` → static `ulp-red` at `QUASAR_FEC_PERCENTAGE`% for the whole session (today's behaviour). `auto` → negotiate `ulp-red` at **0%** up front (no SDP renegotiation later) and **ramp `fec-percentage` 0→N→0 mid-session** on an agent-local loss signal: zero overhead on clean links, proactive repair on lossy ones. The armed level `N` = `QUASAR_FEC_PERCENTAGE` if set (`>0`), else `20`. An unrecognised value warns and falls back to the derived mode. Node-agent-only; no wire/protocol change. |
| `QUASAR_FEC_PERCENTAGE` | `0` (off) | The ULPFEC/RED redundancy percentage (`0`-`100`). Its meaning depends on `QUASAR_FEC_MODE`: in **`fixed`** it is the static per-session redundancy; in **`auto`** it is the *armed* level (default `20` when unset); with `QUASAR_FEC_MODE` unset it also selects the mode (`0` ⇒ off, `>0` ⇒ fixed). Enabling `ulp-red` proactively repairs burst packet loss on lossy client links (WiFi) without waiting on a NACK/RTX round-trip or the next keyframe. **Bandwidth overhead**: redundancy adds roughly `percentage`% to the video bitrate on the wire *while armed* — GCC/ABR sees the *total* (FEC + media) when estimating available bandwidth, so a high percentage eats into the ABR headroom (in `auto` the overhead is only paid during loss). Out-of-range (>100) or unparseable values warn and fall back to `0`. Recommended: `20` for lossy WiFi clients. |
| `QUASAR_RTP_MTU` | `1200` | The largest RTP packet the agent sends over WebRTC, in bytes, **RTP header and header extensions included, before SRTP, UDP and IP** (each packet then grows by 10-16 bytes of SRTP, 8 of UDP and 20 or 40 of IP). The default fits a 1280-byte path (VPN, mobile and IPv6 tunnels drop anything larger: black video with sound). Applies to the video and audio payloaders; the agent subtracts 48 bytes from it for what the send path adds after the payloader (the TWCC and abs-capture-time extensions, RTX and RED/ULPFEC), so every packet stays within it. Raise it toward `1436` (which fills a 1500-byte IPv6 path) only if every client path carries 1500-byte packets. A lower value sends more packets for the same bitrate: about 1.2x the old 1400-byte default's at `1200`, 1.6x at the `900` floor. Measured on an RTX 5090 host at 4K 120 fps AV1, about 15.7 Mbps, one run each: 1,594 to 1,907 UDP packets/s, agent CPU 18.2% to 22.7% of one core. More packets per keyframe burst take more of the UDP send buffer, so keep `net.core.wmem_default` as `deploy/host-tuning.md` sets it. Accepted `900`-`1436`; anything else warns (`knob-invalid-rtp-mtu`) and uses `1200`. Does not apply to the WebTransport path, whose datagrams are capped at 1200 bytes by its own contract. |
| `QUASAR_RTP_MTU_SHRINK` | on | Shrinks `QUASAR_RTP_MTU` mid-session when the client's path drops full-size video packets, as a VPN or tunnel that comes up mid-session does. The trigger is the client's NACKs. A packet counts as lost to the path only when it is NACKed a third time, meaning its retransmissions were lost too: a keyframe burst that overflows a queue or a policer loses packets but not their retransmissions, and does not count. The shape it looks for is a path MTU's: in two one-second windows in a row (for up to 3 s, windows with too little traffic to judge neither count nor break the run), at least 80% of the packets within 100 bytes of the current size are NACKed and at least a tenth are lost to the path, while packets under 900 bytes are NACKed at most a quarter as often; every step after the first also needs at most 5% of those small packets NACKed. A shaper or policer with a shallow bucket loses large packets more often than small ones but passes many of them, so it does not shrink, and one severe enough to pass costs at most one step. Known limit: on a link that loses more than about 5% of small packets the shrinker stops after one step, so a path that needs 1000 bytes or less may stay black; set `QUASAR_RTP_MTU=900` for it. Sizes in between count for neither, so a hop far under a raised size still shrinks it. Each step takes 100 bytes off (1200 to 1100 to 1000 to 900), at least 3 s apart, never below 900 and never back up during the session; a keyframe follows each step. A path that loses packets of every size never shrinks. Each step logs a warning, `token="rtp-mtu-shrunk"`, with the sizes and the NACK counts that decided it. The smaller size carries over when another browser or device takes the session over. `0`/`false` turns it off. WebRTC only. |
| `QUASAR_ICE_INTERFACES` | unset (default exclusions) | Which host network interfaces WebRTC gathers ICE candidates on (#1199). A comma-separated list of interface-name globs (`*` and `?`); an agent variable, so `reconfigure` sets it on an owned install. **Unset or empty:** every interface except loopback, link-local addresses (`169.254.0.0/16`, `fe80::/10`) and interfaces we can identify as container or VM plumbing: names starting `docker`, `veth`, `virbr`, `vnet`, `cni`, `flannel`, `cali`, `podman`, `lxcbr` or `lxdbr`, and Docker's generated bridges (`br-` plus 12 lowercase hex digits). A name a user might have chosen, such as `br0`, `br-lan` or `br-media`, is kept, and an interface that carries a default route is never excluded by name. Interfaces that are down or have no carrier are skipped. **Set:** only matching interfaces gather (the name rule is replaced, so `*` lets every name through and `docker0` lets that bridge in); loopback and link-local addresses are still skipped. The agent hands libnice the kept addresses before it gathers (GStreamer `add-local-ip-address`), so excluded interfaces cost no candidates, no UDP/TCP sockets and no signaling frames; STUN, TURN and mDNS are unaffected. A host with about 150 addresses used to send about 880 candidates per session. If the filter would leave no address (a typo, a host with only a bridge), the agent gathers on every address, as before, and warns `ice-interfaces-fallback`. Each video connection (a session's first, and again after a takeover or restream) logs one `ice-interfaces` line with the kept and excluded interface names and address counts. Applies to WebRTC only. |
| `QUASAR_FEC_ARM_LOSS_PCT` | `0.5` | **`auto` mode only.** Per-window packet-loss percentage at/above which a window counts toward arming. Loss is measured agent-locally from the video `webrtcbin` `get-stats` (`remote-inbound-rtp.packets-lost` / `outbound-rtp.packets-sent`) once per evaluation window. |
| `QUASAR_FEC_WINDOW_S` | `5` | **`auto` mode only.** Loss-evaluation window length (seconds) — the controller's poll cadence. |
| `QUASAR_FEC_ARM_WINDOWS` | `2` | **`auto` mode only.** Consecutive over-threshold windows required to arm (default `2` × `5` s ≈ 10 s of loss). On arming, `fec-percentage` jumps to the armed level in one step (burst loss is the target). |
| `QUASAR_FEC_DISARM_WINDOWS` | `6` | **`auto` mode only.** Consecutive clean windows (loss `< 0.1%`) required to disarm back to `0%` (default `6` × `5` s ≈ 30 s clean). |
| `QUASAR_FEC_MAX_FLAPS` | `4` | **`auto` mode only.** After this many arm events in one session the controller **latches armed** (a link that keeps cycling is lossy; stop oscillating). |
| `QUASAR_INTRA_REFRESH` | `0` (off) | **Vulkan encoder only** (`QUASAR_ENCODER=vulkan`), and only on a **patched image** carrying `deploy/patches/vulkan/vkh264enc-intra-refresh.patch` (#227 A1) — `vulkanh264enc` has no `intra-refresh` property on stock GStreamer. `1`/`true` → enable rolling intra refresh (replaces the periodic full-IDR spike with a rolling wave of intra-coded macroblocks, bounding loss-recovery time to one refresh cycle instead of the next IDR). On an unpatched build the property is absent — the agent warns and no-ops rather than failing the session, same as `QUASAR_SLICES` on stock builds. **Recommended with `QUASAR_SLICES` > 1**: in the driver-preferred per-picture-partition mode the refresh cycle length equals the effective slice count — which is itself clamped to the macroblock-row count and the driver's `maxIntraRefreshCycleDuration`, so the cycle always matches the slices actually coded — so `QUASAR_SLICES=1` degenerates to refreshing the whole frame every frame (no bandwidth win) — the agent warns clearly when this combination is used. Default off ⇒ byte-identical output to today. |
| `QUASAR_INTRA_REFRESH_PERIOD` | `0` (continuous) | **Recommended: `60`** (validated 2026-07-22 — a 1 s wave matched continuous mode's loss recovery — zero hitch windows across clean/steady-loss/burst — while intra-coding a fraction of the data; continuous showed no measurable benefit over it; the experiment write-up, `docs/reports/ir-period-experiment-2026-07-22.html`, was deliberately not carried over to the public repository).  `vulkanh264enc`'s `intra-refresh-period` in frames — frames between the start of one refresh cycle and the next. `0` runs back-to-back cycles continuously. Ignored unless `QUASAR_INTRA_REFRESH=1`. Same Vulkan-only, patched-image-only scope as `QUASAR_INTRA_REFRESH`. |
| `QUASAR_NON_REF_P` | `0` (off) | H.264 on the **Vulkan** encoder (needs `deploy/patches/vulkan/vkh264enc-non-ref-p.patch`) (#1322). NVENC's `nonref-p` is set too, but the RTX 5090 driver (615.78.08) ignores it and codes every P as a reference, so on that driver the knob has no effect (measured in the 0.6.4 lab). `1`/`true` → every second P frame is a non-reference picture (`nal_ref_idc` 0). The WebTransport sender flags such a unit `discardable` and drops it before it takes a `frame_seq`, so the client never asks for a keyframe for it, when the video it holds has waited over two frame intervals past the time the pacer needs to drain it. The rule is the same under `QUASAR_WT_CAPACITY=legacy` and `v2`, but video is held only on a stalled path or while paced (`v2`, or `legacy` while its estimate is the link's queue), so on a clean link nothing is dropped. **Safety relies on the encoder's `nal_ref_idc` being honest:** the sender trusts it to decide a frame is not referenced. Costs some compression (a P can code from two frames back; measure before enabling). Ignored with a warning for H.265/AV1 and when `QUASAR_INTRA_REFRESH` is on; on an encoder with neither a `non-ref-p` nor a `nonref-p` property the agent warns (`knob-non-ref-p-absent`) and streams as before. Off ⇒ output byte-identical to today. |

### Steam preparation (#145; upcoming release)

The Steam source setting **Prepare Steam for faster first launch** controls
background preparation and use of prepared homes together. It defaults to enabled
on supported deployments. It does not change Steam discovery, source enablement,
or permission to launch. Only explicitly supported Steam images are eligible;
HOME/WorkingDir metadata alone does not make another image eligible.

Effective production and consumption each require the Steam source policy and
that host's respective permission below. An absent host flag defaults to enabled;
an explicitly disabled host flag remains disabled across upgrade. Turning the
source setting off wins over both permissions, cancels preparation safely, and
prevents seeding new homes. Existing homes, running user sessions and published
templates are preserved. Re-enable to reconcile missing or stale templates on
already-installed images; no new download is required.

Preparation runs in the background after installation or adoption changes and
yields to user sessions. A missing, failed or disabled template never prevents a
normal Steam launch. New users receive independent writable copies of sanitized
prepared files; existing non-empty homes are not overwritten. Image details report
preparation separately from image download readiness. Older agents that cannot
apply/report the policy need upgrading; the desired switch alone is not evidence
that preparation is active on a host.

Clone mode remains `auto`: the agent probes the actual template/home mount paths,
uses reflinks when supported, and otherwise makes a full copy with the reason
reported. A share layer may lack reflinks even when its underlying native pool
supports them. Choose an appropriate native filesystem bind during deployment if
reflinks are wanted; Quasar does not relocate data or rewrite host mounts.
Changing the configured roots causes capability detection to be refreshed.

The settings below remain advanced per-host controls.


| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_HOME_TEMPLATES` | enabled when absent | **Consumption permission.** An explicit `0`/`false` disables seeding prepared Steam homes on this host. Enabling this permission cannot override a disabled Steam source preparation policy or make an unsupported image eligible. Existing non-empty homes are always preserved. |
| `QUASAR_TEMPLATE_ROOT` | (default: `{QUASAR_HOME_ROOT}/../templates`) | Host directory that holds built templates, indexed by image ID. Must be an absolute path, a sibling of (never inside) `QUASAR_HOME_ROOT` — Michael's operator constraint enforced at startup. Leave unset to use the default sibling path; set it to a custom location when templates live on a separate mount (e.g., `/mnt/ssd/quasar-templates`). Unset or an empty string defaults to `{QUASAR_HOME_ROOT}/../templates` (so if `QUASAR_HOME_ROOT=/var/lib/quasar/homes`, templates default to `/var/lib/quasar/templates`). An invalid path (not absolute, or inside `QUASAR_HOME_ROOT`) logs ERROR and the feature becomes unavailable — templates are disabled for this host, `GET /v1/agent/template/config` shows the misconfiguration, and every session homes cold. |
| `QUASAR_COMPAT_TOOLS_ROOT` | `/var/lib/quasar/compat-tools` | Host directory where the agent installs GE-Proton releases an admin enabled (#1071): `tools/<name>` is mounted read-only into Steam sessions, `staging/` holds a download while it is checked, `record.json` is the install record. Must be bind-mounted into the agent at the same path (`deploy/docker-compose.yml`; an owned install binds it beside `QUASAR_TEMPLATE_ROOT` from node-agent recipe revision 5) and must not be inside `QUASAR_HOME_ROOT`, `QUASAR_TEMPLATE_ROOT` or a `QUASAR_APP_MOUNT_ALLOW` root. When it is missing or not a bind mount the agent logs `token="compat-tools-unavailable"` and does not advertise compatibility tools, so it is given no install and no GE tool. An install needs the asset size + 4 GiB + the admin's disk reserve free here. |
| `QUASAR_TEMPLATE_ALLOW_CROSSFS` | `0` (off) | **Escape hatch for the split-namespace guard.** When the template root and `QUASAR_HOME_ROOT` are on different filesystems, the agent logs a WARN at startup and **refuses warm-up builds** (`failed`, with the reason in the jobs viewer). Seeding is unaffected — it degrades to the tier-2 full copy. The refusal exists because on a containerized agent a cross-filesystem template root almost always means the template directory is *not bind-mounted*: the build writes gigabytes into the container overlay, invisible on the host and discarded by the next redeploy, and it can never be reflink-cloned. `1`/`true` builds anyway — for the one legitimate case, an operator who deliberately put the template root on a separate *bind-mounted* mount and accepts the slower copy. The real fix is almost always the bind mount in `deploy/docker-compose.yml`. |
| `QUASAR_TEMPLATE_CLONE_MODE` | `auto` | How to seed a managed home from a template: `auto` (probe reflink support; use reflink if available, else copy), `reflink` (require reflink, fail open to cold boot if unsupported), `copy` (always full-copy, no probe), or `off` (cloning disabled, use cold boot). Recommend `auto` for most deployments. A reflink shares data blocks until a home changes; a full copy takes time and space proportional to the prepared files. `off` is the fallback when the root is misconfigured or unavailable. |
| `QUASAR_TEMPLATE_WARMUP` | enabled when absent | **Production permission.** An explicit `0`/`false` disables background template preparation on this host while permitting separately enabled consumption of existing templates. Enabling this permission cannot override a disabled Steam source preparation policy or make an unsupported image eligible. |
| `QUASAR_TEMPLATE_SETTLE_SECS` | `60` | Settle time (seconds) after the app reaches "presented" state and before the home is snapshotted for the template. The agent additionally requires write quiescence (no mtime change for 10 seconds) before snapshotting to ensure any pending writes are flushed. This allows background processes to finish housekeeping after the app is visible. Unset or non-numeric falls back to `60`. |
| `QUASAR_TEMPLATE_WARMUP_TIMEOUT_SECS` | `600` | Per-template build timeout (seconds). If a warm-up run exceeds this the job reports failed with a timeout message. Must exceed the expected build time for the largest game home on the host. The control plane's `QUASAR_JOBS_CLAIM_TIMEOUT_SECS` default (3600) has 6× headroom over this. Unset or non-numeric falls back to `600`. |
| `QUASAR_TEMPLATE_MIN_FREE_BYTES` | `20971520000` (20 GiB) | Free disk space required under `QUASAR_TEMPLATE_ROOT` before a warm-up build is permitted. If the filesystem has less free space a warm-up run defers with the reason. Allows the operator to reserve space for other workloads. Any bytes value; unset/non-numeric falls back to 20 GiB. |

### Throwaway-home GC (#500, node-agent)

Every qses/bench/harness run mints an ephemeral identity (username
`agent-<8hex>-<8hex>`, `internal/auth.MintEphemeral`), and each managed-home
session materialises `{QUASAR_HOME_ROOT}/{username}/{app}/`. The #175 reaper only
removes homes the control plane still tracks, so anything that fell out of that
chain stayed on disk forever — 213 homes / ~10 GB and a 97 % root filesystem on
the devbox. This sweep is the floor underneath it: it runs on the node-agent at
startup and every 24 h thereafter, and deletes only directories that are (a)
named exactly like an ephemeral user, (b) not mounted by any live container, and
(c) idle longer than the retention window. A real account's home is never a
candidate, and `templates` is never touched.

These are **process-level env knobs, not hostcfg/Host Settings knobs**: the
catalog delivers a knob as a per-connection `config_update` overlay, and this
sweep runs before (and independently of) any control-plane connection — a
catalog entry here would silently do nothing. Set them in `deploy/.env`; an
agent restart applies them.

One-shot run (an operator reclaiming disk now, or previewing what would go):
`make homes-gc HOST=<host> ARGS='--dry-run'`.

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_HOMES_GC` | `1` (**on**) | Master switch for the throwaway-home sweep. On by default because the failure mode it prevents is a full disk, and the selection rule is conservative enough to be safe unattended: the name must match `agent-` + 8 hex + `-` + 8 hex exactly, nothing may have it mounted, and it must be past `QUASAR_HOMES_GC_RETENTION_HOURS`. `0`/`false` disables it entirely. Inert anyway when `QUASAR_HOME_ROOT` is unset (no local-driver root — nothing on disk to sweep; the docker-volume driver this used to also cover was hard-removed, #473, 2026-08-25). **Caveat:** a *registered* account deliberately named `agent-<8hex>-<8hex>` would match the pattern; nothing prevents that username today, so do not create one. |
| `QUASAR_HOMES_GC_RETENTION_HOURS` | `72` | How long a throwaway home must be idle before it is collectable. Age is the newest mtime in the home's top two levels (the home dir alone only changes when an app subdir appears/disappears, so a long-lived session inside `{home}/{app}/` would otherwise look untouched). Raise it to keep a weekend's bench artifacts; lower it on a small disk with a nightly harness. Non-numeric falls back to `72`. |
| `QUASAR_HOMES_GC_DRY_RUN` | `0` (off) | `1`/`true` logs one `WOULD delete …` line per home (with size and idle hours) and the sweep summary, and removes nothing. Use it for the first rollout on a host with unusual homes. |

Every deletion logs one line with the path, reclaimed size and idle age, and each
sweep ends with a summary line (`scanned / candidates / deleted / live /
too-young / purged / errors`). Removal is rename-then-`rm` inside the home root
(`.gc-trash-*`), so an interrupted removal leaves an inert name the next sweep
purges rather than a half-emptied home the provisioner would treat as warm. A
home root that is not absolute, is a system directory, or is fewer than two
components deep is refused outright.

### Image build (`image_build` agent-api, node-agent)

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_IMAGE_SOURCE_HOSTS` | `codeload.github.com,github.com` | Comma-separated, whitespace-trimmed, lowercased host allowlist a template-build `context_url` may point at (`protocol/agent-api.md` `image_build` SSRF containment — the node-agent-side twin of the control-plane's `QUASAR_IMAGE_REGISTRY_HOSTS` above; the two are easy to confuse but gate different things — this one gates where the agent downloads a build **context tarball** from, that one gates registry/artwork hosts). Empty entries are dropped. An empty value means the default list, not an empty one. Alongside the allowlist, the download is capped at 512 MiB compressed (`MAX_CONTEXT_BYTES`), 2 GiB declared-uncompressed (`MAX_EXTRACTED_BYTES`, a decompression-bomb guard), and 100,000 tar entries (`MAX_ENTRIES`, an inode-exhaustion guard) — all compiled-in, not configurable. |

> See `CLAUDE.md` for the hard-won encoder gotchas (VA stale-registry rescan,
> `softpipe` hiding the VA encoder, NVENC preset GUIDs on Blackwell, etc.).

### `QUASAR_ENCODER=vulkan`

`vulkanh264enc` comes from the patched GStreamer 1.28.10 in `deploy/Dockerfile.vulkan`
(Fedora 43, carrying `deploy/patches/vulkan/vkh264enc-rc-fix.patch` for a post-PLAYING
rate-control rearm bug upstream hasn't fixed). Since W0 (#367) **every** image lineage
— `runtime` (`quasar-node-agent`) and `dev` — is built from that one Dockerfile and
shares the patched `/opt/gst`, so there is no separate "Vulkan image" to install. The
`quasar-nv` image is retired (#545): the universal `quasar-node-agent` serves every
vendor. The hostcfg catalog's `encoder` enum accepts `"vulkan"` (`control-plane/internal/hostcfg/catalog.go`), so it is also selectable
per-host from the admin Settings page.

#### NVIDIA hosts default to Vulkan

With `QUASAR_ENCODER` unset the agent's vendor auto-detect picks `vulkan` on
NVIDIA hosts itself (neither compose file sets a value; the base file passes any
operator override through). Rationale: the #489 NVENC teardown
use-after-free lives in the NVIDIA driver's `libnvcuvid` and spans both the 595 and
610 branches (no driver pin escapes it), while the Vulkan encode path is immune
(8/8 clean against same-day NVENC controls). Defaulting to Vulkan moves the normal
streaming path off the affected library entirely.

What this means in practice:

- **H.264 (the default codec) encodes with `vulkanh264enc`.** Profiles ship
  h264-only, so this is what a stock deployment does.
- **All three codecs run on the Vulkan encoder by default** (2026-08-22).
  `QUASAR_VULKAN_H264`, `QUASAR_VULKAN_HEVC` and `QUASAR_VULKAN_AV1` are all ON
  unless an operator sets one to `0`/`false`/`off`; the env vars exist only to
  deliberately disable a codec. A `vulkan`-encoder host therefore advertises
  `h264`, `h265` and `av1` as long as the elements and RTP payloaders are present.
- **Disabling a codec moves it to the vendor HW encoder, it does not delete it.**
  `pipeline::effective_encoder` borrows `nvcuda<codec>enc` (NVIDIA) or
  `va<codec>enc` (AMD/Intel) per session, and the codec stays in the host's
  advertised set. Only when no vendor element exists does the codec drop out of
  the set. The same fallback covers a Vulkan element that is missing from the
  image — e.g. `vulkanav1enc` needs the vendored `vulkanav1enc.patch`, and an
  unpatched build silently uses `nvcudaav1enc` instead of failing the session.
- **Except on NVIDIA driver 620.70.06, where the automatic default is `nvenc`
  (#1783).** Every Vulkan video encoder corrupts memory on that driver and aborts at
  encoder teardown, so the agent's media probe crashes and blocks the GPU. The
  exclusion is that exact version only; the readiness check
  `nvidia_vulkan_encode_compatibility` warns while it applies, and the agent logs
  `token=encoder-vulkan-driver-excluded`. An explicit `vulkan` (in `QUASAR_ENCODER`
  or an admin host override) is never replaced: on that driver it still fails the
  media probe. The admin console's **Automatic choice** encoder setting honours the
  same exclusion and resolves NVIDIA to `nvenc` on this driver (#1793). A host that
  already applied the automatic choice keeps what it applied: when a driver change makes
  the choice resolve differently, the hardware settings return to pending and wait for a
  new idle approval (#1801). The media probe must pass on the applied settings for that:
  if they cannot start on the changed hardware, nothing is offered and readiness says why.
  The readiness check warns when an NVIDIA render node is visible to the agent, so a
  host found only through `/dev/nvidia*` gets the NVENC default without the warning.
  615.78.08 streamed on Vulkan; recreate the agent after a driver change.
- **`QUASAR_NVENC_DEFER_TEARDOWN` keys on the session's *effective* encoder**, so
  a session that fell back to NVENC keeps the #489 protection.
- **The NVENC fallback needs NVRTC, fetched at run time.** `quasar-node-agent` is
  CUDA-built; the one library it lacks, `libnvrtc`, is provisioned by
  `node-agent/src/cuda_runtime.rs` into the driver volume (see `QUASAR_CUDA_RUNTIME`).
  Without it the `cuda*` elements are absent, the NVENC fallback is unavailable, and
  Vulkan encode is unaffected, except on driver 620.70.06, where the default is
  NVENC (#1783): there NVRTC is required, and a host that cannot fetch it fails its
  media probe.
- **H.264 is the floor and cannot be removed.** Disabling it on a host with no
  vendor H.264 encoder logs an error and keeps `vulkanh264enc`.
- **Opting back into NVENC** is `QUASAR_ENCODER=nvenc` in `deploy/.env`, or an admin
  host override (`PATCH /v1/admin/hosts/{id}/settings`,
  `{"overrides":{"encoder":"nvenc"},"restart_confirm":true}`). Both still work
  unchanged; `QUASAR_ENCODER` is a restart-class knob either way.
- **Intel hosts auto-detect to `va`; AMD hosts auto-detect to `vulkan`** (set
  `QUASAR_ENCODER=va` in `deploy/.env` to keep an AMD host on VA-API).

#### When the default encoder crashes

When the auto-selected `vulkan` encoder kills its media probe with a signal (SIGABRT, SIGSEGV
and the like), the agent probes the same GPU again with the vendor's own encoder: `nvenc` on
NVIDIA, `va` on AMD and Intel (#1784). If that probe passes, the GPU takes sessions on it.
Readiness shows the warning `encoder_fallback_gpu<N>`, naming the encoder that crashed and the
signal, and the agent logs `token=encoder-probe-crashed`.

- **Then choose the working encoder yourself** (`QUASAR_ENCODER=nvenc` or `va`, or the host's
  encoder setting). The agent does not remember a fallback across a restart: it tries `vulkan`
  first again, and a session that starts before that probe ends can crash the agent.
- **Only a crash of the default counts.** An encoder you chose is never replaced: if it
  crashes, the GPU stays blocked. A probe that fails with an error blocks the GPU as before. A
  probe that times out, or is killed with SIGKILL or SIGTERM, is inconclusive and does not
  cause a fallback.
- **If the other encoder does not pass**, the GPU stays blocked and the failed check names both.
- **It is per GPU.** Another GPU in the same host keeps the default. While the GPUs of a host
  are on different encoders, template warm-ups are skipped.
- **A driver or encoder settings change** also tries `vulkan` first again; until that probe
  ends, new sessions stay on the fallback. Running sessions keep the encoder they started with.

Where each codec ends up on a `vulkan` host:

| knob | vendor H.264/H.265/AV1 element present | result |
|---|---|---|
| enabled (default) | either | the Vulkan element (`vulkanh264enc` / `vulkanh265enc` / `vulkanav1enc`) |
| enabled, Vulkan element absent from the image | yes | vendor HW element, per session; codec stays advertised |
| enabled, Vulkan element absent from the image | no | codec dropped from the host's advertised set |
| disabled (`=0`) | yes | vendor HW element, per session; codec stays advertised |
| disabled (`=0`) | no | codec dropped — **except H.264**, which stays on `vulkanh264enc` with an error logged |

The agent prints this per codec at startup (and again whenever a `config_update`
changes the effective encoder), naming the source of each knob value:

```
vulkan codec plan: h264=vulkan (default), h265=fallback:nvcudah265enc (env), av1=disabled (env)
codec support probed for Vulkan encoder: ["h264", "h265"]
```

That line is INFO while every enabled codec is on the Vulkan encoder or was
deliberately disabled. It logs at **WARN** as soon as a codec whose knob is still
ON has no registered Vulkan element (`fallback:` or `unavailable` above) — that is
a broken or mis-built image, not an operator choice, so it does not scroll past as
routine startup chatter. Each affected session logs one more WARN at resolution:

```
WARN vulkanav1enc not registered on this image, falling back to nvcudaav1enc; check the image
     contract (deploy/image-contract.json) - this host is configured for the vulkan encoder but
     is not running it for codec=av1
```

A codec an operator turned off with `=0` stays at INFO on both lines.

Bitrate is kbps, same as `va`/`nvenc`. ABR writability is **bitrate-only** — like
`openh264`, there is no CPB/VBV property and no encoder speed-bias lever, so the
SPT-08 smoothness-ladder speed rung is inert on this encoder. Measured encode_ms on
Renoir VCN2 at 1440p60 is roughly 7–13.5 ms (vs. ~19 ms for VA at 1080p) — the
fastest encoder path measured to date; also validated on the RTX 5090.

**Caveat:** `vulkanh264enc` has no `slices` property upstream, so it always emits
single-slice frames. A **headless software H.264 decoder presents 1440p+ slowly**
under that constraint — this is a decode-side artifact of the diagnostic harness,
not a stream defect. Real browsers hardware-decode and are unaffected; validate
this encoder with a real browser peer, not the headless troubleshoot harness, at
higher resolutions.

### Multi-codec (HEVC / AV1)

One codec per session, chosen **server-side at launch** and sent to the agent in
`session_assign.stream.codec`. Ships dark: every profile is H.264-only by default,
so merging changes nothing until an admin flips a profile's codec status.

**Vocabulary trap.** Two vocabularies are in play and the control plane bridges
them in exactly one place (`control-plane/internal/session/codec.go`
`catalogToWire`):
- **Wire / session / host** vocabulary: `h264` \| `h265` \| `av1` — the
  `sessions.codec` column, the `stream.codec` field, the host's and each GPU's
  reported codec set, and the `stream.codec` launch override.
- **Catalog** vocabulary (the profile catalog and its admin write path): `h264` \|
  `hevc` \| `av1`. Catalog `hevc` maps to wire `h265`.

**What a GPU can encode (agent).** Each GPU reports its own **GPU codec set**
(`capacity.gpus[].codecs`, stored in `gpus.codecs`): H.264 whenever the host's
encoder path builds it on that GPU's render node, and HEVC or AV1 only after a
**codec probe** (the media host probe run on that GPU for that codec, 10 frames within
10 s) has passed on the current agent image, driver and settings. A codec the GPU
cannot open at all is reported on the readiness card as `media_probe_gpu<N>_<codec>`
with status `unsupported` — a hardware fact, never a fault, and it blocks nothing.
Unknown is not advertised: after an agent start a GPU offers H.264 only until its
codec probes have run (measured 9–25 s, including NVIDIA first-boot provisioning).
The host-level `codecs` is the union over usable GPUs. A GPU that reports no set (an
older agent) inherits the host's.

**Resolution (control plane, at launch).** Candidates = the profile's codecs whose
status is `launchable`, in catalog (preference) order. The GPU is chosen first:
a codec picked by hand (`stream.codec`) is a **codec constraint**, so only a GPU
whose set contains it is a candidate; a launch left on Auto carries a **codec
preference** (the codecs the device can decode, in chain order) that ranks GPUs
after home locality and before load spread, so a free GPU that can give the client
AV1 is preferred. Then the rung is clamped by (1) the **placed GPU's** codec set,
(2) the launching device's decode probe
(`hevc`/`av1` are hard-gated on `capabilities.codecs.<codec> == true` — a
stale/absent probe means **no** HEVC/AV1: an undecodable codec is a black stream,
not a quality drop), (3) the device's decode-failure history. The first surviving
candidate wins; the fallback is always `h264`, so a session can never fail to
resolve a codec, and its codec is always in its GPU's set.

**Client-performance history.** A sustained decode failure bans only the rung that
failed (its codec at its size and frame rate), on that device, for 14 days, and
only while the rung keeps that codec (an admin who re-codecs a rung starts it
clean). Only a sustained smooth session on that rung clears the ban sooner. A pass
on any other rung never does: not another codec at the same size, and not the same
codec at a lower size, which is usually where the walk fell back to. An older
history row keyed by launch profile and codec is cleared only by a pass on that
launch profile's one rung of the codec; otherwise it expires. A presentation
failure hides the whole launch profile for 24 hours. After that the profile is
offered again as risky, with the reason. It is not recommended while the device has a
fresh probe and another profile is fully eligible. A launch that names no profile
skips a saved or instance default that is hidden this way, that the device cannot run
at all, or that is no longer offered to users (admins excepted). With a codec chosen by
hand only the last of these is skipped. A smooth session on any of its
rungs clears the failure; another failing one hides the profile for 24 hours more.
With neither, the failure expires after the same 14 days. Expired rows are kept for
diagnostics. An admin can clear all of a user's failures from People ▸ Users.

Nothing is recorded for a session that is not streaming its rung: a `stream.width`,
`height` or `fps` override, a live resize or ladder step away from the rung's size,
or a browser decoding another codec. A resize or codec change also restarts the
measurement window. A frame-rate-only ladder step is not seen, so a session on a
lowered frame rate can still record against its rung.

The launch gate refuses a launch profile (`409 profile_ineligible`) when history
leaves it nothing to stream that the menu would offer, using the same probe, host
codecs and history as `GET /v1/me/profiles`. A device with no fresh probe gets only
H.264, so if every H.264 rung of a launch profile has an active failure the profile
is refused there rather than floored onto a failed rung. An explicit
`stream.codec` is judged on the first rung of that codec, the one the launch
dispatches; when the encoder certification caps that launch to a lower profile,
the cap skips that profile's failed rungs of the codec, and with none left keeps
the approved rung. When a history refusal and a host refusal both apply, the
history `409` is returned, because the gate runs before placement. Admins can
still force a codec to retest a failed rung, and that session's pass clears it.

Accepted residual: the H.264 floor is unconditional (`control-api.md` "Rung
resolution"). When every rung fails a clamp after placement, for example because
the placed GPU cannot encode HEVC or AV1 or its encoder is too slow for them, the
launch still dispatches the last H.264 rung, even if this device has failed it. The
gate prevents this whenever the facts it reads (host codecs, probe, history) show
it in advance. Preference when enabled: `av1 > hevc > h264` on AV1-capable GPUs,
`hevc > h264` otherwise. The decision is logged (`"rung resolved"`, with
`gpu_codecs` beside `host_codecs`; `"session assigned"` carries the
`codec_preference`).

**Enabling a codec (operator).** Flip a profile's codec status future→launchable
through the existing admin write path
(`PATCH /v1/admin/stream-profiles/{id}` with a `codecs: [{codec,status}]` body,
catalog vocabulary). Stored in `stream_profiles.codecs` (JSONB; NULL ⇒ the in-code
default). **H.264 is the unconditional resolution floor and cannot be disabled**:
a non-empty `codecs` list must keep `h264` `launchable` (and may not repeat a
codec), else the write is rejected `400` — a session always falls back to H.264,
so the catalog must never present it as disabled. Start with `1080p60` on hosts that
report the codec. The launch panel offers a codec only when some GPU that could take
the user's launch (readiness gate applied) has it in its set. The fleet view shows
each GPU's codecs beside its slots. `hosts.codecs` NULL ⇒ the control plane assumes
`h264` only, so old agents keep working.

**Overrides / escape hatches.** `stream.codec` on the launch request (the launch
panel's Change, or an admin/diagnostic caller; wire vocabulary, validated) forces the
codec authoritatively and is never downgraded: no rung with that codec ⇒ `400
validation_failed`; a GPU that can encode it exists but none is free ⇒ `503
capacity_exhausted` (retryable; the web client waits); no online GPU can encode it ⇒
`503 no_host_available`. Both messages name the codec;
`QUASAR_CODEC` forces it agent-side (harness/diag); `QUASAR_VULKAN_HEVC=0`
disables H.265 on a Vulkan host's own encoder (it then falls back to the vendor
HW encoder, or drops out of the host's codec set if there is none). HEVC end-to-end decode requires a hardware
HEVC-decode browser (macOS/Windows Chrome) — Linux headless Chrome will not offer
H.265; AV1 validates in the Linux harness via dav1d.

---

## Node agent — adaptive bitrate (ABR / AS-03, SPT-02)

Read in `SessionConfig::from_env` / `abr_config()`. **`smooth` by default**
(SPT-10 verdict, 2026-06-27 — was `protective` since the AS10-05 ABR-on flip). Floor
is the explicit kbps if set, else `ceiling × ratio`, clamped to `[500, ceiling-1]`.
Ceiling = the session's configured bitrate. On WebTransport with FEC, video plus its repairs stays
at or under it, in both `QUASAR_WT_CAPACITY` modes (#1301, #1660); the repairs of `v2`'s capacity
probe are not counted: a probe step can send up to about 1.4 × the ceiling, and a lift probe up
to 3 ×, for as long as the probe carries cleanly (#1696).

### `QUASAR_ABR_MODE` — SPT-02 / SPT-04

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_ABR_MODE` | `smooth` (SPT-10) | `protective` → AS-03 governor (one-step-down / EWMA-gated-up). `off` → fixed CBR; rtpgccbwe stays attached for GCC telemetry but never retargets the encoder. `smooth` (SPT-04) → encoder-aware, smoothness-biased down path: a non-emergency downshift is capped to −12.5% with a 7 s inter-step dwell and estimate smoothing while the encoder is *freshly* saturated, and GCC alone never forces a >50% cliff while the encoder is over budget; a CONFIRMED network-congestion window still triggers the FAST protective one-step descent (the #68 emergency guard). The up-path is identical to `protective` (slow +10% ramp). |

**Precedence (highest first):**
1. `QUASAR_ABR_MODE` — explicit value; unknown values warn + fall through.
2. Legacy `QUASAR_ABR=0` or `QUASAR_ABR_DISABLED=1` → maps to `off`.
3. Default: `smooth` (SPT-10; before 2026-06-27 the default was `protective`).

The legacy flags remain fully supported. If both `QUASAR_ABR_MODE` and a legacy
flag are set, `QUASAR_ABR_MODE` wins (it is checked first and short-circuits).

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_ABR` | `1` (on) | `0`/`false` → legacy disable alias; equivalent to `QUASAR_ABR_MODE=off`. Superseded by `QUASAR_ABR_MODE` when both are set. |
| `QUASAR_ABR_DISABLED` | unset | `1`/`true` → legacy disable alias; equivalent to `QUASAR_ABR_MODE=off`. Superseded by `QUASAR_ABR_MODE` when both are set. |
| `QUASAR_ABR_FLOOR_KBPS` | unset | Explicit floor in kbit/s (>0). Overrides the ratio-derived floor. Applies in `protective` and `smooth` modes (any mode except `off`). |
| `QUASAR_ABR_FLOOR_RATIO` | `0.3` | Floor as a fraction of the ceiling when no explicit floor is set. Finite, >0. Applies in `protective` and `smooth` modes (any mode except `off`). |
| `QUASAR_ABR_LADDER` | on (in `smooth`) | SPT-08 smoothness ladder — the encoder-speed-bias rung (VA `target-usage` / NVENC preset escalation under sustained encoder saturation, unwound after 4 contiguous healthy windows). Only engaged in `smooth` mode; `0`/`false` disables it (bitrate-only SPT-04 behaviour). `protective`/`off` never engage the ladder. **Scope (#502, 2026-08-22): this knob gates the encoder-speed-bias rung ONLY.** It used to short-circuit `SessionConfig::ladder_config()` and silently disarm the resolution/fps rungs with it; now `abr_ladder=false` is expressed as `max_bias=0` (that rung inert) and every other rung keeps its own switch. |
| `QUASAR_ABR_LADDER_RESOLUTION` | unset: `on` for a WebTransport session, `off` for WebRTC | **Unset** (no env var or an empty one, no host override): a session **assigned** WebTransport gets the rung on, with `abr_ladder_order=res_first` unless the order is set; it keeps that for its whole life, also if it falls back to WebRTC. A WebRTC session gets it off (#1375). Not when `abr_ladder_floor_follows_rung` is off: then an unset rung stays off on both (a host that set the rung on keeps it). **Set** either way, by env or host override, it applies to both transports and the host's order is kept. A value saved on the admin settings screen counts as set, even one equal to the default; a cleared one (back to the deployment value) reads unset again. The host's settings page shows the WebRTC value; the agent's session-start line `token="abr-ladder-effective"` shows what a session really got and why (`set on the host`, `WebTransport default` or `default`). To turn it off for WebTransport, set it to `0`/`false` (env or host override). abr-resolution-fps-ladder amendment: the resolution rung — steps the session's external (encoded) size down/up on sustained bitrate pressure via the same live-resize lever as a manual `PATCH .../display`. `0`/`false` leaves the rung inert. **Requires `abr_mode=smooth`** — and nothing else: since #502 it is independent of the `abr_ladder` master flag (before 2026-08-22 that flag silently disarmed this rung, costing two netem runs — the validation report, `docs/reports/2026-08-22-vulkanscale-validation/REPORT.md`, was deliberately not carried over to the public repository). A rung armed while `abr_mode` is `protective`/`off` is still inert, and the agent now WARNs once per session when that is the case. Inert on a Vulkan host without `vulkanscale` in the image, or for an h265 session on any Vulkan host (`external_resize_supported=false`); live for h264/av1 on a Vulkan host that carries `vulkanscale` plus the output-state resize patch (#501), same as VA/NVENC/openh264. |
| `QUASAR_ABR_LADDER_FPS` | `off` (ship dark) | **Shipped 2026-08-17** (live-class knob, `config_update`-overridable per host). The fps rung: halves the ENCODED frame rate (120 → 60) and restores it, on the same setpoint/hysteresis shape as the resolution rung. `0`/`false` (default) leaves it inert. **Requires `abr_mode=smooth`** (and, since #502, nothing else — the `abr_ladder` master flag no longer gates it; a non-`smooth` mode WARNs once per session). Only a launch rate that admits a halving has a rung at all (a 60 fps session never steps). **Independent of `QUASAR_ABR_LADDER_RESOLUTION`** — it works with the resolution rung on or off; with resolution off it is the only rung that steps. **Prerequisite: `videorate` must be in the host's image**; the agent inserts it at the head of the encode scale stage *only when this knob is on*, so with the knob off the graph is byte-identical to a pre-rung one. On an image without `videorate` the rung degrades to `fps_lever=false` plus exactly one warning at session start, and the resolution rung is unaffected. Inert on a Vulkan host without `vulkanscale` in the image, or for an h265 session on any Vulkan host (no scale stage at all); with `vulkanscale` present for an h264/av1 session (#501) the Vulkan arm gets `videorate` exactly like the other hardware arms. **Not yet validated on a VA host** — see issue #499 before enabling it on AMD/Intel. |
| `QUASAR_ABR_LADDER_FLOOR_FOLLOWS_RUNG` | `on` | **Amendment 5, 2026-08-17.** While a ladder rung is engaged, the ABR **floor** is scaled by the same factor the rung scales the comfort bitrate by: `floor_eff = launch_floor × (B_eff / ceiling)`, with `B_eff = B(r) × 0.6` when the fps rung is down — and it rises again as the ladder climbs back. Without this a rung is only half a lever: it changes bits per pixel, not bandwidth. Measured (run C): a 1080p120 h264 session with bounds `[4000, 11500]` behind a 3.5 Mbps link bottomed the setpoint at ~4.4 Mbps and flooded the pipe for a full 90 s window — 83 packets lost, 107 ms jitter buffer, ~6 fps at the browser — having taken every rung it had. With this on, that session's floor is 2400 kbps after the fps step alone and ≈1307 kbps at 720p60. **Inert with the ladder off or at the launch rung** (at rung 0 `B_eff == ceiling`, so the floor is today's exactly). Never below 300 kbps, never above the launch floor. A **host-level** `abr_floor_kbps` / `QUASAR_ABR_FLOOR_KBPS` is an absolute bound that always wins; a per-profile wire floor is NOT — it describes that profile's picture, so it travels with the rung (when the floor is instead `ratio × ceiling`, the formula reduces exactly to `abr_floor_ratio × B_eff`). The move applies to **both** bounds — the governor's floor and `rtpgccbwe`'s own `min-bitrate`; moving only the governor's is a measured no-op (run D: GCC pinned at exactly the launch floor and nothing downstream changed). `0`/`false` restores the pre-amendment fixed floor. Published per window as `abr_floor_kbps` in `session_metrics` (omitted while at the launch floor) and as `floor_kbps` in the `abr.ladder.step` trace event. Live-proven on the devbox NVENC path 2026-08-17 (run E: under a 3.5 Mbps cap the browser holds 60 fps at 720p60 where it previously sat at ~0); **not yet run on VA** — #499 gates the fps rung there. |
| `QUASAR_ABR_LADDER_ORDER` | unset: `res_first` for a WebTransport session, `hybrid` for WebRTC | Unset: `res_first` only for a WebTransport session that also gets the resolution rung by default (above); a host that set `abr_ladder_resolution` keeps `hybrid` or its own order. A set value applies to both transports. **Shipped 2026-08-17**, actuated whenever both rungs can move. Enum `res_first`\|`fps_first`\|`hybrid`. `hybrid` = resolution rungs down to 1080p, **then** fps 120→60, **then** the deeper resolution rungs (a frame-rate halving is the smaller perceptual cost at 1080p). `res_first`/`fps_first` are the two pure orders, for A/B. **Recovery always unwinds in the exact reverse of the engage order**, derived per window from the two rungs' positions — never a replayed stack, so a manual resize cannot desync it. With only one rung enabled the order is moot (the other rung is retired and every window falls through). |
| `QUASAR_WEBRTC_PACER` | unset (defaults) | Configures `rtpgccbwe`'s leaky-bucket pacer element properties (#1755; requires `deploy/patches/rtp/rtpgccbwe-pacer-headroom.patch`). Unset, empty, or `default` → `pacing-factor=1.25`, `max-carry-ticks=1`, `max-queue-ms=10`, `rtx-lead=true` (current defaults; `max-queue-ms=30` restores 0.6.7). `upstream` → `pacing-factor=1.0`, `max-carry-ticks=-1` (unbounded carry-over), `max-queue-ms=30`, `rtx-lead=false` (unpatched gst-plugins-rs / 0.6.6 behaviour). Comma-separated `k=v` overrides (`pacing-factor`, `max-carry-ticks`, `max-queue-ms`, `rtx-lead`), optionally after a preset name, tune individual knobs for A/B experiments (e.g. `max-queue-ms=30`, `max-carry-ticks=4`); `max-queue-ms=0` leaks every queued bit on every tick and effectively turns pacing off. While FEC packets are sent (`QUASAR_FEC_MODE`), the pacer runs at `pacing-factor` × (1 + FEC percentage / 100), at most 10.0, because the FEC packets go through it too: 1.25 becomes 1.5 at 20%. **A `pacing-factor` you set is multiplied as well**: it is headroom over the video alone, so a 1.5 set to make room for FEC becomes 1.8 at 20%, and you should go back to the default. The `upstream` preset is not multiplied: it stays at 1.0, as 0.6.6 paced. Each change logs the configured and the effective factor, `token="abr-webrtc-pacer-fec"`; with FEC off, or to a client that takes no FEC, the factor is used as set (#1756). Unrecognised entries warn (`token="webrtc-pacer-unrecognised"`) and are ignored; non-default overrides log `token="abr-webrtc-pacer"` when a session's `rtpgccbwe` is built. On an owned install set it with `quasar-recovery reconfigure`. Read once at agent start. |

### `QUASAR_WT_CAPACITY` — WebTransport capacity detection (#1433)

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_WT_CAPACITY` | `legacy` | `legacy` (the default) → 0.6.3's capacity detection (the sender carries the 0.6.4 fixes listed in the CHANGELOG): with `QUASAR_WT_AUDIO_PACING` on (the default), once the link's queue has stood for 1 s video is paced at 1.25 × the estimate with room kept for audio for as long as the estimate sits at its delay bound and the path does not keep reordering, and while that queue stands a setpoint over the estimate follows it down inside `abr_deadband` (#1321; Vulkan and openh264: on NVENC and VA see `QUASAR_WT_AUDIO_PACING=keyed`, #1694, which paces and follows only a drain of its own queue down); after a loss cut (Wi-Fi bursts), a short delay spike, or on a path that keeps reordering (half of a second's reports or more), neither applies, and with the switch off, legacy is the 0.6.4 sender. The reading is the estimate or 0.85 × the receive rate with no gap taken out and filtered by `abr_deadband`, blackouts count as loss, the window follows the smoothed RTT (held at the encoder's rate during the `keyed` sender's drain, opt-in), and there is no hold, loss floor or probe. The fixes of the same release stay on: the outage mark (the first report after an outage does not cut the rate) and PyroWave's paced slices (#1606). `v2` (opt-in, not yet proven on the lab) → the host paces video and sizes QUIC's window at no less than what the encoder sends (setpoint plus FEC), reads a shortfall only when the datagrams that arrived came slower than 0.95 × the rate they were sent at (the two largest arrival-gap excesses over their send gaps taken out), counts every loss but short blackouts and outages, and after a window that loses over 10 % while the encoder fills its bitrate (or half its bitrate, once the loss has lasted 500 ms) holds the sender under 0.85 × what that window delivered and probes the link with extra FEC repair datagrams (a client that decodes FEC: video stays at the line, a lost repair costs no frame), raising the line only on a second carried clean, or, once a probe got fewer than 20 of its datagrams out in 3 s, until 60 s pass with no 2 % loss, then 2 % a second; a later burst that loses as much at a lower bitrate and is over with the bitrate and the line unchanged (Wi-Fi) puts the line back to the rate a hold set by loss was set from and probes it, ending the hold once that probe carries the rate cleanly (at once when the probe starved), unless it began on a keyframe; a probe that carries cleanly at a rate the link refused earlier in the same hold doubles every second, up to 3 × the ceiling, and the hold ends by what the browser reported receiving; and loss lasting 1 s sets a hold even right after such an end; the resolution rung does not step up during the hold, nor down in its first 5 s. A client with no FEC to probe with (its `hello` names no `xor`, or the ABR is off) gets `legacy`'s sender instead, which recovers from a lifted cap as fast as `legacy` (#1675; the agent logs `token="webtransport-capacity-legacy"`): `legacy`'s estimate and QUIC window, with no hold or probe, and `QUASAR_WT_AUDIO_PACING` applies as under `legacy` on Vulkan and openh264; on NVENC and VA it is the 0.6.4 sender, `keyed` included. Two parts stay `v2`'s, as they are set before the client's `hello`: the ABR's reading threshold (no `abr_deadband` filter), and PyroWave's own rate controller. Its stall guard reads QUIC's queue only, and while video is paced a queue that stands with ACKs arriving is a path the window limits, not a stall. Anything else warns (`token="wt-capacity-unrecognised"`) and takes `legacy`. Read once at agent start; it applies to every WebTransport session, the native client's included. |
| `QUASAR_WT_AUDIO_PACING` | `on` | Under `QUASAR_WT_CAPACITY=legacy`, and for `v2` with a client that has no `xor` on Vulkan and openh264 (#1321). On (the default, also `1`, `true`) → once the link's queue has stood for 1 s, video is paced at 1.25 × the estimate with room kept for audio while the estimate stays at its delay bound and the path does not keep reordering (a keyframe waits at the pacer up to 200 ms), and while the queue stands a setpoint over the estimate follows it down inside `abr_deadband`, so audio does not wait in a capped link's queue behind a keyframe or a bitrate over the link. On NVENC and VA, where every bitrate write costs a keyframe, `on` leaves the 0.6.4 sender. `keyed` → as `on`, and NVENC and VA get their own sender (#1694, opt-in; not yet recommended on NVENC, #1811). Against the default sender, under a 5 Mbit/s cap on WebTransport (5 runs per arm on the lab hosts), keyed cut forced keyframes from a median 35 to 12 per run on AMD VA and from 98 to 10 on NVIDIA NVENC, and the median audio late-arrival p99 from 1590 ms to 14 ms (AMD VA) and from 70 ms to 15 ms (NVENC). Video rate fell to about 3000 kbps from 4480 on AMD VA, and to 3875 from 4645 on NVENC. A 2 Mbit/s cap (n=1) went the same way: audio p99 2855 to 18 ms on AMD VA, 2285 to 14 ms on NVENC. On NVENC, keyed also stalled after the cap started in every capped run where the default sender did not (one stall in four runs, two in the fifth, up to 2.5 s; #1811), so it is not yet recommended there. It runs only while `QUASAR_WT_CAPACITY` is `legacy` itself (not `v2` with a client that has no `xor`), the ABR is on in `smooth` mode and the connection is on a standard codec (not PyroWave); `token="webtransport-keyed-sender"` in the agent's log says when it starts and stops, and the queue it saw is forgotten when it does. Otherwise those encoders have the 0.6.4 sender. While the keyed sender is on, `token="webtransport-keyframe-sent"` logs every keyframe sent (`keyed=true`, `since_key_ms`) and `token="webtransport-keyframe-skipped"` each one the stall guard kept back, so their order under a cap can be read (#1811). While on, video is paced no slower than the encoder is asked to send, and no setpoint follows the queue down, except while the sender drains a queue of its own: once every video arrival has been 100 ms or more over the path's floor for 250 ms, with either video sent 5 % over what arrives for 1 s or queue depth growing by at least 20 ms over 2 s while sending over what arrives, at the delay bound on a path that does not keep reordering, the estimate goes under what arrived by the queue's depth (`cut="drain"` in the log) at most once per drain across every downward write path (measured, queue, rung step, `cut_to`; counted at the write site, surviving a rung restart, suppressing further measured/queue cuts while spent, and re-arming only if fresh evidence proves a tighter cap below the encoder's wire rate) whenever the encoder's room under the link would take over 3 s to empty it, and back to at most 0.77 × the link, less what the encoder adds on the wire (kept inside the ABR deadband when the encoder is already near the hold level so no corrective upward write fires while the cap is held), once the queue is gone. The held path floor survives a queue-overflow loss burst while arrivals stay off the floor, and a proven cap bounds upward AIMD growth while probing through the clamp with FEC repair datagrams (2/3/4 s clean-wait backoff, bounded at 4 s, stopping at 1.5 ms of fresh queuing and releasing with rapid climb on 650 ms of clean delivery above the cap) and expiring after at most 15 s without congestion whenever no probe is running (5/10/15 s backoff when FEC probing is unavailable or starved; strictly bounded at 15 s when a probe cannot start, including reordering or persistent start blockers). A queue that does not shrink once the encoder is under the link is taken as the path's (a longer route, another flow) until delay is back at the path's floor or 180 s pass, and each one holds the next drain off longer (20 s, doubling to 120 s). A drain ends after 15 s at the most, at a rung step, or when the bound leaves delay; while it runs (and while a spent drain restores after a rung restart) QUIC's window is held at the encoder's rate (at least half the link, and 1.25 × the encoder's rate after a rung restart), up to the link. In the calibrated simulator (wire overhead + 15 kB tbf burst, 64 seeds), against the 0.6.4 sender: audio p99 under a 5 Mbit/s cap 5 ms median / 6 ms worst with VA (≤ 0.6.4 forced keyframes on all 64/64 seeds, 64 vs 523) and 6 ms median / 9 ms worst with NVENC, under a 2 Mbit/s cap 16 ms median / 38 ms worst with VA and 10 ms median / 16 ms worst with NVENC (256/256 seeds ≤ 42 ms limit, 100 % audio arrival coverage); fewer total writes, forced keyframes and freezes across all four 5 and 2 Mbit/s cap rows; a lifted 5 Mbit/s cap recovers within +1 s of 0.6.4 on all 128/128 VA and NVENC seeds and faster at the median; on a 10 Mbit/s link shared with TCP Reno, audio p99 after the flow ends is 42 ms on VA (limit 42 ms, 0.6.4 41 ms) and 2 ms on NVENC; no extra writes or keyframes after a route grows by 200 or 300 ms. Its cost: under a cap the mean video setpoint (cap + 30 s to + 210 s) is 0.64–0.96 × 0.6.4's across 2–7 Mbit/s caps (VA 0.69× and NVENC 0.82× at 5 Mbit/s; VA 0.64× at 4 Mbit/s, NVENC 0.68× at 3.5 Mbit/s). Known limits (simulator): under caps of 3.5 Mbit/s and below, a deep drain cut still climbs back with upward writes while the cap is held, each one an off-GOP keyframe on VA and NVENC, though per-session keyframes stay at or under 0.6.4's on every seed (fix planned for 0.6.9: hold upward writes to the next scheduled keyframe); an `abr_deadband` below 0.13 brings those upward writes back at 5 Mbit/s; a client without FEC repair keeps audio p99 around 63 ms median and 210 ms worst under a 5 Mbit/s cap (0.6.4 about 2 s), over the 42 ms target; and a bitrate ceiling just under the cap can cost more keyframes than 0.6.4. Do not enable `keyed` for links capped at about 3.5 Mbit/s or below, or for clients without FEC repair: there it can cost more keyframes or more audio delay than it saves. `0`, `false` or `off` → the 0.6.4 sender exactly: no pacing, no audio room, and the setpoint left inside the deadband (audio queues behind video under a cap). The kill switch for this fix and the lab's A/B; on an owned install set it with `quasar-recovery reconfigure`. No effect under `v2` with `xor`. Anything else warns (`token="wt-audio-pacing-unrecognised"`) and stays on. Read once at agent start. |

#### WebTransport in `smooth`: the per-report loop (#1376)

On a WebTransport session in `smooth` the governor and the resolution rung act on each
receiver report (about every 100 ms), not on the ~5 s windows. WebRTC sessions, and
WebTransport in `protective`, keep the window loop the rest of this section describes.

- **What a report says.** A report is a *reading* only when the datagrams that arrived came
  slower than they were sent (under 0.95 ×: a queue on the link; loss alone is none), the host was busy (it
  sent at least 0.8 × the estimate) and a receive rate was measured. The delivered rate
  has the window's two largest arrival-gap excesses over their send gaps taken out, so a delay step or a short
  blackout is no reading; the reading is 0.85 × that rate (with `QUASAR_WT_CAPACITY=legacy`:
  the estimate, never under 0.85 × the plain receive rate). A clean link that delivers what
  it is sent gives no reading whatever its delay detector says (the #68 lesson), and neither
  does an idle sender or the silence decay.
- **Down.** Two readings in a row under the rate (`legacy`: by more than `abr_deadband`)
  take the rate and the setpoint to the higher of the two in one move, about 100 ms after the first
  report that shows the link short: no `abr_max_down_step` cap, no `abr_down_dwell_ms`,
  no `abr_min_interval_ms`.
- **Up.** Each estimate may raise the rate by at most `abr_max_up_step` × the time since
  the last estimate (counted up to 1 s) / `abr_min_interval_ms`, never above the estimate:
  2.5 % per 100 ms report by default, which compounds to 28 % a second. The setpoint follows
  in moves of more than `abr_deadband`, and to the ceiling once the estimate is there. No
  timer and no EWMA.
- **Hold** (not `legacy`). A window that loses over 10 % while the encoder sends at least 0.8 ×
  its bitrate (a quiet scene's rate is not the link's), or 0.5 × once windows have lost over
  10 % for 500 ms, or a second reading in a row, sets a
  line at 0.85 × what that window delivered: the rate and the setpoint drop to it at once, a
  rung step's settle or not, and neither the up path, the pacer nor QUIC's window goes over it.
  A further such window 1 s after the line last came down lowers it by 0.85 again when the
  sender kept under what the link then delivered or the link now delivers less. Each busy
  report losing 2 % or more (over the level of loss that does not fall with the bitrate)
  renews it.
  **Probe** (a client whose `hello` names FEC, the browser's always does). 5 s after the line last
  stepped down, or after the last probe stopped, the host sends extra `xor` repair datagrams for
  the last frame (two neighbouring fragments each), in one burst right behind each frame, so video
  plus repairs fill the wire to 2 × the line; video stays at the line. A policer refills, and a
  queue drains, over the whole frame interval, and the frame takes that room first, so at the
  link's edge it is the repairs that overflow. A step with the loss of everything sent under 2 %
  (and 4 datagrams) over what the link lost with no probe running, no reading and no delay
  overuse raises the line to 0.72 × (0.85²) what was carried, and the next probe doubles the new
  line at once; a probe at the most it tries (the ceiling ÷ 0.72) ends the hold. A step raises
  only once it has sent 2 s of its new line past that line (about 5.2 s at twice the line): were
  the link's rate under the new line, the step drained more than 2 s of it, so a policer's bucket
  of up to about 2 s at its rate cannot pass it clean and the line never lands over the policer.
  A report losing 10 % (and 4 datagrams) over that, a new line, a reading or overuse stops the
  probe at once and the line stays. A lost repair datagram is not video loss: the hold, the loss
  bound and FEC read video's. A link that lifted is back at 1080p in about 24 s (sim, lab rows
  R3/R4; up to 32 s over 2 % random loss), where the line probing at 2 % a second took 26-69 s.
  A client with no FEC gets `legacy`'s sender (#1675; the ABR's reading threshold stays `v2`'s).
  Once a probe got fewer than 20 of its datagrams out in 3 s, after 60 s with no renewal the line
  rises 2 % a second up to the most the link
  delivered while dropping, then 8 % a second, and goes once it reaches the ceiling; a probe
  that meets 2 % loss drops it to 0.85 × what that window delivered. The line reaches the ABR as
  video under the most FEC the hold's loss called for, not the share the rung's floor leaves. A
  later lossy burst, begun 1 s after the line last moved, whose loss peaked at 0.8 × or more of
  what the burst that set the line lost over it, at 0.9 × its bitrate or less, and that ended
  with the line unmoved and the encoder asked at least 0.9 × as much, did not fall with the
  bitrate (Wi-Fi): the hold ends, the rate goes back where the hold found it (only a hold seen
  ending within a second), and loss bursts set no line for 60 s. Only a hold set by loss ends
  this way; capacity loses as much at a lower bitrate too, but until the sender drops. A burst
  within 5 s of a probe that lost its repairs while video lost little (the link's edge) does not
  end it either. Loss shown not to fall when the bitrate falls over 16 s (random loss) raises the
  floor and, with no FEC, ends it too; with the probe the line stays and the probe climbs over
  the floor (ending it put the pre-hold rate back and froze each time). The resolution rung does not step up while the line is held,
  and does not step down in its first 5 s (a burst the next one releases). While a hold set
  by loss is on, the pacer keeps video that it drains within 200 ms paced that long (a
  keyframe into a link that drops what overflows it loses its tail unpaced), instead of
  100 ms.
- **Silence.** With no report for 500 ms (a hidden tab, a Wi-Fi roam) the silence decay
  still lowers the setpoint the window loop's way (capped and dwelled), but never the rate
  the resolution rung reads, so an outage never steps the rung.
- **Encoders whose bitrate write costs a keyframe.** A live bitrate write re-initialises
  NVENC (its VBV write is a rate-control parameter change) and VA (any rate-control write),
  each with a keyframe, so on those the loop writes the encoder at most once per
  `abr_min_interval_ms`, and never more than once a second whatever that is set to. The
  Vulkan encoders' write changes rate control only, with no keyframe
  (`deploy/patches/vulkan/README.md`), and openh264's applies the new target without the
  encoder reset that forces an IDR (`gstopenh264enc.cpp` `handle_frame`, openh264's
  `WelsEncoderParamAdjust`); those are written as soon as the rate moves.
- **Trace.** Each move is one `abr.retarget`, and each follows a move of the rate past the
  deadband: a minute of a link at its limit is tens of events, not one per report.

The resolution rung on this loop: "The ladder on each transport", below.

#### Resolution ladder tuning (abr-resolution-fps-ladder)

Operator tuning knobs for the resolution rung's comfort-bitrate table and decision hysteresis
(`node-agent/src/session/ladder.rs`; the spec, `docs/superpowers/specs/2026-08-16-abr-resolution-fps-ladder-design.md`
§D1/§D2, was deliberately not carried over to the public repository). Take effect when `abr_ladder_resolution` is on — and, because the **fps** rung shares this
same comfort table and dwell/hysteresis shape, they also govern the fps rung when
`abr_ladder_fps` is on (an invalid policy disables both rungs for the session). Every default
matched the spec's worked example **except `abr_ladder_res_recover_dwell`, flipped 2026-08-18**
(Amendment 6 in the spec — see below). Cross-knob validated server-side (see below).

| Variable | Default | Range | Notes |
|---|---|---|---|
| `QUASAR_ABR_LADDER_RES_EXPONENT` | `0.75` | `0.5..1.0` | The comfort-bitrate power-law exponent `k` in `B(r) = ceiling × (px(r)/px(0))^k` — the empirical bits-per-pixel law for H.264/HEVC/AV1 at fixed fps. Worked example: on a 1440p120 @ 10 Mbps session, `k=0.75` gives comfort bitrates 1080p 6.5 / 900p 4.9 / 720p 3.5 Mbps. |
| `QUASAR_ABR_LADDER_RES_ENGAGE_FRAC` | `0.6` | `0.2..0.95` | Step **down** one rung when the ABR setpoint stays below `engage_frac × B(r)` for `res_engage_dwell` consecutive windows. WebTransport: the rate under it for 1 s steps down to the rung the rate fits. |
| `QUASAR_ABR_LADDER_RES_RECOVER_FRAC` | `0.8` | `0.3..1.0` | Step **up** one rung when the setpoint reaches `recover_frac × B(r-1)` for `res_recover_dwell` consecutive windows. WebTransport: the rate at or over it for 1 s steps up to the highest rung it reaches. |
| `QUASAR_ABR_LADDER_RES_ENGAGE_DWELL` | `2` | `1..60` | Consecutive pressure windows (~5 s each) required before a down-step. WebRTC only. |
| `QUASAR_ABR_LADDER_RES_RECOVER_DWELL` | `2` | `1..60` | Consecutive recovered windows required before an up-step. WebRTC only. **2026-08-18 flip** (was `4`; T3 `ladder_recover_fast` — time-to-launch-rung 55.2s → 37.6s (−32%), 0 oscillations; the T3 report, `docs/reports/2026-08-18-overnight-optimisation/t3-ladder-step-recovery.md`, was deliberately not carried over to the public repository). |
| `QUASAR_ABR_LADDER_RES_MIN_STEP_S` | `10` | `5..120` | Minimum wall-time between two resolution steps (anti-thrash), on top of the settle-window IDR-spike guard. WebTransport: how long the rate must hold over the recover line for the first step up after a step down (other steps hold 3 s after a step, then 1 s). |
| `QUASAR_ABR_LADDER_RES_MIN_HEIGHT` | `360` | `360..2160` | Floor rung — the ladder never steps the encoded size below this height. Raise it to 720 for the old floor. |

`abr_ladder_res_recover_frac` must exceed `abr_ladder_res_engage_frac` by at least `0.05` (the D2
hysteresis rule) — because the comfort-bitrate table is monotonic, this guarantees the per-pair band
never inverts (`engage_frac × B(r) < recover_frac × B(r-1)`). The control plane rejects a PATCH that
would collapse this band on the resolved (merged) settings map with `400 validation_failed`, naming
both `abr_ladder_res_engage_frac` and `abr_ladder_res_recover_frac` in the error.

`abr_mode` supersedes the legacy `abr_enabled` bool (kept in the catalog, deprecated, for existing
overrides and scripted PATCHes). The fps rung ships dark (`abr_ladder_fps=false`). The resolution
rung is on for a session assigned WebTransport unless the host set `abr_ladder_resolution` (env,
override, or saved on the admin settings screen) or turned
`abr_ladder_floor_follows_rung` off, and off for WebRTC; see `QUASAR_ABR_LADDER_RESOLUTION` above
(#1375). Session health judges the setpoint against the floor of the rung the session is on
(`abr_floor_kbps` in `session_metrics`, amendment 75), and a step to another rung starts the
3-minute clock again, so stepping down is never itself a reason to fail a session. A session at or
under the floor of the rung it is on for 3 minutes is still ended; at the lowest rung the setpoint
cannot go below that floor, so a link that only just carries the 360p floor can end the session too.
With `abr_ladder_floor_follows_rung` off the floor never moves and health judges the launch floor. **Since #502 each rung has exactly one switch**: `abr_ladder` arms the encoder-speed-bias
rung, `abr_ladder_resolution` / `abr_ladder_fps` arm theirs — the master flag no longer disarms the
other two. The one gate they all share is `abr_mode=smooth` (the rungs ride the smooth-mode
classifier hook), so arming a rung on a `protective`/`off` host does nothing; the agent now logs
`SPT-08 ladder: … INERT for this session` at session start when the host itself set that combination; a rung that is only on by the WebTransport default is inert there without the warning. Every knob
above is live-class: a change applies to the *next* session on that host, not the
one in progress.

#### Governor hysteresis tuning (advanced)

Operator tuning knobs for the ABR governor's decision hysteresis
(`node-agent/src/session/abr.rs`). Every default matched the value previously
hardcoded **except `QUASAR_ABR_MAX_UP_STEP` / `QUASAR_ABR_MIN_INTERVAL_MS`, flipped
2026-08-18** (see the table below) — leaving the rest unset reproduces the
historical behaviour exactly. Invalid or out-of-range values warn once and fall
back to the default. All apply in `protective` and `smooth` modes (any mode except
`off`), except the three noted `smooth`-only.

Settable via `deploy/.env`/`deploy/docker-compose.yml` (a container recreate) **and
via Host Settings since 2026-08-18** (live: applies on the next session, no restart —
`hostcfg` keys `abr_ewma_alpha`, `abr_deadband`, `abr_max_up_step`,
`abr_min_interval_ms`, `abr_max_down_step`, `abr_down_dwell_ms`,
`abr_cliff_guard_frac`). Before that date these were documented but unsettable by
either path — absent from both the compose passthrough and the hostcfg catalog (per the
2026-08-18 T3 report, `docs/reports/2026-08-18-overnight-optimisation/t3-ladder-step-recovery.md`,
which was deliberately not carried over to the public repository).

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_ABR_EWMA_ALPHA` | `0.3` | Up-path EWMA smoothing factor, `(0, 1]`. Higher tracks the estimate up faster. Not used by WebTransport's per-report loop. Operator tuning knob; default matches the previous hardcoded value. Settable via Host Settings since 2026-08-18. |
| `QUASAR_ABR_DEADBAND` | `0.15` | Relative departure from the setpoint that must be exceeded before any retarget, `(0, 1)`. WebTransport's per-report loop: how far under the rate a reading must be, and the least up move. Operator tuning knob; default matches the previous hardcoded value. Settable via Host Settings since 2026-08-18. |
| `QUASAR_ABR_MAX_UP_STEP` | `0.25` | Max fractional increase per up-step, `>0`. **2026-08-18 flip** (was `0.10`; T3 `abr_up_fast` — post-impairment setpoint ramp 37.8s → 14.0s, client-present drops 12.2% → 1.7%, 0 oscillations; the T3 report, `docs/reports/2026-08-18-overnight-optimisation/t3-ladder-step-recovery.md`, was deliberately not carried over to the public repository). Settable via Host Settings since 2026-08-18. |
| `QUASAR_ABR_MIN_INTERVAL_MS` | `1000` | Minimum wall-time (ms) between retargets, both directions (anti-thrash), `>= 1`. WebTransport's per-report loop: with `QUASAR_ABR_MAX_UP_STEP` the up slew (max rise per this interval), and the least time between two writes on NVENC and VA only, floored at 1 s there (each write costs a keyframe), on the per-report paths and the silence decay alike. **2026-08-18 flip** (was `2000`; moved together with `QUASAR_ABR_MAX_UP_STEP` above as the `abr_up_fast` arm). Settable via Host Settings since 2026-08-18. |
| `QUASAR_ABR_MAX_DOWN_STEP` | `0.125` | **`smooth` only.** Max fractional down-step per non-emergency retarget, `(0, 1)`. On WebTransport only for the silence decay's steps. Operator tuning knob; default matches the previous hardcoded −12.5%. Settable via Host Settings since 2026-08-18. |
| `QUASAR_ABR_DOWN_DWELL_MS` | `7000` | **`smooth` only.** Minimum wall-time (ms) between non-emergency downshifts, `>= 0` (`0` disables the dwell). Emergency drops on confirmed congestion bypass it. On WebTransport only for the silence decay's steps. Operator tuning knob; default matches the previous hardcoded 7 s. Settable via Host Settings since 2026-08-18. |
| `QUASAR_ABR_CLIFF_GUARD_FRAC` | `0.50` | **`smooth` only.** Under fresh encoder saturation, GCC alone never drives the setpoint below this fraction of the current setpoint in one move, `(0, 1)`. On WebTransport only for the silence decay's steps. Operator tuning knob; default matches the previous hardcoded 50%. Settable via Host Settings since 2026-08-18. |

#### Ladder hysteresis tuning (advanced)

Operator tuning knobs for the SPT-08 smoothness ladder
(`node-agent/src/session/ladder.rs`). Only take effect when the ladder is engaged
(`smooth` mode + `QUASAR_ABR_LADDER` on). Every default matched the previously
hardcoded value **except `QUASAR_ABR_LADDER_RECOVER_DWELL`, flipped 2026-08-18**
(see below). Invalid values warn once and fall back to the default.

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_ABR_LADDER_MAX_BIAS` | `2` | Max encoder-speed-bias rungs, `0..=255` (`0` = the rung is inert). Operator tuning knob; default matches the previous hardcoded value. |
| `QUASAR_ABR_LADDER_ENGAGE_DWELL` | `2` | Consecutive `encoder_saturated` windows required before stepping a rung up, `>= 1`. Operator tuning knob; default matches the previous hardcoded value. |
| `QUASAR_ABR_LADDER_RECOVER_DWELL` | `2` | Consecutive `healthy` windows required before stepping a rung down, `>= 1`. **2026-08-18 flip** (was `4`; T3 `ladder_recover_fast`, alongside `QUASAR_ABR_LADDER_RES_RECOVER_DWELL` below; the T3 report, `docs/reports/2026-08-18-overnight-optimisation/t3-ladder-step-recovery.md`, was deliberately not carried over to the public repository). |

#### Adaptation classifier tuning (advanced)

Operator tuning knobs for the SPT-03 live adaptation classifier
(`node-agent/src/session/adaptation.rs`), which labels each metrics window
(`healthy` / `network_congested` / `encoder_saturated` / `unknown`). **Every default
matches the previously hardcoded value.** Each is a fraction in `(0, 1]`; invalid or
out-of-range values warn once and fall back to the default. These change only the
telemetry label and (in `smooth` mode) which bottleneck the governor/ladder react to;
they never bypass the #68 emergency descent.

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_ADAPT_ENCODE_BUDGET_FRAC` | `0.70` | Fraction of the per-frame encode budget (`1000 / target_fps`) at/above which the encoder counts as "near budget". Operator tuning knob; default matches the previous hardcoded value. |
| `QUASAR_ADAPT_FPS_STEADY_FRAC` | `0.85` | Fraction of target fps below which realized fps counts as "not steady". Operator tuning knob; default matches the previous hardcoded value. |
| `QUASAR_ADAPT_GCC_BELOW_FRAC` | `0.85` | Fraction below the setpoint the GCC estimate must fall to count as the network-congestion signal. Operator tuning knob; default matches the previous hardcoded value. |
| `QUASAR_ADAPT_SEND_AT_CAP_FRAC` | `0.85` | Fraction of the setpoint the realized send bitrate must reach to count as "sending at the cap". Operator tuning knob; default matches the previous hardcoded value. |

> Known limitation: on the **NVENC** path the encoder can overshoot the ABR
> setpoint on high-entropy content — tracked in issue #182.

---

## Node agent — app container & runtime


Every node-agent runtime operation uses the Docker Engine API over its Unix socket
through Bollard and Quasar-owned types: discovery; image presence, pull, build and
removal; application launch, observation, stop and cleanup; the audio sidecar;
diagnostic and driver helpers; warm-up metadata; home liveness; engine storage; and
the startup legacy sweep. The runtime image contains neither a `docker` nor a
`podman` executable. There is no API-to-CLI fallback and users have no raw engine
passthrough. An administrator or operator who needs raw engine access uses the
host's own Docker CLI, outside the agent. A failed inspection leaves managed image
records unchanged rather than marking images absent.

Discovery reports the engine name/version and selected API version. The inspection
contract accepts API 1.40 through the pinned client's ceiling (1.53), intersected
with the daemon's advertised range. Missing/malformed version facts or an empty
intersection fail explicitly. This range is a protocol requirement, not a claim
that every engine configuration was tested. Read operations have a 30-second total
deadline; one process-owned executor admits at most four simultaneous operations
and reports busy rather than accumulating an unbounded queue; an operation stops counting against those four after three seconds (it keeps running under its own deadline), so an engine that never answers cannot hold a caller out for longer. Assignment pulls
have a ten-minute budget, catalog pulls thirty minutes and removals one minute.
The existing catalog queue still admits two simultaneous pulls/builds, serializes
each image ID and retains only its latest pending replacement.

The API uses `DOCKER_HOST`, or Podman's name for the same setting, `CONTAINER_HOST`
(RH-07 #396). Each must be a `unix://` absolute path. Both set to different endpoints
is **ambiguous** and refused by name (`runtime_endpoint` fails); the agent never picks
one. With neither set, the endpoint is the first socket that exists of
`/var/run/docker.sock`, `/run/podman/podman.sock`, `$XDG_RUNTIME_DIR/podman/podman.sock`
and `$XDG_RUNTIME_DIR/docker.sock` (Docker first, so a Docker host is unchanged when
Podman is installed beside it), else `/var/run/docker.sock`. The compose file and the
recovery actor mount the host socket at `/var/run/docker.sock` inside the agent.
The agent reports the engine it found (Docker or Podman), its version and its engine
mode (rootful or rootless) on `register` and in the `runtime_engine` readiness check;
finding an engine is not a claim that any capability works on it. Nonempty `DOCKER_CONTEXT`, `DOCKER_TLS`, `DOCKER_TLS_VERIFY` or
`DOCKER_API_VERSION` overrides are rejected instead of silently ignored. A saved
non-default Docker CLI context is also rejected: an operator who switched context
expects it honoured, and the agent cannot do that, so it refuses rather than silently
talking to another engine. Environment configuration is read once per agent process;
restart the agent after changing it.

Image mutations run independently of the control-plane connection. Progress is a
single replaceable snapshot (at most 1,024 bounded layer IDs contribute), and a
pull becomes ready only after the stream ends successfully and image inspection
confirms its ID and size. Dropping an observer does not stop the mutation; its
wall-clock budget still applies. Terminal catalog results replay on reconnect; a coalesced pending set retries on
heartbeats if the connection remains attached but its channel fills. Image workers
never wait for that channel. Assignment preparation is retained through
`session_start`: the runner waits for verified success, fails on preparation errors
and can stop observing promptly if the session is cancelled. API-prepared assignment launches
require the image to be present locally, so they cannot bypass an uncertain API pull. Local images are
reused without a registry request. Removal checks running and
stopped container references, uses non-forced deletion, avoids parent pruning and
verifies that the requested reference is absent. External tools can still race
host mutations; the daemon's own conflict checks remain the final guard.

Pull credentials come from the agent's existing Docker login configuration
(`DOCKER_CONFIG/config.json`, otherwise `$HOME/.docker/config.json`). Inline auth
and installed Docker credential helpers are supported. Helpers retrieve credentials
only; pull/build/removal never invoke the Docker engine CLI. Credential errors are fixed messages
and never include credential contents. A host-side login must be made available
inside the agent just as it was for the previous containerized CLI.

Mutation intents are synced under `<NODE_SECRET_PATH>.runtime-images` before an
engine mutation. Keep this directory with the node's persistent identity. Each
reference has a persistent lock file and, while uncertain, a JSON intent containing
the reference, engine socket and original removal ID. Transport loss, a deadline
or an ambiguous engine failure leaves the intent intact. The lock is held for an
operation's whole life, so the next operation on that reference, in this agent or
the one that replaces it, finds an intent only when nothing drives it any more. It
retires an interrupted pull, reusing a present image and pulling only when the tag
is absent, and settles an interrupted build against the engine (below). An absent
reference resolves an uncertain removal. A removal whose reference is still present
is not repeated, because a changed target cannot authorize deleting its
replacement, and neither is a removal or build recorded against another engine
socket: those fail with `image operation outcome unknown`.

Installation metadata, image environment, engine storage information and live
container mounts are read through the same runtime API. Quasar does not infer a Compose
project from labels or container names. The configured image reference and the running image ID remain
separate facts.

Docker mount sources and its storage root are **daemon-host paths**. A containerized
agent must map them through its own inspected mounts before accessing the backing
filesystem. Matching path strings alone are not evidence of a shared directory;
nested mounts may hide a parent bind. An unresolved disk-space check retains the
existing logged, fail-open behavior and never substitutes free space from an
unrelated agent filesystem.

Both tracked-home GC and the throwaway-home sweep inspect mounts from all live
containers, including workloads not owned by Quasar. A foreign mount of the home,
a child directory or a parent directory protects that data. The agent's own mounts
provide namespace mapping; its shared home-root bind does not by itself prevent
all cleanup. Unavailable or incomplete runtime inspection, an unknown path mapping,
or an unavailable in-process session-reference set defers deletion. Tracked-home GC
confirms only homes actually removed or already absent. Liveness is a point-in-time
observation; this does not lock other container managers against concurrent changes.

The explicit NVIDIA host-path check uses an API-managed diagnostic helper. Its
read-only bind names a **Docker daemon-host** directory, while the fresh marker is
written through the agent's existing mount. The helper must read that marker and
exit successfully before the path is accepted. It never creates the host directory,
pulls an image implicitly, or falls back to the Docker CLI after an API error.

Helper operations retain their identity and cleanup state in the `helpers`
subdirectory of `<NODE_SECRET_PATH>.runtime-images`. Preserve that directory with
the node identity. Recovery verifies the original owner, operation, requested
configuration and immutable container ID before continuing. A missing response is
not proof that Docker rejected a request; an uncertain operation blocks a fresh
probe until it can be reconciled. Reconciliation errors separately report missing
resources, access failures or engine unavailability without treating them as proof
that an uncertain mutation was rejected. Stopped helpers retain final logs and exit evidence
before explicit removal. Cleanup never requests volume deletion. Dropping an
observer or disconnecting the control plane does not terminate a helper.
An explicit stop request is recorded separately so recovery can finish it after a
restart. Final results and completed-operation records prevent a disconnected
caller from accidentally repeating an already completed operation. Each output
stream retains up to 4 KiB of raw log bytes while consuming the stream to its end;
requests that cannot leave room for the final evidence are rejected before create.

Managed builds keep the classic builder (`version=1`, equivalent to the previous
`DOCKER_BUILDKIT=0`), cache enabled, successful intermediate containers removed and
failed intermediate containers retained. No BuildKit backend is introduced. The
one-hour job deadline covers the existing HTTPS context download and extraction,
local context packaging, upload and build. Existing source allowlisting, archive
limits and link/path rejection remain in place. Root `.dockerignore` rules filter
the uploaded tar, including ordered negation and recursive wildcards; the selected
Dockerfile and `.dockerignore` remain available to the builder. Ignore files are
bounded to 1 MiB and individual patterns to 64 KiB. The owned temporary tar streams
in 64 KiB chunks; classic progress is coalesced and local failure diagnostics retain
only a 4 KiB tail. Raw build output never becomes a wire error. Registry logins,
including credential-store enumeration, are supplied for private base images.

A build becomes ready only when inspection confirms the unique
`io.quasar.build-operation` label written by that request. The intent also records
a fingerprint of the packaged context, Dockerfile, tag and build arguments. After
an interrupted build (a replaced agent, a broken response, a spent deadline) the
next operation on that tag settles the intent. The matching label proves
completion, and a matching request fingerprint reuses that result. An old image or
an absent tag proves nothing, and neither does an intent recorded against another
engine socket, so the intent is retired and the next build builds the image again; the classic builder stops a build whose client has gone. A
definitive build failure clears its intent and permits a corrected retry. Deadline
expiry or observer cancellation does not promise daemon rollback or intermediate
cleanup.

An empty or truncated record file (an agent killed while writing it) is retired by
the next operation on that reference or by the startup sweep; the agent logs
`image-record-unreadable-retired`. An oversized file, or a record this agent does
not understand, is left for an operator: operations on that reference fail with
`image operation failed; inspect node-agent logs` until it is cleared with the
agent stopped.

If observation cannot resolve a removal intent, or a removal recorded against another
engine socket, an operator must confirm that the old engine operation has finished
before clearing that specific JSON intent with the agent stopped. Do not remove the
`.lock` files or clear the entire directory while work might still be active. A
daemon restart is one way to establish that no old request remains; it is not
performed automatically. This conservative recovery path preserves uncertainty
across agent restarts without adding a compose setting.

### Library drives: names and aliases (admin setting, not an env var)

A library drive is one directory on a host that each assigned user gets a folder of
(`/v1/admin/library-drives`; rules in `protocol/control-api.md` "Library drives"). Quasar keeps a
drive's directory out of every app by comparing paths as written. It follows no symlink and cannot
see that two paths lead to the same place, so the names are yours to get right.

Before you declare a drive:

1. Wait until the host has no session, a parked (Hot Loading) one included, and no app container
   still shutting down. A container that started before the host's first drive is judged only by the
   names it was given.
2. Declare the directory by its real path, not a symlink.
3. Find every other path on the host that leads to it or to part of it (a symlink, a second mount of
   the same disk, a pooled path beside the path on one disk) and declare each as an **alias**. Look
   at each one on the host first: a wrong alias protects nothing, and Quasar cannot tell.

An app with a mount under a name you did not declare gives everyone who uses that app every user's
folder on the drive.

- Aliases can be added and removed later (`add_aliases`, `remove_aliases` on the `PATCH`), but not
  after the drive is deleted: add missing ones first.
- A host holds at most 64 names: the roots and aliases of its drives, deleted but not released ones
  included. Removing an alias frees its name; releasing a deleted drive frees its root and aliases.
- While any host has a drive, declared or deleted and not released, two more rules hold for the
  mounts of every app and runtime preset, enabled or not. A mount's source may not be under another's
  that is read-write (`mount_under_mount`), and may not be in a host's homes root or be a read-write
  directory that contains one (`mount_overlaps_homes`). Declaring the first drive is refused until
  the mounts pass; the message names the app or preset and both paths.
- When a host refuses a drive over one of these names, the activity log has a `library_drive.refused`
  row with the drive the name was declared on, the path and the reason. For an alias of a declared
  drive, remove the alias. For a root, or an alias of a deleted drive, delete that drive and release
  it. Disabling a drive frees no name.

### Runtime endpoint, migration and recovery

For an existing host, the socket mount remains unchanged; a host using the default
socket needs no compose change. Podman's Docker-compatible socket is found without
configuration; Podman and rootless engines are experimental engine profiles until the
RH-07 acceptance map proves them (`runtime_engine` says which profile a host runs).

Every application, helper and audio journal records the endpoint it was written
against. Changing `DOCKER_HOST` is safe while every record is terminal (`Completed`):
those records are proof that no container of that operation remains, and they are not
touched. A non-terminal record written against the previous endpoint cannot be
reconciled through the new one. For an application record that means boot refuses to
start (`runtime-application-retirement-pending`, exit and supervisor restart) rather
than guess whether a container on the old engine still holds a managed home. A
non-terminal diagnostic-helper or audio record only logs
`runtime-diagnostic-recovery-pending` / `runtime-audio-retirement-pending` and stays
unresolved; the agent still registers, and later maintenance keeps retrying it.
Recovery in either case is to restore the previous `DOCKER_HOST`, let one boot retire
the records, and switch again.

At boot, after discovering the engine, the agent first retries journalled diagnostic
helper cleanup, then retries journalled application cleanup and retires every
non-terminal application record, then retires journalled audio sidecars, and only
then performs the legacy sweep of owner-labelled pre-API `quasar-sess-*` containers.
Application retirement is fail-closed: when it cannot be proven the agent exits
before touching audio, the legacy sweep or the control plane, and the supervisor
restarts it. Diagnostic and audio recovery failures are logged and retried by later
maintenance; an unresolved legacy removal is logged and retried on the next boot.
Foreign or unlabelled containers, user homes, and the node identity are never
touched.

To return to a known-good image, use `deploy/redeploy.sh` or Compose with the
previous agent tag. Data and identity remain in the agent data volume and home roots.
One caveat, live-verified during the #239 acceptance: an agent build older than the
#239 fix refuses to boot while any journal — even a `Completed` one — was recorded
against a different `DOCKER_HOST`. Before rolling such a host back after an endpoint
change, remove the `Completed` records under `<node-secret>.runtime-images/
{applications,helpers}/` whose `socket` is not the endpoint the older agent will use;
they are terminal evidence with nothing left to reconcile. Leave every non-terminal
record in place.
Runtime journals under `<node-secret>.runtime-images/` are read by every RH-01 agent
build (unknown fields are ignored); a pre-RH-01 agent does not read them and retires
owner-labelled containers by name prefix at boot as it always did.

For a future rootless configuration, the API endpoint is the socket visible inside
the agent, while bind-mount source paths belong to the daemon host. Socket access,
subordinate UID/GID mappings, supplementary groups and persistent-home ownership
must all agree; a successful connection proves none of the GPU/input/network
requirements. Do not recursively change home ownership or relax device/security
requirements merely to make a connection work. Podman and rootless certification
remain separate milestones.


Read in `node-agent/src/session/container.rs` / `audio.rs`. What an app container
runs (image/args/env/mounts/gpu) is the app's catalog `runtime_spec`, not an env var.

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_CONTAINER_RUNTIME` | retired (#239) | Ignored. If set, startup emits `runtime-cli-knob-retired`; select the engine only with `DOCKER_HOST`. |
| `DOCKER_HOST` | the first existing default socket (below) | The endpoint knob. A `unix://` absolute path to the engine socket, mounted and accessible inside the agent; the default compose file mounts the host socket at `/var/run/docker.sock`. TCP, SSH, Docker contexts, TLS overrides and forced API-version overrides are rejected. |
| `CONTAINER_HOST` | unset | Podman's name for `DOCKER_HOST`, with the same rules. Setting both to different endpoints is refused as ambiguous. With neither set the agent uses the first of `/var/run/docker.sock`, `/run/podman/podman.sock`, `$XDG_RUNTIME_DIR/podman/podman.sock`, `$XDG_RUNTIME_DIR/docker.sock` that exists. |
| `QUASAR_CONTAINER_NETWORK` | `none` | Host-wide fallback `--network` for app containers, applied only when the app itself states none. **Prefer the per-app knob below** — the network is an app requirement, so setting it here to fix one title (Steam sign-in/downloads) opens the network for every app on the host. Accepted: `none` \| `bridge` \| `host`; anything else fails the session with a named error rather than being handed to the runtime. **This is the only place `host` can be selected**, deliberately: it is set by the operator of one specific machine and travels nowhere. `--network host` removes the container's network namespace — the app then reaches every service on host loopback (control plane, Postgres, any admin-only port) and can bind host ports — so it is a host-administration decision, not an app property. |
| *(per-app)* `runtime_spec.network` / preset `network` | inherit | Not an env var — the per-app container network (first-run experience §S2). Resolved at launch as **app `runtime_spec.network` → its runtime preset's `network` column → `QUASAR_CONTAINER_NETWORK` → `none`**. Accepted at every layer: `""` (inherit) \| `none` \| `bridge`. **`host` is refused here even though the env knob above accepts it** — these values are portable (a preset is materialized from a catalog image manifest authored elsewhere), so an app-authored `host` would dissolve container network isolation on every host that installs the image. A rejected value is a 400 from the admin preset API, a failed image install from a manifest `runtime` block, a failed launch from an app's `runtime_spec`, and a failed session at the agent. Steam's catalog image declares `bridge` because its first boot must download `steamui.so` — without it the app clean-exits and the session surfaces as "media path interrupted" (#463). |
| `QUASAR_APP_PUID` | unset | Run-as **user** id for app containers, forwarded as `PUID` (not docker `--user`, which would bypass the images' root init). The quasar-images base entrypoint starts as root, then drops to `PUID`/`PGID`. Unset ⇒ image default (unchanged). Unraid convention: `99`. An app-catalog `PUID` in the app's `runtime_spec.env` overrides this host default. |
| `QUASAR_APP_PGID` | unset | Run-as **group** id for app containers, forwarded as `PGID` (see `QUASAR_APP_PUID`). Unraid convention: `100`. |
| `QUASAR_APP_ENGINE_GROUPS` | set by the agent | **Not an operator knob**: an agent→image contract (#428). Comma-separated numeric gids the image entrypoint adds to the app user before dropping to `PUID`/`PGID`, because that drop (`setpriv --init-groups`) discards every `--group-add`. The agent sets it only on **rootless Docker**, to `0`: with no per-container id mapping there, gid 0 inside the container is the Quasar account's group, the one host preparation grants the session's input and DRM nodes to by ACL. Unset on rootful Docker and both Podman modes (rootless Podman maps the app user onto the Quasar account with keep-id instead). A value set by a catalog app or preset is removed before launch. On rootless Docker the agent also drops a `--group-add` of the overflow gid (65534), which is how an unmapped host group appears inside and grants nothing. |
| `QUASAR_HOMES_FREE_SPACE_FLOOR_GIB` | `5` | Free-space floor, in GiB, for the storage readiness checks (#253). Below it `homes_free_space`, `template_free_space` and `image_free_space` report `warn` with the fix; `homes_free_space` reports `fail` only when the homes filesystem is exhausted (no bytes available to an unprivileged writer), and the other two never fail. One knob for all three roots. Unset, empty, unparsable or `0` ⇒ the default of 5, so a typo never silences the warning. The companion `homes_root_writable` check has no knob: it creates a test home under `QUASAR_HOME_ROOT` as the agent, hands it to `QUASAR_APP_PUID`/`PGID`, writes into it as that identity and removes it every refresh. |
| `QUASAR_APP_SHM_SIZE` | `1g` | `--shm-size` for app containers. Docker's 64 MB default breaks Chromium-embedding apps (Steam's UI renders black/flashing on failed GPU command buffers). shm is tmpfs — allocated on use, so the roomy default is free for small apps. |
| `QUASAR_APP_STOP_TIMEOUT_SECS` | `10` | Graceful-stop window for app containers: session teardown asks the runtime API to stop with SIGTERM, then SIGKILL after N seconds before the force-remove backstop, so apps can exit cleanly (Steam otherwise marks its install unclean and re-verifies every executable checksum on the next launch, ~9 s). `0` restores kill-only teardown. Well-behaved apps exit on TERM immediately, so the window costs nothing for them. A session end has 90 s in all (`agent-api.md`, "The teardown bound"), and two stops of this length plus 12 s are kept back from it: above 24 s the wait for a Steam game's exit cloud sync gets shorter, from 39 s it gets none, and the forced container stop at 90 s can cut the window itself short. |
| `QUASAR_SWAP_APP_READY_TIMEOUT_MS` | `45000` | How long a quick-switch (session app swap) waits for the **replacement app** to actually present a frame before rolling back. The swap is serialised (2026-08-05): the outgoing app container is stopped and reaped first — both generations bind-mount the same managed home, and a second instance of a home-locking app (Steam) hands off to the first and exits 0 — so this budget covers container start + app startup, not just a first frame. Generous by default because a Steam-derived image needs 4.5–10.6 s just to reach its ready gate (#384) and a cold image pull is on top. A separate, fixed 20 s budget covers the earlier compositor-startup phase. Non-numeric or `0` ⇒ the default (a typo must not make every swap fail instantly). Raise it for very slow titles; lowering it only makes rollback happen sooner. |
| `QUASAR_APP_MOUNT_ALLOW` | unset (managed-home root only) | Comma-separated list of host directories an app's `runtime_spec.mounts` / preset `mounts` may bind on **this** host, each optionally suffixed `:rw` (default read-only, and an entry's `:ro` is honoured verbatim). The managed-home root (`QUASAR_HOME_ROOT`, or the per-host root pushed from Admin → Hosts) is always allowed read-write and needs no entry, so the shipped catalog — whose images mount nothing else — works with this unset. Enforced by the node agent at assign and at app swap, because it is the agent that spawns the container and a mount string originates in a manifest authored on another machine; a mount naming anything else fails the assign with `session-assign-rejected` and nothing is spawned. A **deny list beats this allowlist**: `/`, `/proc`, `/sys`, `/dev`, `/etc`, `/root`, `/boot`, `/run`, `/var/run`, `/var/lib/docker` (and the other container-runtime state dirs), `/lib/modules`, any directory containing a container-runtime socket, and any source containing `..` are refused whatever is listed here — binding any of them hands the session the host daemon and therefore host root. Sources are matched component-wise, so `/opt/games` does not allow `/opt/gamesecret`. The control plane applies the same deny list at image install and at admin preset writes (400), but that is a second line only: the host decides which of its own paths a session sees. On an owned install, set it on the seed or with `reconfigure` ("Agent variables" below). A Steam library scan reads a Steam app's declared mounts only when they are in this list, and always read-only. A library drive's directory needs an `:rw` entry here ("Library drives: preparing the host" below). |
| `QUASAR_APP_PRIVILEGE_OPTOUT` | `allow` | Whether this host honours an app's `runtime_spec.no_new_privileges: false` and `runtime_spec.systempaths_unconfined: true` (both rows below). `deny` ignores both, keeping `no-new-privileges` on and `/proc`/`/sys` masked, and logs `token="app-privilege-optout-denied"` — for an operator running a catalog they do not author. It is not the default because the shipped catalog needs both (Steam re-escalates via `sudo`, KDE needs an unmasked `/proc` for `bwrap`), so denying by default would break the default library out of the box; an unrecognised value warns and stays permissive rather than silently hardening a working host. |
| `QUASAR_APP_SECCOMP` | `unconfined` | Seccomp profile for app containers. Docker's builtin profile denies unprivileged user-namespace creation, which Steam's pressure-vessel (bwrap) requires — hence the GOW/Wolf-style `unconfined` default. `default` restores Docker's builtin profile; any other value is passed as a profile path. |
| `QUASAR_APP_APPARMOR_PROFILE` | unset (auto) | AppArmor profile for app containers, on hosts that enforce AppArmor (#76; an SELinux host gets no `apparmor=` flag whatever this says). Unset ⇒ the agent uses the scoped **`quasar-app`** profile (`deploy/apparmor/quasar-app`) when the host has it loaded, and `unconfined` when it does not — Docker's `docker-default` denies the mounts Steam's pressure-vessel and Flatpak's `bwrap` perform inside their user namespace, so plain `docker-default` is not an option. Loading the profile needs root **on the host** and the agent never does it: `sudo apparmor_parser -r -W <compose dir>/apparmor/quasar-app`, which `deploy/enroll-host.sh` runs at enrollment. The agent reads the loaded-profile list through the `/sys/kernel/security` bind in `deploy/docker-compose.yml`; without that mount it cannot tell and stays unconfined. Set to `unconfined` to force the pre-profile behaviour for a title the profile breaks, or to another profile name your host loads itself (asserted, not verified — a name that is not loaded makes the container runtime refuse every launch). Reported on the host's readiness card as `app_apparmor_profile`. |
| *(per-app)* `runtime_spec.no_new_privileges` | `true` | Not an env var — an additive boolean key in an app's `runtime_spec` (admin app catalog). `false` drops `--security-opt no-new-privileges` for that app only: upstream GOW desktop images (e.g. `ghcr.io/games-on-whales/xfce`) `sudo` inside their startup scripts, which the flag turns into a container exit 1 — the session then streams the bare (black) compositor. Leave the default for everything else. A host can refuse this opt-out with `QUASAR_APP_PRIVILEGE_OPTOUT=deny`. |
| *(per-app)* `runtime_spec.systempaths_unconfined` | `false` | Not an env var — an additive boolean key in an app's `runtime_spec` (admin app catalog). `true` adds `--security-opt systempaths=unconfined` for that app only, unmasking `/proc`/`/sys` paths Docker hides by default. Needed for desktop-session images (KDE Plasma with a user Flatpak install): Flatpak's sandbox helper (`bwrap`) mounts a fresh `/proc` inside the app's own mount namespace, which Docker's masked paths block even with `seccomp=unconfined` already set — `flatpak install` works today, `flatpak run` does not without this (live-verified 2026-08-13). Leave the default off for everything else. A host can refuse this opt-out with `QUASAR_APP_PRIVILEGE_OPTOUT=deny`. |
| *(per-app)* `runtime_spec.mounts` / preset `mounts` | `[]` | Not an env var — the host paths an app binds. Both the control plane (image install, admin preset write) and the node agent vet them; what a given host actually permits is `QUASAR_APP_MOUNT_ALLOW` above, which is default-deny apart from the managed-home root. |
| *(per-app)* `runtime_spec.direct_display` | `false` | Not an env var — an additive boolean in an app's `runtime_spec`. `true` means the image can run its desktop directly on a monitor, so it may be a host's console app. A console session runs only such an app (see "Direct display" below). |
| *(per-app)* `runtime_spec.on_app_exit` | `fail` | Not an env var — an additive string key (`"fail"` \| `"keep"`) in an app's `runtime_spec` (admin app catalog). App-liveness: policy for a steady-state app-container exit (crash, OOM, or a clean quit), detected through runtime-API observation by immutable container identity. `fail` (default) ends the session — a dead app streaming a stale frame forever is the bug this closes. `keep` logs the exit and lets the session continue; set it explicitly on catalog rows whose app legitimately exits mid-session (e.g. a console/local_only desktop process). A container torn down by Quasar itself (session stop, launcher↔game swap) is never misclassified as an app exit either way. |
| `QUASAR_GPU_NVIDIA` | unset → detected from the GPU vendor | `1`/`true` → NVIDIA passthrough (CDI, or `--gpus all` on a rootful Docker without an NVIDIA CDI device) and the whole `/dev/dri`; `0`/`false` → each render node and each card node mknod-only (AMD/Intel, see "Streamed sessions beside a console"). |
| `QUASAR_NV_LIB32_PATH` | unset (auto-detect) | #375: host directory holding the **32-bit** NVIDIA driver libs (e.g. `/usr/lib` on unraid), bind-mounted read-only into NVIDIA app containers at `/opt/quasar/nvidia-lib32` so native 32-bit Linux titles resolve `libGLX_nvidia.so.*` (the container ships only 64-bit driver libs; the container toolkit/CDI spec never injects 32-bit). Must be empty or an absolute path. Empty ⇒ the agent auto-detects at startup via a short-lived probe container that globs the host `/usr` (`busybox`/`alpine`), and failing that falls back to the `lib32/` half of the Quasar-provisioned driver volume (`QUASAR_NVIDIA_DRIVER_VOLUME`) — which reuses this exact mount mechanism, just pointed at the volume's host path; if both fail (no network on a locked-down host), set this explicitly. Also a per-host `nvidia_lib32_path` admin knob (live-class); the override wins over auto-detect. **NVIDIA-only** — inert on VA/AMD hosts. Requires the quasar-images `ld.so.conf.d` entry for `/opt/quasar/nvidia-lib32` (the mount deliberately avoids GOW's `/usr/nvidia` driver-volume path — upstream GOW images' cont-init treats that as a full driver volume and exits 1 when it isn't one). |
| `QUASAR_NVIDIA_DRIVER_HOST_PATH` | unset → automatic Docker mount discovery | Advanced recovery escape hatch for the **host** directory already mounted at `/opt/quasar/nvidia-driver` inside the node agent. Unset preserves named-volume discovery and injection. A non-empty value takes precedence and must be an absolute directory other than `/`, without parent traversal, commas or control characters. It does **not** create or change the agent's mount. Quasar writes a temporary nonce inside that mount and verifies the same nonce through a read-only Docker sibling bind before provisioning and before app launch; a missing, wrong or unverifiable path blocks injection and appears as `nvidia_driver_mount` readiness, without silently falling back. The check uses the existing `QUASAR_PULSE_IMAGE` (the generated Compose supplies the agent image), requires that image locally and never pulls it; a custom stack with no discoverable container identity must supply that image too. Checks retry after transient failure, and temporary markers/helper containers are cleaned up. Recreate the agent after changing this setting. For a named volume, its Docker-reported `Mountpoint` is a possible override, but leaving discovery enabled is preferred because that path can change with Docker's data root. |
| `QUASAR_NVIDIA_DRIVER_VOLUME` | `1` (on) | First-run S1: Wolf-style **NVIDIA driver-volume auto-provisioning**. When the host readiness probe reports the NVIDIA graphics gap (no EGL vendor json / no `libnvidia-eglcore` / no 32-bit GL — the CUDA-only install of #462) the agent downloads `https://download.nvidia.com/XFree86/Linux-x86_64/<ver>/NVIDIA-Linux-x86_64-<ver>.run` for the **loaded kernel-module version** (`/sys/module/nvidia/version`), runs it `--extract-only` (**never** `--install`; nothing is written outside the volume), and populates the named volume `quasar-nvidia-driver` (`lib64/`, `lib32/`, `glvnd/egl_vendor.d/10_nvidia.json`, `egl_external_platform.d/`, `vulkan/icd.d/nvidia_icd.json`, `gbm/`, `ld.so.conf.d/`, `manifest.json`). Precedence: a host with its own graphics driver (CDI injection) **never** provisions. Re-provisions when the host driver version changes; concurrency-guarded by a lockfile in the volume. After a successful provision that closed an **EGL** gap the agent restarts itself (the dynamic loader latches `LD_LIBRARY_PATH` at exec); a 32-bit-only gap takes effect on the next session launch with no restart. Progress is reported on the readiness card as the additive `provisioning` status and logged on the `quasar.nvidia_volume` tracing target. **A virgin NVIDIA deploy therefore logs an INFO `vulkan-codec-plan-pending-driver-volume` line on its first boot** — the Vulkan ICD isn't visible to the GStreamer registry scan until the volume is provisioned — and only re-probes as the healthy `vulkan codec plan: h264=vulkan, …` line after the self-restart above; a WARN `vulkan-codec-plan-degraded` on a **later** boot (volume already adopted) means a codec's vulkan element is genuinely missing from the image and is worth investigating. The volume carries **vendor libraries only** — the installer's own vendor-neutral glvnd dispatch copies (`libEGL.so.*`, `libGLdispatch.so.*`, `libGL.so.*`, `libGLX.so.*`, `libOpenGL.so.*`, `libGLESv*.so.*`, `libOpenCL.so.*`) are deliberately excluded, because with the volume on `LD_LIBRARY_PATH` they shadow the image's libglvnd and NVIDIA's legacy pre-glvnd `libEGL.so.<ver>` wins the `libEGL.so.1` SONAME, stripping `EGL_EXT_device_enumeration` and panicking the compositor. Vulkan AV1 was live-validated with a provisioned 610.57.04 volume on RTX 5090. The agent establishes EGL vendor, external-platform, GBM and Vulkan ICD discovery paths together; an ad-hoc `docker exec gst-inspect` does not inherit those process-internal settings and can misleadingly report a missing encoder. See [the driver comparison](reports/2026-09-06-av1-vulkan-driver-comparison.md). Set `0` (or `false`/`no`) to keep the manual remediation path — appropriate for an air-gapped or bandwidth-capped host, or one that mirrors drivers internally. The generated Compose includes the driver volume. Without that mount the agent reports the gap and cannot provision driver libraries. **Safety rails (#475–#478):** the trigger is **file presence only** — the runtime EGL self-test can turn the readiness card red but can never start a download or the self-restart, so a slow/timed-out/killed self-test on a healthy host does nothing (a timeout is `Indeterminate`, not "broken"); the installer's sha256 is **verified before the `.run` is executed** — first against `REVIEWED_DRIVER_DIGESTS` in `node-agent/src/nvidia_volume.rs` (reviewed digests compiled into the agent; the only control that covers a *first* provision — see `docs/third-party-pins.md`), then against the per-host pins in `driver-digests.json` inside the volume, which refuse a changed digest for an already-accepted version (delete that file, or the volume, to re-pin; a **corrupt** pin file is itself a refusal, never an empty pin set). A version with neither pin is accepted on trust and pinned (WARN `drvvol-trust-on-first-use`) unless `QUASAR_NVIDIA_DRIVER_TRUST_ON_FIRST_USE=0`, which refuses it with a message naming the staging and opt-out routes; a `statvfs` preflight refuses to start without ~3 GiB free in the volume's filesystem (the download plus the extracted tree land in the docker data root); scratch is removed on every exit path; and repeated **failures** back off (5 min doubling to a 6 h cap, tracked in `.provision-attempts.json`, reset on success or on a driver-version change) so an agent crash-looping for an unrelated reason cannot become a download loop. |
| `QUASAR_NVIDIA_DRIVER_RUN` | unset | Absolute path to an **operator-staged** NVIDIA `.run` installer inside the agent container, used instead of downloading one. The air-gapped hatch, and the answer to a driver version this agent carries no reviewed digest for: the file is the operator's to vouch for, so no reviewed digest is required (one that exists is still enforced, and a mismatch refuses). The file is copied into the volume's scratch before it is hashed, so it cannot be swapped between the check and the execution; its sha256 is then pinned per host exactly as a downloaded one is. Inert unless `QUASAR_NVIDIA_DRIVER_VOLUME` is on and the readiness probe reports the graphics gap. |
| `QUASAR_NVIDIA_DRIVER_TRUST_ON_FIRST_USE` | `1` (on) | Governs what happens when the agent has **no** reviewed digest for a driver version and this host has **no** pin for it. On (the default) the agent executes the downloaded `.run`, accepting whatever the pinned origin returned over TLS, and pins that digest for the version from then on — every later fetch must match it. NVIDIA publishes no digest to review against, so refusing here would break first provision on exactly the CUDA-only hosts this feature exists to rescue. The payload is a shell script that runs with the agent's privileges (host networking, `NET_ADMIN`, devices, the docker socket), so it is logged at WARN with `token="drvvol-trust-on-first-use"`. Set `0`/`false`/`no` to refuse instead — the right posture once `REVIEWED_DRIVER_DIGESTS` covers the drivers you run (`docs/third-party-pins.md`), or when `QUASAR_NVIDIA_DRIVER_RUN` stages the installer. |
| `QUASAR_CUDA_RUNTIME` | `1` (on) | #545: **runtime provisioning of the CUDA userspace (NVRTC)** into `cuda/` inside the same `quasar-nvidia-driver` volume. This is what registers `cudaconvert` / `cudaconvertscale` / `cudascale` / `cudacompositor`, and therefore what makes the per-session **NVENC fallback** (`nvcuda<codec>enc`, taken when a codec's Vulkan knob is off or its Vulkan element is missing) able to build a pipeline at all. It exists because `libnvrtc` is CUDA *toolkit* userspace, not driver userspace — no driver `.run` contains it, so `QUASAR_NVIDIA_DRIVER_VOLUME` cannot produce it — and carrying that one ~115 MB library was the entire reason a separate `quasar-nv` image lineage existed. The agent downloads NVIDIA's **pinned** redistributable (version + published sha256 are compile-time constants in `node-agent/src/cuda_runtime.rs`; unlike the driver `.run`'s trust-on-first-use pin this is verified on the very first provision), places only `libnvrtc*.so*` + `libnvrtc-builtins*.so*` (never the `*_static.a` archives, never `lib/stubs/`), runs `ldconfig -n` for the SONAME links, and creates the **unversioned `libnvrtc.so` symlink** that `gstcuda` dlopens — the trap `Dockerfile.nv` documented and #384 rediscovered. Own manifest keyed on the **NVRTC version**, own lock and own backoff counter, in a sibling directory of the driver's `lib64/`, so a driver re-provision (which clears `lib64/`+`lib32/`) leaves it alone. **Driver gate:** only fetched when `/sys/module/nvidia/version` is **r580 or newer** — CUDA 13 NVRTC needs that, and a *failing* NVRTC is worse than an absent one (the four elements would register and then break a live session). **Every failure path is soft:** refusal, download failure and `0`/`false`/`no` all leave the host exactly as the universal image finds it — no `cuda*` elements, Vulkan encode (the NVIDIA default) unaffected — and none of them can block registration or a launch. Logged on `quasar.cuda_runtime` (and `quasar.artifact` with `artifact="cuda-nvrtc"` for the download); grep `token="cudart-provision-failed"` or `token="cudart-ld-library-path-missing"` when the elements are missing. If the libraries land after the process has already scanned the GStreamer registry, the agent restarts itself once (`token="cudart-agent-restart-scheduled"`) — plugin features are registered at scan time and cannot be added in place. That restart waits until the agent holds no sessions, for up to 12 h (`token="cudart-agent-restart-never-idle"` if it never is, and the elements register on the next start); from the moment it goes ahead, new session assignments are refused with `agent restarting to finish host setup` (#388). |
| `QUASAR_CUDA_RUNTIME_DIR` | unset | Air-gapped escape hatch for `QUASAR_CUDA_RUNTIME`: an absolute path to a directory that already holds `libnvrtc*.so*` (e.g. unpacked from NVIDIA's redistributable by hand, or copied out of a CUDA install). The agent uses it as the **source** — no download, and no digest check, since the operator staged it — and otherwise does exactly the same placement. It is a source and not a destination on purpose: `LD_LIBRARY_PATH` is latched at `execve`, so a hatch that merely *named* a directory would also need a compose edit and would fail silently without one; copying into the volume reuses the path compose already sets. The r580 driver gate still applies (a pre-staged CUDA 13 NVRTC is just as unusable on an older driver). |
| `LD_LIBRARY_PATH` | set by `docker-compose.nvidia.yml` | Prefixed with `/opt/quasar/nvidia-driver/lib64` **and** `/opt/quasar/nvidia-driver/cuda/lib64` **unconditionally** on NVIDIA hosts (driver userspace and runtime-provisioned NVRTC respectively — see `QUASAR_CUDA_RUNTIME`). Safe when the driver volume is empty — a nonexistent/empty directory in `LD_LIBRARY_PATH` is inert. It must come from compose rather than the agent process because glibc latches the value at `execve`; `setenv` at runtime changes nothing about `dlopen`. Any operator value from `.env` is appended after it. |
| `QUASAR_PULSE_IMAGE` | follows the agent image | Image for each session's audio sidecar (PipeWire speaking the PulseAudio protocol, started with the config baked at `/etc/pipewire/quasar-session.conf`). Compose defaults it to whatever `QUASAR_AGENT_IMAGE` (or the legacy `QUASAR_NODE_IMAGE`) resolves to, on every host: a sidecar from another lineage, or an agent image from before #392, has no PipeWire and silently mutes every session. |
| `QUASAR_APP_DISPLAY_ENV` | on | #384: inject the session's display mode (resolution + refresh) into every app container as env — see the injection note below. `0`/`false`/`no` injects nothing, so an app that cannot read the Wayland output falls back to its **image default** and the selected profile has no effect inside the container (the #384 bug, kept as an escape hatch). The session trace records `app_display.source = "disabled"` when off. |
| `QUASAR_APP_GAMESCOPE_ENV` | on | #384: also emit the `GAMESCOPE_WIDTH`/`GAMESCOPE_HEIGHT`/`GAMESCOPE_REFRESH` compatibility shim. `0`/`false`/`no` emits only the `QUASAR_STREAM_*` contract — set it once every app image reads those. Ignored when `QUASAR_APP_DISPLAY_ENV` is off. |

The agent also **injects** the session's **display mode** into every app container
(#384): `QUASAR_STREAM_WIDTH`, `QUASAR_STREAM_HEIGHT`, `QUASAR_STREAM_FPS` (the
generic contract images should read) plus `GAMESCOPE_WIDTH`, `GAMESCOPE_HEIGHT`,
`GAMESCOPE_REFRESH` (a shim for images that only read gamescope's own variables —
a runtime `-e` overrides the image `ENV`, so it works without an image rebuild).
The compositor's `wl_output` already advertises the mode, but an app that never
reads the Wayland output — most importantly a **nested gamescope**, which sizes its
virtual output from `-W/-H/-r` — has no other way to learn it, and would otherwise
render at its own baked default and be upscaled into the stream. An app-catalog
`runtime_spec.env` entry **wins per key**, so an app deliberately pinned to a mode
keeps it. The launched values (and which of these three sources supplied them) are
reported in the `session.effective_media` trace event as `app_display`, visible in
the admin session detail and the diagnostic bundle.

The agent also **injects** three PulseAudio env vars into every app container it
launches (not operator knobs — they point at the per-session sidecar):
`PULSE_SERVER` (the sidecar's Unix socket), `PULSE_COOKIE` (the shared auth
cookie), and `PULSE_SINK=quasar_output` (the session's baked-in null-sink, so a
client picking a sink by name routes to it). `PULSE_SINK` is only defaulted when
the app's catalog `runtime_spec.env` does not already set one.

A derived Steam game tile (its `STEAM_STARTUP_FLAGS` carry `-applaunch <appid>`) also
gets `QUASAR_LAUNCH_HELPER` and `QUASAR_LAUNCH_SOCKET`: the launch helper the agent
copies into its runtime directory at start-up, and a per-session socket, both mounted
read-only. The helper reports the game's launch state there, which the agent puts on
`session_metrics.app_launch_state` and the `app.launch_state` trace event. No other app
gets either, and neither is an operator knob. The session's stream is shown once the game
is on screen, or Steam needs the user, or `QUASAR_STEAM_REVEAL_CAP_SECS` runs out, or a
swap starts. A game reached by a quick switch starts Steam with `-silent` and is launched
through the launch helper.

---

## Node agent — console

A console session's desktop drives the monitor from its own container (ADR 0009). That
container, not the agent, holds the screen, the host's raw input and the sound device: grant
console mode only on a host whose monitor, keyboard, mouse and speakers you mean to hand to the
console desktop. The agent itself keeps only what it launches and watches a console session
with: the console terminal (`tty8`), read access to the display cards, the i2c nodes for monitor
power over DDC, logind's state (to name what holds a display) and two host facts it cannot read
itself, `QUASAR_HOST_UDEV_DATA` and `QUASAR_HOST_SOUND`, which the recovery actor sets each time
console mode is turned on. It has no capability for any of it. A Compose install grants the
same with `deploy/overlays/docker-compose.console.yml`, and its agent reads `/dev/snd` through the
base file's `/host/dev`.

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_CONSOLE_DDC` | on (any value other than `0`, including unset) | CM-09 monitor **power** detection via DDC/CI (VCP `0xd6`) — distinguishes a monitor actually powered off from one merely idle, which DRM connector status alone cannot (an off panel still reports `status=connected`). `QUASAR_CONSOLE_DDC=0` disables the DDC/CI probe entirely; any other value (or unset) leaves it enabled **if** the `ddcutil` binary is present on the host — a missing binary silently degrades the whole module to the always-powered/physical-connected behaviour, byte-identical to disabling it. |
| `QUASAR_CONSOLE_INPUT_SOURCE` | unset | For a monitor shared between machines: the monitor input this host is cabled to, as its DDC/CI VCP `0x60` value (`0x10` or `16`; read it with `ddcutil getvcp 60` while the monitor shows this host). When set, a powered monitor showing another input counts as off, so console auto-start waits until the monitor shows this host. **Unset, the agent learns it (#966):** the first time a physical keyboard, mouse or controller on this host has input while a console session displays (a streamed session's virtual devices do not count), the agent reads the monitor's power (`0xd6`, must be On) and then its input (`0x60`) and keeps the value per connector in `<NODE_SECRET_PATH>.console-input.json`. That is the only DDC read during play: it runs on its own thread, at most 3 attempts per connector 8 s apart, and none once the input is learned. A monitor that answers neither is tried 3 times and then left alone until console mode is toggled or the agent restarts. Until an input is learned, power alone decides. A monitor left on another input with no local input ends the console session after the same waits as one left switched off, and it starts again when the monitor shows this host. **Limit:** local input is the proof, so a keyboard that stays on this host while the monitor shows another machine (a shared keyboard or a KVM that does not switch with the monitor) can teach the wrong input. Turn console mode off and on again to forget what was learned, or set this variable to pin the right input. An input that cannot be read: power alone decides. A reading is reused for up to 10 s, so a switch of input is seen within that. A value that is not a byte is ignored with a warning. Needs the DDC probe (`QUASAR_CONSOLE_DDC`). |
| `QUASAR_EXPERIMENTAL_LOCAL_DMABUF` | — | **Retired (#461), ignored.** It tuned the console display path the agent used to draw, which a console desktop's own display replaced. Still accepted as an agent variable so an install that set it keeps applying; remove it with `reconfigure` when convenient. |

**Direct display (#453).** Not a knob. A console session (`local_only`) runs with no compositor,
pipeline or encoder: its desktop drives the monitor itself, so its app must set
`runtime_spec.direct_display: true`. The agent sets `QUASAR_DIRECT_DISPLAY=1` on the app
container, and the image's launcher starts its desktop on the DRM backend. What the container is
given:

| Grant | Why |
|---|---|
| the console GPU's card and render nodes | the desktop opens the card itself and becomes DRM master by being its first opener |
| `/dev/snd` (when the host has it), bind-mounted read-only, with device-cgroup rule `c 116:* rwm` | the desktop's own audio stack plays through the monitor or the sound card, including a USB card plugged in later (rootful engines). It is a directory bind, never `--device /dev/snd`: rootless Podman cannot create device nodes, so it binds each `--device` node over an empty regular file, and `readdir` then lists every `/dev/snd/*` entry as a regular file, which PipeWire's ALSA monitor ignores ("card 0 has 0 PCM device(s)", only a Dummy Output) (#460). Nodes still open read-write on the read-only bind. |
| `/dev/input`, bind-mounted read-only, with device-cgroup rule `c 13:* rwm` | input devices, including ones plugged in later. Nodes still open read-write; the container cannot change the host's nodes. An allowlist in `input_devices` (`/dev/input/eventN` only) passes just those nodes, and no rule. |
| every `/dev/hidrawN` node present at launch, passed individually with `--device`, plus device-cgroup rule `c <major>:* rwm` (the major read fresh from `/proc/devices`, since it is dynamic) | Steam Input reads a controller's identity over hidraw; with none, Steam falls back to an evdev GUID match that can misname the pad (#462). An `input_devices` allowlist passes only the allowlisted events' hidraw siblings (resolved through sysfs), and no cgroup rule. `/dev/hidrawN`'s parent is `/dev` itself, so unlike `/dev/input` it is never bind-mounted — that would hand over the whole device directory. |
| `/run/udev/data`, read-only | so libudev knows the devices. The host's udev control socket is not passed; the image makes the placeholder libudev checks for. |
| the host network namespace | udev hotplug events arrive over netlink, which is per namespace |

**Rootless engines (#460).** The plan is the same request on every engine. A rootless engine
cannot apply a device-cgroup rule (rootless Podman refuses to create a container that names one),
so the runtime leaves the input and sound rules out there, records that in the launch journal, and logs
`token=app-device-cgroup-rules-omitted`; every node, including one plugged in later, then opens
through the host's own permissions: `prepare-host.sh --console` gives the `quasar` group the
display cards, the sound devices, every input device and `tty8` by ACL. On an SELinux host the
session's confined type (`container_engine_t`) is denied the input, sound and `hidraw` nodes and the
udev database, so `--console` also loads the `quasar-console-devices` module that allows those
and nothing else; without it the desktop starts with no keyboard or mouse. The read-back checks
Docker's echoed rules exactly. Rootful Podman gives no positive proof that a rule was applied (its
inspect has no such field): an empty report is accepted, and a rule it does report must be the
request's.

**Streamed sessions beside a console (#464).** Not a knob. A streamed app needs its GPU's card
node to exist: without it radv lists no GPU (Vulkan falls back to llvmpipe) and nested gamescope
refuses a device with no primary node. Where the engine can enforce it, the card node is created
**mknod-only** (`--device <card>:<card>:m`): libdrm still lists it, and every open fails with
`EPERM`, so the app can never become DRM master. What each engine gives a streamed app:

| Engine | A streamed app's DRM nodes | Can it take the display from a console desktop? |
|---|---|---|
| rootful Docker, no NVIDIA GPU | each render node read-write, each card node mknod-only | no: a console session started after it still becomes DRM master. Measured (Docker 29.8.1): the card opens with `EPERM`; Docker reports `CgroupPermissions: m` and the read-back checks it |
| rootful Podman, no NVIDIA GPU | the same | no. Measured (Podman 5.8.4, crun 1.28, through the compatible API Quasar uses): the card opens with `EPERM` for container root holding `CAP_DAC_OVERRIDE`. Podman's inspect reports no devices, so the read-back cannot prove the permission there; the guarantee rests on the request and that measurement |
| NVIDIA GPU (Docker's `--gpus` hook, or CDI on any engine) | the whole `/dev/dri`, as before | yes, if it opens the card first: the container toolkit grants the card read-write whatever is asked (measured, toolkit 1.20.1). A host wrongly detected as NVIDIA lands here too: set `QUASAR_GPU_NVIDIA=0` |
| rootless Docker or rootless Podman | each render node, each card node openable | yes, if it opens the card first: a rootless engine applies no device cgroup, so the host's ACL decides |

Where a streamed app can open the card, the console desktop holds the display by opening the card
first, and `console_card` names a holder that got there before it. `console_card`'s pass text says
which row the host is in, before any conflict. On an NVIDIA host streamed apps keep the whole
`/dev/dri`, so a second, non-NVIDIA card beside the GPU opens too. The launch logs
`token=app-card-nodes-mknod-only` for the mknod-only cards; wherever a streamed app's card opens
(the NVIDIA and rootless rows) the runtime logs `token=app-card-nodes-openable` and records
`cards_openable` in the launch journal. A host whose agent has no `/dev/dri` at all already fails
closed: its GPUs are left out of capacity (no render node it can open) and the GPU host probes read
not applicable. Should a GPU still be inventoried while the agent lists no DRM node in its own
`/dev/dri` (say every node's stat fails), a streamed app with a GPU on a host with no NVIDIA GPU is
refused, naming why, and that GPU's application-GPU host probe fails the same way: the agent cannot
have checked what it would grant, and the whole directory would hand over every card. Give the
agent the host's `/dev/dri`. The application-GPU host probe is given the same grant as the session
it stands for. The read-back refuses a card the
engine reports wider than it was asked for.

**The agent's card reads.** Every card node the agent opens (the output inventory, the displaying
verdict, `console_card`, the startup preflight) is opened read-only. The open mode does not decide
mastership: the first opener of a card nobody holds becomes DRM master until it drops it or closes
the card. The displaying verdict and `console_card` drop it at once; the inventory keeps it until
it closes the card after its reads, so it never opens a card a console session has claimed.

**Console readiness checks (amendment 19, #460).** All `skip` while console mode is off and never
`blocks`; a `fail` names the missing grant and the fix.

| Check | Passes when |
|---|---|
| `console_card` | the console output's card node (every card for `auto` with no monitor) is read-write for the Quasar account (`access(2)`) and no other process holds DRM master on it (read on a read-only open), or this agent's console session does |
| `console_input` | `input_devices` is valid, `/dev/input` lists, every listed node exists, and the Quasar account can open each node the desktop would get read-write (`access(2)`, so the host ACL counts) |
| `console_sound` | the host has a sound device. Where the agent can see the host's `/dev/snd` (a Compose install's `/host/dev`) its `controlC*`/`pcmC*` nodes must also open read-write. On an owned install the agent cannot: `QUASAR_HOST_SOUND=1` is the recovery actor's word for the device's presence, and whether the console desktop can open it is that container's own grant (rootless: the host ACL from `prepare-host.sh --console`), not checked here. `unknown` while the variable is unset: turn console mode off and on |
| `console_terminal` | a console session holds `tty8`, the host has no VTs, or `/dev/tty8` is in the agent's container, opens read-write, and startup could take it |
| `console_udev` | `QUASAR_HOST_UDEV_DATA=1`: the host has udev's data, which the console container is given read-only (the udev control socket is never passed). `unknown` while the variable is unset: turn console mode off and on |
| `console_ddc` | `ddcutil`, a mapped i2c bus, a power reading. `skip` when the image has no `ddcutil` or the host was not prepared (no `/dev/i2c-*` in the agent) |

While the session lives, the agent never opens that card node for its inventory (the console
output list is the last reading, with `connected` refreshed from sysfs). It reads the
monitor's power state over DDC only once the console's local input has been quiet for 10
minutes, then at most every 5 minutes: that read is over a second of i2c traffic on the
display link, felt as a hitch by a running game. The session is `running`
once it is **displaying**: the container is alive, a client holds DRM master on the card and a
framebuffer is on the connector. The connector's mode is reported as the session's console mode.
A desktop that does not display within the session's app boot timeout (120 s without one) fails
the session, naming what was missing. The agent refuses a `local_only` assignment whose app lacks
`direct_display`, and any topology other than `stream_only` and `local_only`.

A hidraw node that is granted at launch stays usable even when it is unplugged and replugged
(the cgroup rule matches the major, not one node), but a controller plugged in for the **first**
time after the container started is not identified correctly until the next session: with no
bind of `/dev` itself, nothing inside the container creates the new `/dev/hidrawN` node — only
the host's udev does that, and the image's udev client never runs inside the container. The
evdev path still works meanwhile (hotplugged `/dev/input` nodes do appear, via the bind plus
the `c 13:* rwm` rule), so a controller plugged in mid-session keeps working, just named from
its evdev GUID rather than as itself, until the session is restarted.

**The console terminal (#407).** Not a knob. For the life of every console session
(`local_only`) the agent makes `tty8` the active virtual
terminal with its kernel keyboard off (`K_OFF`, `KD_GRAPHICS`), and switches back to the previous
terminal when the session ends; otherwise every key typed in the session would also reach the
host's text console. A helper child (`quasar-node-agent console-vt`) holds `tty8` as its
controlling terminal, which is what the kernel requires in place of a capability. The host needs
`prepare-host.sh --console` (an ACL on `tty8`, no getty there) and the agent needs `/dev/tty8` in
its container (the recovery actor's recipe and the console Compose overlay pass it). If it cannot
be taken, console sessions fail with `console terminal: <reason>` and the console preflight fails
with the same text; a host without virtual terminals (`CONFIG_VT` off) takes none and is
unaffected. On SIGTERM or SIGINT the agent asks the console session to stop and waits up to 3 s,
then releases `tty8` itself (up to 5 s more) before exiting. An agent killed holding `tty8` leaves
the display on it with the keyboard off; the next agent start switches back
(`token=console-vt-restored-at-startup`), whether or not console mode is still on: once it has
been on, the recovery actor keeps passing `/dev/tty8` to the agent. By hand, first put `tty8` back
in text mode (a switch away from a graphics-mode terminal is ignored), then `chvt` to the previous
terminal.

---

## Node agent — lifecycle & test toggles

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_HEALTH_ADDR` | `127.0.0.1:9091` | Bind address for the liveness/health HTTP listener (`GET /health` → `200 {"status":"ok","sessions":<n>,"connected":<bool>}`). Empty string or `"0"` disables the endpoint entirely — a hand-rolled dependency-free TCP listener (`node-agent/src/health.rs`), not a framework. `sessions` is the agent's current running-session count; `connected` reflects the control-plane WebSocket lifecycle. Wired into `deploy/Dockerfile.vulkan`'s `HEALTHCHECK`, which since #152 resolves this variable at probe time rather than hardcoding the default (the separate `deploy/Dockerfile.agent.prod` this once also referenced was deleted when image lineages consolidated onto `Dockerfile.vulkan` — see `docs/third-party-pins.md`). **#519:** after 5 consecutive failed connect/register cycles with no intervening successful registration (a rejected `ENROLLMENT_TOKEN`, or a control plane that stays unreachable), the endpoint flips to `503 {"status":"unhealthy","sessions":<n>,"connected":<bool>,"consecutive_registration_failures":<n>,"reason":"<last error>"}` — `curl -f` treats any non-2xx as a failed probe, so this is what turns into `docker compose ps` reporting the container unhealthy. The streak resets to 0 (and the endpoint returns to `200`/`"ok"`) the moment a `Registered` response arrives; a purely transient blip (control plane restarting) recovers before the threshold and never flips health. **#256:** when the agent enters diagnostic mode due to an unresolved startup cleanup or unusable container runtime, the endpoint returns `503 {"status":"diagnostic","ready":false,"reason":"..."}` — the agent is registered and refuses every launch itself until its startup cleanup succeeds, then answers `200` again without a restart (`docs/runtime-api-recovery.md` "Diagnostic mode"). This is process-local health only — it does not touch `protocol/agent-api.md`. **#152:** the response also carries `"node"` (the agent's `NODE_NAME`) and `"pid"`, so a probe can tell WHOSE health it received. It matters because the stack uses `network_mode: host`: two agents on one machine share a network namespace and therefore this port, and a probe answered by the wrong agent is otherwise indistinguishable from a true reading. For the same reason the agent now **refuses to start** if it cannot bind this address, rather than running with the endpoint answered by whatever else holds it — a container that will not start is a better signal than one reporting another process's state as its own. Give each agent its own address (see `deploy/overlays/docker-compose.multiagent.yml`, which assigns `:9092` and `:9093`), or set this empty to run without the endpoint. The image's `HEALTHCHECK` follows this variable rather than hardcoding the default. |
| `QUASAR_IDLE_TIMEOUT_SECS` | `120` | Idle-session reap window in seconds. `0` disables reaping. |
| `QUASAR_APP_BOOT_TIMEOUT_SECS` | `300` | How long a launched app container may take to present its first frame before the session fails with `app_never_presented`. `0` disables the watchdog. Only applies to sessions that launch an app container, and only until a swap: a swap that starts before the app is shown ends it. |
| `QUASAR_STEAM_REVEAL_CAP_SECS` | `90` | How long a Steam game tile with a launch helper keeps the loader up after Steam's first frame. The stream is shown as soon as the helper reports the game on screen or Steam needing the user (a sign-in, a cloud conflict), and at the cap whatever is on screen. `0` turns the wait off: the first frame is shown, as for any other app. So does an app image that does not start the launch helper (the helper never connects). Above `QUASAR_APP_BOOT_TIMEOUT_SECS` it is clamped to that, or to 300 when the watchdog is off (`token="knob-steam-reveal-cap-clamped"`). The web client stops waiting 180 s after the session page opens, so placement, Steam's first frame and the cap together should stay under it. A swap during the wait ends it and the stream is shown. |
| `QUASAR_USE_TEST_SRC` | off | `1`/`true` → synthetic `videotestsrc` instead of the compositor (smoke tests). |
| `QUASAR_USE_TEST_AUDIO` | off | `1`/`true` → synthetic audio (also implied by `QUASAR_USE_TEST_SRC`). |
| `QUASAR_AUDIO_REQUIRED` | off | `1`/`true` → an unavailable PulseAudio sidecar **fails** the session instead of silently degrading to silent audio. Off by default so hosts with no audio stack (headless CI, smoke tests) still run; **release deployments should set it**. Regardless of this knob, a degraded session now reports `effective_media.audio.{path,degraded,reason}` and emits an `audio.degraded` trace event — before 2026-07-26 the fallback was a single WARN line and the session still reported `running`, so a sidecar image with no `pulseaudio` binary muted every lab-host session for days with nothing surfacing it. |
| `QUASAR_BITRATE_KBPS` | `8000` | Target bitrate, kbit/s, for a probe subcommand run by hand. The agent sets it itself for the media probe it starts; a session's comes from its assignment. |
| `QUASAR_MALLOC_TRIM` | `1` (on) | Runs glibc `malloc_trim(0)` once at each session end and logs `(freed_anything, rss_kib_after)` so freed allocator memory is returned to the system instead of accumulating across sessions (#1788). Cost: one brief allocator arena lock per session end (never on the hot path). Set `0`/`false`/`no`/`off` (case-insensitive) to turn it off (no-op, nothing logged); unset, empty, `1`/`true`/`yes`/`on`, or any unrecognised value (logs a warning) keeps it on. `cfg(target_os = "linux", target_env = "gnu")`-gated (a no-op build on other targets). Also surfaced read-only in the startup env-dump line (`node-agent/src/memstat.rs`) alongside `MALLOC_ARENA_MAX`/`MALLOC_TRIM_THRESHOLD_`/`MALLOC_MMAP_THRESHOLD_`, which are plain glibc tunables Quasar does not set defaults for. |

---

## Node agent — input

Relative-mouse motion is coalesced agent-side into one uinput write per
~1 ms window (Moonlight-derived batching), with a fractional remainder carried
across `mm` messages so sub-pixel motion converges to the true sum. The input
DataChannel is reliable+ordered by default. See `protocol/input.md` for the wire
shapes and `CLAUDE.md` (GStreamer gotchas) for the design rationale.

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_INPUT_BATCH_MS` | `1` | Relative-mouse batching window in ms. `0` = disabled (per-arrival uinput writes; fractional accumulation still active). |
| `QUASAR_INPUT_CHANNEL_MODE` | unset (reliable+ordered) | `legacy` / `unreliable` / `unordered` / `unreliable-unordered` → restore the Phase-0 unreliable+unordered `"input"` DataChannel for A/B. |
| `QUASAR_APP_PIDS_LIMIT` | `8192` | Fork-bomb backstop: max processes/threads per app container. 512 (the former default) strangled a full Steam client — Steam + a game's threads + shader-compile workers exceed it, `pthread_create` fails, and the game aborts. 8192 still bounds a runaway while fitting real games. |
| `QUASAR_APP_READ_ONLY` | unset | Set to `1`, `true`, or `yes` to launch app containers with a read-only root filesystem. Validate the catalog first and provide explicit writable mounts/tmpfs where required. |
| `QUASAR_INPUT_TRACE` | off | `1`/`true` → per-`mm` `{seq, tc, recv_ms, inject_ms, dwell_ms, dx, dy}` debug logging under the `quasar.input.trace` target. The browser attaches `seq`+`tc` when `?itrace=1` is in the URL. |
| `QUASAR_INPUT_CONTROLLER_NUDGE` | on | `0` / `false` (case-insensitive) disables. **BPM controller-focus heal:** on the first gamepad (`gp`) event of a session that has seen no real client mouse-motion, the agent injects one net-zero `±1px REL_X` pointer jiggle into the session's virtual mouse — Steam Big Picture under nested gamescope suppresses gamepad focus promotion on a fresh game-detail route until the cursor has entered the window via the real uinput→compositor path, and this jiggle heals it (grey/unselectable Play, dead B). Fires at most once per app process (re-armed on launcher↔game swap). **Any** `gp` frame triggers it — including a neutral controller-presence frame with no buttons/axes pressed; this is intentional (the presence of controller input is the signal). Imperceptible; app/vendor-neutral. Applies per session (probed once per process). |
| `QUASAR_VIRTUAL_PADS` | `1` | Virtual gamepads each session gets, `1` to `4`, for couch co-op: controller 0 drives pad 0, controller 1 drives pad 1, and so on (#1466, ADR 0015). Anything else warns (`token="virtual-pads-invalid"`) and is `1`. All of them are created with the app container, so **every** game on the host sees that many connected controllers, at rest until someone holds one; how single-player games and Steam Big Picture take the idle ones is not measured yet. A controller past the last pad is ignored, and the player is not told; it is logged once per number per runtime (an adopted runtime keeps what it already logged, and WebTransport drops numbers 4 and up without a line). A session keeps the count it was created with, through a take-over and a reconnect. One that adopts a parked runtime (Hot Loading) has that runtime's count. **Not a per-host admin setting and not live:** the agent reads it only from its own process environment, so changing it recreates the agent, which ends that host's sessions and parked runtimes. |

> **Live vs restart:** `QUASAR_INPUT_BATCH_MS` and `QUASAR_INPUT_CHANNEL_MODE`
> are read at `VirtualDevices::create` (per session), so a change applies on the
> **next session** — no agent restart needed. `QUASAR_INPUT_TRACE` is probed
> lazily on first `mm`, so it too applies without a restart (toggling mid-session
> is not supported; start a new session to change it).

---

## Node agent — audio diagnostics (#304)

Two diagnostic flags for investigating browser A/V clock coupling (issue #304).
Both are purely diagnostic and default off. See the issue for the Phase 0
validation methodology and measured results.

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_AUDIO_DISABLED` | off | `1`/`true` → strip the audio m-line from the WebRTC offer entirely (video + DataChannel only). Measured: browser g2g p95 drops ~15ms (24→9ms on aux-host VA), confirming Chrome's A/V sync inflates video playout. |
| `QUASAR_AUDIO_NO_CLOCK` | off | `1`/`true` → set pulsesrc `provide-clock=false` + `do-timestamp=false` to decouple the audio clock from the pipeline clock domain. Measured: ~2ms g2g improvement — clock skew is a minor contributor vs A/V sync. Leave it off: without the capture's clock the audio pipeline falls back to the system clock, and the capture is slaved to it again, which is the #351 failure (robotic audio after ~40 min). |
| `QUASAR_MIC_DISABLED` | off | `1`/`true` → host-level **emergency off** for microphone capture (client → host). Every session on this host then behaves as if `session_assign.stream.mic` were false: no `recvonly` Opus transceiver, no mic m-line in the audio offer, no receive bin — `effective_media.mic` reports `off`. Per-session activation is the control plane's (`instance_settings.mic_capture_enabled` ∧ the launch request's `mic`); this knob only ever subtracts. Note the mic m-line rides the audio PeerConnection, so `QUASAR_AUDIO_DISABLED=1` (or a topology with stream audio off) already implies no microphone. The sidecar's mic devices (`quasar_mic` sink + `quasar_mic_src` remapped source) are loaded unconditionally either way — they are simply silent. |
| `QUASAR_MIC` | off | No effect. `session_assign.stream.mic` decides whether a session has a microphone; to turn it off for a host use `QUASAR_MIC_DISABLED`. |
| `QUASAR_MIC_JITTER_MS` | `60` | **(#425)** The AUDIO PC's `webrtcbin` `latency` property (rtpbin jitter-buffer target, milliseconds), applied to the **audio webrtcbin only** (the video PC's buffering is untouched). Since the audio PC's only receive direction is the microphone (host→client audio is send-only on that PC), this is effectively the mic receive-leg jitter buffer. webrtcbin's built-in default is 200 ms, which dominated the ~250 ms round-trip perceived on the Steam mic-loopback test; `60` sits inside the issue's 50-75 ms target (250 ms expected to drop to ~100 ms). Any integer from `1` to `500` is accepted, including outside the 50-75 ms range (treated as a deliberate operator experiment, not junk); unset, empty, unparseable, `0`, or negative falls back to `60` with a warn log (`token="knob-invalid-mic-jitter-ms"`), and a value over `500` is clamped to `500` with a warn log (`token="knob-clamped-mic-jitter-ms"`): the WebTransport microphone queues at most one second of packets, and a deeper wait would never play. A lossy WAN link risks voice crackle/gaps at a small buffer, so validate with the netem harness before lowering it further. On a session streamed over WebTransport it is the depth of the agent's own microphone jitter buffer (at least 20 ms): packets are reordered and played one per 10 ms after that wait, and a packet still missing then is concealed by the decoder. Live-verify: the agent logs `token="mic-jitter-latency-applied"` ("audio webrtcbin latency = N ms ...") once per session with an audio PC, from `set_audio_receive_latency` (`node-agent/src/session/pipeline/webrtc.rs`); a build whose webrtcbin lacks the `latency` property instead logs `token="mic-jitter-latency-unavailable"` and mic receive latency stays at the 200 ms default. |

> **Live:** all but `QUASAR_MIC` are read at pipeline build (per session), so a change applies
> on the **next session** — no agent restart needed (but the compose
> `environment:` passthrough must include them; see `deploy/docker-compose.yml`).

---

## Node agent — on-demand capture (`session_capture`)

An admin can ask a **running** session a bounded question and get one answer back:
the encode graph as graphviz (`pipeline_dot`), the encoder's live allow-listed
properties and negotiated caps (`encoder_props`), or a short burst of telemetry at
sub-heartbeat resolution (`burst_stats`). The control plane addresses it over the
admin API; the agent runs it on the session runner's existing 100 ms supervision
tick and returns the result as a `session_trace_event` with event `diag.<kind>`.

**There are no environment variables for this.** Everything is per-request and
carried on the wire, deliberately: a capture is an admin action with an audit
trail, not a host posture, and a host-wide knob would either be a footgun (leave
it on and every session pays) or dead weight (leave it off and the admin API
lies). The caps below are compiled-in floors and ceilings the agent applies to
whatever the control plane asks for.

| Knob | Where it comes from | Default | Clamped to |
|---|---|---|---|
| `budget.max_bytes` | the `session_capture` message | 256 KiB | ≥ 1 KiB. The **compressed** payload never exceeds it; an over-cap result is truncated (text at a line boundary, JSON by dropping raw samples and then sub-windows) and reported with `truncated: true` + `original_bytes`. |
| `budget.max_ms` | the `session_capture` message | 10 s | 100 ms … 60 s. A capture still running at the deadline emits what it has with `error: "deadline"`. |
| `params.windows` | `burst_stats` only | 20 | 1 … 40, and further reduced so `windows × window_ms ≤ budget.max_ms`. |
| `params.window_ms` | `burst_stats` only | 250 | 100 … 1000 ms. Sampling rides the 100 ms runner tick, so a sub-100 ms window is not representable. |

Raw telemetry samples per sub-window are capped at 200 per series; the summary
percentiles always cover the whole window, whatever that cap drops.

**What a capture can never contain**, whatever is asked for: pixel, audio or
bitstream content; input events or microphone data; the environment read in bulk;
the node secret or an enrollment token; file paths outside the session scratch.
`pipeline_dot` uses the `CAPS_DETAILS | STATES` graph detail flags only —
`NON_DEFAULT_PARAMS` / `FULL_PARAMS` render element property *values* into the
graph and are banned. `encoder_props` reads an allow-list of property *names*
(`session::capture::ENCODER_PROP_ALLOW`), so a future encoder element cannot leak a
new property by default, and any string value over 256 characters is replaced by
its length. The one environment variable a capture reads is `WOLF_VULKAN_RING`, by
name: the operator's override of the compositor's encode-src ring depth. Each of these rules has a negative test in
`node-agent/src/session/capture/tests.rs` — they are the contract, not a
description of the current implementation.

One capture at a time per session: a second request while one is in flight is
refused (`busy`), never queued. A session with no encode pipeline (a local-only
console session) refuses every kind with `unsupported`. Neither refusal touches
the session — a rejected capture is a pure no-op, and no capture can fail a
session.

Bitstream dumping stays what it always was: a build/operator knob on the host,
**not** a capture kind. It is not reachable through this surface — the knob is
`QUASAR_CAPTURE_BITSTREAM` below.

### Encode-path build/operator diagnostics (env, not `session_capture`)

Unlike the on-demand capture above, these are process-level env knobs read at
pipeline build time — set them on the host and restart, or bake them into a
diagnostic image. All default off/unset and cost nothing when unused.

| Variable | Default | Values / notes |
|---|---|---|
| `QUASAR_CAPTURE_BITSTREAM` | unset | Path to write the raw encoded bitstream (H.264/HEVC/AV1) the encoder produces, captured via a pad probe on the encoder's src pad — for offline decode / root-causing a decode failure, or the M2 codec-validate harness's strict ffmpeg decode gate (#260). Empty value is treated as unset. Wins over `QUASAR_CAPTURE_H264` if both are set. |
| `QUASAR_CAPTURE_H264` | unset | Legacy alias for `QUASAR_CAPTURE_BITSTREAM`, kept for existing tooling/scripts. |
| `QUASAR_DIAG_NO_OBS` | off | **Leak-bisection diagnostic, not for production use.** `1` skips attaching every agent-side probe/signal on the encode chain and stage probes (encode timing, frame/byte counters, abs-capture-time egress/verification probes) so per-session element leaks can be attributed to (or exonerated from) the observability layer itself. Any other value (or unset) leaves probes attached. With it on, `session_metrics` windows are empty. |
| `QUASAR_MEDIA_PROBE_DUMP` | unset | Diagnostic no operator needs. A directory path: when set and non-empty, the `media_probe_gpu<N>` host probe's pixel-verification leg (#282) appends one JSON line per scored decoded frame to `<dir>/media-probe-gpu<N>.jsonl` (`{"n":<frame>,"y":<off>,"u":<off>,"v":<off>,"off":<worst>}`). Off by default and costs nothing when unset; a write failure is ignored silently and never changes the probe's verdict. |
| `QUASAR_TRACE_ENC_PTS` | off | VK diagnostic: attaches a pad-probe trace of encoder input-vs-output PTS, to localise a scrambled-RTP-timestamp defect to before or after the encoder. Any non-empty value other than `0` enables it. |
| `QUASAR_TRACE_RTP_MARKER` | off | VK diagnostic: per-access-unit RTP marker-bit layout trace on the payloader's src pad, for confirming/refuting a Vulkan-vs-VA marker-bit difference on real content (the synthetic `videotestsrc` path can't reproduce `rtph264pay`'s real marker logic). Any non-empty value other than `0` enables it. |
| `QUASAR_TRACE_RTP_TS` | off | VK diagnostic: per-access-unit RTP timestamp-continuity and sequence-number-contiguity trace on the payloader's src pad — flags duplicate timestamps across an AU, non-1500 timestamp deltas, and sequence gaps. Any non-empty value other than `0` enables it. |

---

## System / GStreamer / GPU environment

Not Quasar-specific, but load-bearing for the media path (set in the run scripts /
compose). See `CLAUDE.md` for the full rationale.

| Variable | Typical | Notes |
|---|---|---|
| `XDG_RUNTIME_DIR` | `/tmp/runtime-quasar` (agent default) / `/run/quasar-agent` (compose) | Wayland + PulseAudio sockets. Must be a host bind-mount in compose so DooD sibling mounts resolve. |
| `MESA_LOADER_DRIVER_OVERRIDE` | unset for HW | `softpipe` forces software Mesa — **must stay unset** for VA/NVENC and a real render node, or the VA encoder disappears. |
| `LIBGL_ALWAYS_SOFTWARE` | unset for HW | Same: forces software GL; unset on any hardware-encode run. |
| `LIBVA_TRACE` | unset | Diagnostic only. libva treats mere PRESENCE as "tracing on" — an empty value is NOT "off" to libva itself (#94: a present-but-empty value from an unset operator var wrote 66GB of `.<pid>.thd-*` files, one per encode thread per session, into the container's writable layer and filled the disk). The entrypoint (`deploy/Dockerfile.vulkan`) and the agent binary both unset it when it arrives empty, mirroring `MESA_LOADER_DRIVER_OVERRIDE`/`LIBGL_ALWAYS_SOFTWARE` above. If you deliberately set it, point it at a bounded, volume-backed path — never a bare prefix in the container's own filesystem. |
| `GST_REGISTRY` | per-process (VA/NVENC) | Pointed at a fresh path so GStreamer rescans and registers the HW encoder for the GPU present at runtime. |
| `GST_PLUGIN_PATH` | `/usr/local/lib/.../gstreamer-1.0` | Lists the from-source plugins (nvcodec/waylanddisplaysrc/interpipe) first so they shadow the apt builds. |

Host kernel/network tuning (UDP `wmem_default`, etc.) lives in `deploy/host-tuning.md`.
The node agent's device and capability grants (`/dev/dri`, `/dev/uinput`, `/dev/kmsg`
read-only, `SYSLOG`; `NET_ADMIN` is granted but unused since #403) are compose-level, not environment variables — they
are listed in `deploy/README.md` §"Prerequisites in detail", and each one is what makes
a specific readiness check answerable rather than `skip`.

---

## Deploy / compose-interpolation only

Consumed by `deploy/docker-compose*.yml` interpolation — **not** read by the app
code directly. Set in `deploy/.env`. The Compose files are **contributor tooling**, not a
supported install: an operator installs with the seed ("Seed" below), which keeps no `.env`.

| Variable | Default | Notes |
|---|---|---|
| `CONTROL_PORT` | `8080` | Host port mapped to the control-plane's container `:8080`. Set it (with `QUASAR_TLS_PORT`) on a box whose low ports are taken — e.g. an unraid host uses 18080/18443. |
| `QUASAR_TLS_PORT` | `8443` | Host port for the HTTPS listener. Also becomes `QUASAR_TLS_REDIRECT_PORT`, so the plain-HTTP 308 redirect points at the right external port. |
| `POSTGRES_USER` | `quasar` | Interpolated into `DATABASE_URL`. |
| `POSTGRES_PASSWORD` | — (**required** in `.env`) | Interpolated into `DATABASE_URL`. |
| `QUASAR_AGENT_IMAGE` | `quasar-node-agent:latest` | Node-agent runtime image. Set it to a digest to pin a release — with `QUASAR_CONTROL_IMAGE` it is the entire release install, since `docker-compose.release.yml` was retired. `QUASAR_PULSE_IMAGE` follows it unless set explicitly. |
| `QUASAR_NODE_IMAGE` | unset | **Legacy alias for `QUASAR_AGENT_IMAGE`**, still honoured so existing hosts and harnesses keep working. `QUASAR_AGENT_IMAGE` wins when both are set. Use the new name in new configuration. |
| `QUASAR_POSTGRES_IMAGE` | `postgres:16-alpine` | Database image, pinnable to a digest like the two above. |
| `QUASAR_CONSOLE` | unset | `1` tells `deploy/redeploy.sh` to add `overlays/docker-compose.console.yml` to the chain. The overlay itself must also be in the host's `compose_files`. |
| `QUASAR_CORE_DIR` | — (**required** by `docker-compose.cores.yml`) | Host directory for core dumps. Must be a real filesystem: **the kernel cannot write a core to FUSE**, and a share path silently produces zero cores. |
| `QUASAR_CONTROL_IMAGE` / `QUASAR_AGENT_IMAGE` | the `:latest` local tags | Digest-pinned release artifacts. Setting both is what makes `deploy/docker-compose.yml` a pinned release install; unset, the stack runs the locally-built `:latest` images. `release-preflight.sh` rejects anything that is not `name@sha256:<64 hex>`. |
| `QUASAR_APP_IMAGE` | `quasar-agent-dev:latest` | Override for `scripts/dev/seed-benchmark-apps.sh` so seeded apps use the host's runtime image. |

---

## Seed (`quasar-recovery seed`, RH-06)

The one container an operator or an external manager starts for Quasar on a machine
(`GLOSSARY.md` "Seed", ADR 0007). It makes sure the machine's recovery actor exists and does
nothing else: on a first install it creates the actor from its own image; afterwards it
re-creates one only if none exists, from the last verified recovery-actor image recorded in
`seed.json`; otherwise it does nothing. It never stops, replaces or removes anything, never
writes machine state and never talks to the control plane, so restarting, redeploying,
updating or removing it never restarts or removes Quasar. It installs any of the three
machine shapes (`GLOSSARY.md` "Combined host"): a **GPU host** (below), a **combined host** or
a **control-only host** ("Combined and control-only machines" below). It is the
`quasar-recovery` image run with the `seed` command, by tag or digest (the seed resolves its own
tag to its registry digest; an image with none is refused). The images it installs may be tags too:
**image tags are pinned at first install** (below). A GPU host:

```
docker run -d --name quasar-seed --restart unless-stopped \
  --security-opt label=disable \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v quasar-machine:/var/lib/quasar-machine:ro \
  -e QUASAR_ROLE=gpu \
  -e QUASAR_ENROLLMENT='qenr1.…' \
  -e QUASAR_HOME_ROOT=/var/lib/quasar/homes \
  -e QUASAR_TEMPLATE_ROOT=/var/lib/quasar/templates \
  -e QUASAR_AGENT_IMAGE=<registry>/quasar-node-agent@sha256:<digest> \
  <registry>/quasar-recovery@sha256:<digest> seed
```

The same seed as a Compose stack (Dockge, Arcane), exactly as Admin → Fleet → Add host
writes it (a test holds the two identical). The volume's own `name: quasar-machine` matters:
without it Compose names the volume `<project>_quasar-machine`, which is not the machine's
state volume, and the seed refuses to start the install (`token="seed-self-invalid"`, naming
what it found). `container_name: quasar-seed` keeps the seed under the name the commands in
this section use (`docker exec quasar-seed …`) rather than Compose's `<project>-quasar-seed-1`;
the one-line command's seed has the same name, so a machine runs one or the other, never both.
A top-level `name:` is not needed, and a stack manager that names projects by
their directory (Dockge) is better without one. Set
`QUASAR_TEMPLATE_ROOT` whenever you move the home root: the recovery actor and the node agent
default it differently.

```yaml
services:
  quasar-seed:
    container_name: quasar-seed
    image: "<registry>/quasar-recovery@sha256:<digest>"
    command: seed
    restart: unless-stopped
    security_opt: [label=disable]
    environment:
      QUASAR_ROLE: "gpu"
      QUASAR_ENROLLMENT: "qenr1.…"
      QUASAR_HOME_ROOT: "/var/lib/quasar/homes"
      QUASAR_TEMPLATE_ROOT: "/var/lib/quasar/templates"
      QUASAR_AGENT_IMAGE: "<registry>/quasar-node-agent@sha256:<digest>"
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
      - quasar-machine:/var/lib/quasar-machine:ro
volumes:
  quasar-machine:
    name: quasar-machine
```

The two mounts are required: the engine socket (its daemon-host path is what the actor is
given) and the `quasar-machine` volume at `/var/lib/quasar-machine`, read-only, where it reads
`seed.json`. Its bootstrap inputs are the first-install variables of the "Recovery actor"
table below (`QUASAR_ROLE`, the enrollment string, the roots, the node name, the images, and
on a control-plane machine its ports, public host and database). The seed checks them before
it creates anything, including that every image the install names can be pulled and that the
agent and control-plane images declare a recipe revision the actor carries (it pulls them).
The actor reads them from the seed's container once, on the clean
machine (a redeployed seed with a new container id is found by what it runs, a running seed first), so the
enrollment string never enters the actor's environment. Once the machine is installed they
are not needed again. **The enrollment string is single use**: it is spent when the host
enrolls, and you can delete it from the stack then. Left in place it is harmless: a seed that
the manager updates, restarts or re-creates on an installed machine finds the recovery actor
and creates nothing, and no input is read again. A host removed from the console, or
uninstalled keeping its data, is not brought back by redeploying its stack: its seed stays
idle. Clear it first (`uninstall --purge`, "Taking a machine apart" below), then deploy the
stack with a new string from Add host, or add it back with the one-line command, which clears
it for you.

### Combined and control-only machines (#361)

A **combined host** runs Postgres, the control plane and its own node agent; a
**control-only host** runs Postgres and the control plane, with no agent. Either can use the
operator's own database instead of Postgres. The seed's inputs name the images, the ports
and the name the console is reached by; everything else is generated or defaulted. A
combined host as one `docker run`:

```
docker run -d --name quasar-seed --restart unless-stopped \
  --security-opt label=disable \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v quasar-machine:/var/lib/quasar-machine:ro \
  -e QUASAR_ROLE=combined \
  -e QUASAR_PUBLIC_HOST=<the name or LAN address you browse to> \
  -e QUASAR_HOME_ROOT=/srv/quasar/homes \
  -e QUASAR_CONTROL_PLANE_IMAGE=<registry>/quasar-control-plane@sha256:<digest> \
  -e QUASAR_AGENT_IMAGE=<registry>/quasar-node-agent@sha256:<digest> \
  <registry>/quasar-recovery@sha256:<digest> seed
```

The same combined host as a one-service stack (Dockge, Arcane):

```yaml
services:
  quasar-seed:
    container_name: quasar-seed
    image: <registry>/quasar-recovery@sha256:<digest>
    command: seed
    restart: unless-stopped
    security_opt: [label=disable]
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
      - quasar-machine:/var/lib/quasar-machine:ro
    environment:
      QUASAR_ROLE: combined
      QUASAR_PUBLIC_HOST: <the name or LAN address you browse to>
      QUASAR_HOME_ROOT: /srv/quasar/homes
      QUASAR_CONTROL_PLANE_IMAGE: <registry>/quasar-control-plane@sha256:<digest>
      QUASAR_AGENT_IMAGE: <registry>/quasar-node-agent@sha256:<digest>
volumes:
  quasar-machine:
    name: quasar-machine
```

A **control-only** host sets `QUASAR_ROLE=control-only`; its `QUASAR_AGENT_IMAGE` creates no
agent here and is only what Add host installs on new GPU hosts (`QUASAR_HOME_ROOT` is optional: with it, the control plane uses host-path homes at that
path, which must then be the same path on every GPU host). To use **your own database**,
add its settings under the control plane's own names; the password is then the one secret
that also lives in your manager's configuration, by your choice of database (#352 R1-Q1),
so interpolate it from the stack's `.env` rather than writing it in the file:

```yaml
      QUASAR_DATABASE_HOST: db.example.internal
      QUASAR_DATABASE_PORT: "5432"          # default 5432
      QUASAR_DATABASE_USER: quasar          # default quasar
      QUASAR_DATABASE_NAME: quasar          # default quasar
      QUASAR_DATABASE_SSLMODE: require      # default disable
      QUASAR_DATABASE_PASSWORD: ${QUASAR_DATABASE_PASSWORD}
```

**Set `QUASAR_DATABASE_SSLMODE` for a database on another machine.** The default, `disable`,
is right for Quasar's own Postgres on the machine's private `quasar-platform` network; for
your own database it sends the password and every query in clear text over whatever network
lies between. Use `require` (encrypted), or `verify-full` when the server's certificate is
signed by a CA the control plane's image trusts; keep `disable` only for a database on the
same host or a network you trust.

Once the machine is installed, machine state holds the password and wins over the stack, so
`QUASAR_DATABASE_PASSWORD` can be removed from the stack and its `.env` (changing it there
changes nothing, and the database is fixed at install).

What the recovery actor then does, in order, each step decided by what already exists (a
second start changes nothing; an interrupted install completes on the next start):

1. Machine state: the inputs in `machine.json`; the database password (generated, 64 hex,
   or yours), `QUASAR_SECRET_KEY` (32 random bytes) and, on a combined host, a single-use
   **local enrollment token**, each a 0600 file under `secrets/`. Nothing here is ever an
   environment value of any container. Each reaches its container as a file owned by the
   uid that reads it, mode 0400 (root for Postgres, 1000 for the control plane), and the
   control plane trims trailing whitespace (spaces, tabs, line ends) from what it reads.
   Known limit: on Docker older than 20.10, `/var/lib/docker` is traversable, so a host
   user whose uid is 1000 can read the control plane's secret files in its volume.
2. The `quasar-platform` bridge network, on which the control plane reaches Postgres by name.
3. With a Quasar-owned database: `quasar-postgres` (`quasar-postgres-data` volume, its
   password from `quasar-postgres-secrets`), then a wait of up to 180 s for it to report
   healthy. A slow database delays the control plane; it never fails the install. With your
   own database, no Postgres image is pulled and nothing is created for it.
4. `quasar-control-plane`: ports `QUASAR_HTTP_PORT` (default 8080: agents and `/health`) and
   `QUASAR_TLS_PORT` (default 8443: the console) on every host address; its state (the
   self-signed TLS pair, the artwork cache) in the `quasar-control-data` volume, which
   outlives every replacement of the container; its database password, secret key and local
   token as files in `quasar-control-plane-secrets` (`QUASAR_DATABASE_PASSWORD_FILE`,
   `QUASAR_SECRET_KEY_FILE`, `QUASAR_LOCAL_ENROLLMENT_FILE`); the control socket.
5. On a combined host, after a wait of up to 180 s for the control plane to report healthy:
   `quasar-node-agent`, which reaches the control plane at `ws://127.0.0.1:<http port>`
   (loopback only) and enrolls once with the local token (`ENROLLMENT_TOKEN_FILE`). The
   static `ENROLLMENT_TOKEN` is retired.

**The console.** Browse to `https://<QUASAR_PUBLIC_HOST>:<QUASAR_TLS_PORT>`. The certificate
is self-signed and names `QUASAR_PUBLIC_HOST` (and `QUASAR_TLS_HOSTS`, if given): accept it
once. **The first admin** claims the instance on the first-run page with the per-boot setup
token. While no admin exists the control plane writes it to `/run/quasar/setup-token` (mode
0600) and announces it in its log (`FIRST-RUN SETUP`, with the file's path; the token itself
is never logged): `docker exec quasar-control-plane cat /run/quasar/setup-token`.
`BOOTSTRAP_ADMIN_*` is not an input of an owned install.

**Which images.** `QUASAR_CONTROL_PLANE_IMAGE` and `QUASAR_AGENT_IMAGE` are seed inputs,
by tag or digest, like the GPU host's agent image (a control-only machine names the agent image only
for Add host, which installs it on new GPU hosts, with this machine's recovery image as their
seed); a combined host's agent image must declare recipe
revision 2 or later (it reads `ENROLLMENT_TOKEN_FILE`). Postgres defaults to the
`postgres:16-alpine` digest this recovery-actor release carries
(`recipe::control::DEFAULT_POSTGRES_IMAGE`); `QUASAR_POSTGRES_IMAGE` pins another. It is
created once and never updated by Quasar (#352 R1); later releases change only their default
for new installs.

**Image tags are pinned at first install (#440).** A seed image input may be a tag such as
`…/quasar-node-agent:latest`. On a first install, before anything is created or written, the
seed and then the actor pull each tag and replace it with the registry digest the engine reports
for it; machine state, desired state and the containers carry only digests (ADR 0001). A pull
that fails, or an image with no registry digest, creates nothing (`seed-agent-image-unavailable`
is retried at the next look; an unusable reference is `seed-inputs-invalid`), so no partial
install is left. Inputs are read only on a first install: a moved tag, a redeployed seed or a
restart never changes an installed machine, and updates stay the platform release flow's.
Giving `repository@sha256:<digest>` installs exactly that build.

**Images from a test registry.** Release trust is a seed input too, recorded at first install
(the "Recovery actor" table): to install, and later developer-apply, images from a test
registry, add its namespace and, for a plain-HTTP registry, the registry itself:

```yaml
      QUASAR_UPDATER_ALLOWED_NAMESPACES: <test-registry>:5000/<namespace>,ghcr.io/accreleus/quasar
      QUASAR_PLATFORM_INSECURE_REGISTRIES: <test-registry>:5000
```

The first is what the recovery actor admits a replacement under and what the control plane
checks a developer apply against; the second lets the control plane read such an image's
identity over HTTP. The machine's engine pulls the install's own images, so a plain-HTTP
registry must also be in its `insecure-registries`.

**Behind a reverse proxy.** `QUASAR_TRUSTED_PROXIES` is an optional seed input with the
control plane's own meaning and rules ("Control plane" above; a `/0` or a malformed entry
refuses the install, `token="seed-inputs-invalid"`). Unset, it is empty, which is right for a
console browsed to directly. A proxy pointed at the HTTP port must be named here before the
first-run page can create the admin through it; until then, claim on the console's own HTTPS
port. An owned control plane also runs with `QUASAR_ENV=production`,
so the dev-only `QUASAR_DEV_AGENT_AUTH` can never be switched on.

**What an owned control plane does not take.** Beside the inputs above, the settings a
Compose install passes through `deploy/.env` (a certificate of your own, ICE servers,
placement policy, release repository and token, the catalog registry allowlist
`QUASAR_IMAGE_REGISTRY_HOSTS`, artwork keys, `PUBLIC_BASE_URL`) have no input on an owned
install in this release: the control plane runs with its own defaults. The settings the
console already edits (allowed origins, since migration 0064; release channel, host policy,
registration, app catalog, stored secrets) stay admin settings in the database.

**The machine's shape, to the console.** The recipe tells the control plane which machine it
runs on: `QUASAR_MACHINE_ROLE` (`combined` or `control_only`) and `QUASAR_MACHINE_NODE_NAME`
(the machine's node name). They are set together or not at all (either alone fails
startup), are not operator inputs, and are served as `machine_role` and `machine_node_name`
in the platform identity (`protocol/control-api.md` "The control plane's own machine") from
the control plane's own configuration, so the console names the machine even while its
recovery actor does not answer. On a combined host they also decide, whether or not the
actor answers, that a developer apply to the control plane's own host names only
`node-agent` (its recovery actor moves with the control plane; otherwise 400
`validation_failed`).

**Inputs a newer actor added.** Machine state written by a newer recovery actor may carry
inputs an older one does not know. An older actor (after a revert) ignores unknown recipe
inputs. From 0.6.5 it also skips a saved agent variable it does not know: it logs
`actor-agent-variable-unknown` naming it, does not pass it to the agent, keeps it in the state,
and lets `reconfigure` unset it (but not set a new unknown one). Actors older than 0.6.5 refuse
such a machine: unset the 0.6.4 variables (`QUASAR_WT_CAPACITY`, `QUASAR_WT_REF_RECOVERY`,
`QUASAR_NON_REF_P`) with `reconfigure` before reverting a host to 0.6.4 or older
(`docs/upgrading.md` "Reverting an agent"). `tests/recipe_compose_parity.rs` lists every difference from the
Compose service, each with its reason.

**Status.** `docker exec quasar-recovery quasar-recovery status` prints the inventory, then
one line per service that is not as the machine's role needs it: a missing one, an unhealthy
one (for an unhealthy control plane on your own database, the database's address to check),
and any container in the way. The console shows the machine under Fleet ▸ Releases ▸
Installed, "This machine".

**Correcting an install that did not complete.** An install writes nothing durable until its
inputs and agent image have passed, so a refused install is fixed by correcting the stack
and redeploying the seed. If the actor had already been created and its install failed
(for instance the agent image was removed from the registry in between), correct the stack,
then `docker restart quasar-recovery`: the actor installs once per start, from the seed's
current inputs.

Every 30 s (and at start) it looks once and logs only a change, so each condition is one line:

| Log | Meaning |
|---|---|
| `token="seed-actor-created"` | It created and started `quasar-recovery`. |
| (INFO) `a recovery actor exists; nothing to do` | Any container labelled `io.quasar.platform-service=recovery-actor` for this installation exists, running or stopped, under any name. |
| `token="seed-inputs-invalid"` (ERROR) | A first install's inputs are missing or invalid, or the agent image declares no recipe revision the actor carries; the line names the variable. Nothing is created and the seed stays idle until it is started again with corrected inputs. |
| `token="seed-agent-image-unavailable"` | An image a first install names (the agent's, the control plane's or Postgres's; the line names the variable) cannot be pulled. Nothing is created; tried again at the next look. |
| `token="seed-self-invalid"` (ERROR) | A mount above is missing or is another volume, or its image has no registry digest. Nothing is created. |
| `token="seed-uninstalled"` | `seed.json` says this machine was uninstalled; the seed stays idle. |
| `token="seed-file-unknown-format"` / `seed-file-unreadable` | `seed.json` is of a format other than 1, or invalid; the seed stays idle rather than guess. |
| `token="seed-name-taken"` | A container named `quasar-recovery` exists without this installation's labels (for instance an actor started by hand, below): it is left alone. Remove it and the seed creates the actor. |
| `token="seed-actor-started"` | The one recovery actor was stopped from outside (`docker stop` or `docker kill`, which the engine never restarts): exited with its `unless-stopped` policy intact, and so on the previous look too, at least 30 s earlier. The seed started it again, and it finishes what it was doing (ADR 0007, "An actor stopped from outside", #381). To keep it stopped, stop the seed first, or run `uninstall`. |
| `token="seed-actor-stopped"` | On an installed machine, no recovery actor of this installation has run for two looks in a row, and it is not one the seed starts: its restart policy was disabled (a hand-over's kept actor), it is `dead`, or there are two (#381). Nothing on the machine is replaced or recovered until one runs. The line names the way back, `docker start quasar-recovery.kept 2>/dev/null \|\| docker start quasar-recovery`. |
| `seed-engine-unreachable`, `seed-pull-failed`, `seed-create-failed`, `seed-start-failed` | Retried at the next look. |

**Its own unfinished create.** If the seed stops between creating the actor and starting it
(a crash, an engine restart, a create whose answer it never received), the next look of the
same seed container starts that actor: a container named `quasar-recovery`, never started,
with only the two seed labels and this seed's own container id in `QUASAR_SEED_CONTAINER`
(ADR 0007, "Finishing its own create"). It starts nothing else. A seed redeployed with a new
container id in that window does not recognise the unstarted actor as its own and leaves it,
logging `token="seed-actor-unstarted"`; `docker start quasar-recovery` finishes it.

`docker exec quasar-seed quasar-recovery status` prints what the last look came to; the
image's health check uses it, so a stack manager shows the seed **unhealthy** while it is
idle on something only the operator can clear (every idle row above except
`seed-uninstalled`) and while it has stopped looking; the reason is its one log line. The
image checks every 30 s after a 60 s start period and marks the container unhealthy after
three failures, so a seed idle from its first look reads unhealthy about two minutes
(measured 121 s) after it starts. The
agent image's pull is said once (INFO), then only the WARN above. The console shows the seed's version on the host's "Services
on this machine" card, `unknown` for a running seed whose version the actor could not read,
and "not found" when the recovery actor finds no running seed (a stopped seed re-creates
nothing, so it reads as none: start it again). `SIGTERM` and `SIGINT` stop the seed (and the
actor) with exit 0, the seed holding the stop until an in-progress create and start finish
(at most 8 s).

**The files it reads.** `seed.json` (format 1, `testdata/recovery/seed/README.md`) is
written by the recovery actor the first time it runs: installation id, the actor's own image
by digest, `state: active`. The actor the seed creates has exactly the compiled profile of
`testdata/recovery/seed/profile-1.json`: name `quasar-recovery`, restart `unless-stopped`,
the engine socket, `quasar-machine` and `quasar-recovery-agent` volumes, command `actor`,
the labels `io.quasar.installation` and `io.quasar.platform-service=recovery-actor`, and
`QUASAR_SEED_CONTAINER` naming the seed's container.

### Add host: the one-line command and the stack (#359)

Admin → Fleet → Add host mints one single-use enrollment token (optionally bound to a node
name; one hour by default, up to 30 days) and gives it two ways onto a new GPU host: the
one-line command (default) and, on its second tab, the seed-only stack above for Dockge or
Arcane. Both install two images: by default the installed release's own, its format-2
manifest's `recovery-actor` component as the seed and its `node-agent` component as the agent
(#365), so a new host starts on the control plane's release. Each image is chosen on its own,
first match wins:

| Variable (control plane) | Meaning |
|---|---|
| `QUASAR_ENROLL_SEED_IMAGE` | Override of the seed, `<registry>/quasar-recovery@sha256:<digest>`. The seed's first actor is created from it. On an owned machine it is the seed input of the same name. |
| `QUASAR_ENROLL_AGENT_IMAGE` | Override of the node agent, `<registry>/quasar-node-agent@sha256:<digest>`. On an owned machine it is the seed input of the same name. |
| (the installed release) | Its `recovery-actor` and `node-agent` components. |
| (what the control plane's own machine runs) | On an owned install, the image of the recovery actor that answers on the control socket, by its digest, as the seed; and the image of that machine's one running node agent, when it has exactly one (a combined host whose agent is up), as the agent. So after a developer apply, which is no release, or a release that moved the machine, Add host installs what the machine was moved to rather than what it was installed with (#385). Read with the same 30 s cache as the machine's other facts; an actor that does not answer contributes nothing. |
| `QUASAR_ENROLL_FALLBACK_SEED_IMAGE`, `QUASAR_ENROLL_FALLBACK_AGENT_IMAGE` | The images the machine was installed with, which its recovery actor sets for a revision-2 control plane. A revision-1 control plane has no fallback variables: the actor gives it the override, else the install-time image, as `QUASAR_ENROLL_*`. |

The installed release is the stable-channel release whose commit is this control plane's, as
detection recorded it; a build that is no such release (a branch or edge build, or a release
with only a format-1 manifest) has no release images, so there only the variables apply. The control
plane writes the result into the `/enroll-host.sh` it serves, reading it on every request, and
the dialog reads it back from that script for its stack, so the two cannot name different
seeds. With no image from any of them, the control plane logs a WARN at startup and the dialog
says so and creates nothing. A tag in any of these variables fails startup: the seed refuses one.

Both paths also carry the control plane's own release trust, `QUASAR_UPDATER_ALLOWED_NAMESPACES`
and `QUASAR_PLATFORM_INSECURE_REGISTRIES` when set, into the seed's inputs of the same names,
so the new machine records the trust its control plane checks a developer apply against: it
admits the same namespaces, and pulls over plain HTTP from the same registries. Unset, the
seed keeps its defaults. A value with a quote or a control character fails startup.

The command is

```
curl -fsSL [-k --pinnedpubkey 'sha256//…'] https://<control-plane>/enroll-host.sh \
  | QUASAR_ENROLLMENT='qenr1.…' [QUASAR_NODE_NAME=<name>] sh
```

run as root (or with passwordless sudo) on a machine with Docker. It checks the host (a DRM
render node, `/dev/uinput`, unprivileged user namespaces, the NVIDIA Container Toolkit on
NVIDIA) and loads the app-container AppArmor profile; a failed check stops before anything
is started and prints its fix, which it applies when asked (a `y` at the terminal,
`QUASAR_ENROLL_FIX=1`, or `… | sh -s -- --fix`). Then it pulls both images, starts the seed
exactly as the `docker run` above (`QUASAR_TEMPLATE_ROOT` always set, beside the home root)
and waits until the agent has enrolled. It writes no compose file, `.env` or install
directory. Its own inputs: `QUASAR_HOME_ROOT` (default `/var/lib/quasar/homes`),
`QUASAR_TEMPLATE_ROOT`, `QUASAR_NODE_NAME`, `QUASAR_SEED_IMAGE` / `QUASAR_AGENT_IMAGE`
(override the served images), `QUASAR_ENROLL_APPARMOR_PERSIST=1`, `QUASAR_ENROLL_DRY_RUN=1`
(checks the host and prints the plan and each fix; it applies, pulls and starts nothing, even
with `QUASAR_ENROLL_FIX=1`); `sh enroll-host.sh --help` lists them, piped or downloaded.

**Preparing a host for the stack.** `… | sh -s -- --fix-only` (or `QUASAR_ENROLL_FIX_ONLY=1`)
runs the host checks, applies each failed one's fix, loads and persists the AppArmor profile,
and stops: it needs no enrollment string and pulls and starts nothing. It is the one-line
command's host preparation for a machine that then takes the Dockge or Arcane stack; with a
dry run it is refused as contradictory.

- **Run again** on an installed machine (one with a recovery actor), it starts and changes
  nothing and reports the agent. A run interrupted before the recovery actor existed is
  completed by running the command again (its seed is replaced).
- **A refused string** (expired, already used, bound to another node name, a live agent under
  that name, a certificate that does not match its pin): on a machine this run installed, the
  install is taken away again and the message says to create a new command. On a machine
  installed earlier, the install keeps the string it was installed with, so run the new
  command with `QUASAR_RESET_IDENTITY=1`: it removes this machine's seed, recovery actor, node
  agent and their volumes (the agent's saved identity included, never the homes) first. It
  refuses on a machine that holds a control plane or Quasar's Postgres, or their volumes. The
  unlabelled `quasar-recovery-agent` volume goes too unless a container still mounts it; then
  the run names what it left in place. Afterwards the run reports the host as enrolled afresh.
- **A machine removed from the console** (or uninstalled keeping its data) is added back by the
  command without `QUASAR_RESET_IDENTITY`: it clears the old install the same way, then
  installs afresh.
- A machine still running the pre-RH06 Compose-installed agent, or a seed a stack manager
  started, is refused with what to remove first.

With the stack, preparing the host is the operator's job; the host's readiness card lists
what is missing once it enrolls.

### Agent variables (#448)

On a GPU or combined host, the seed also takes the node agent's own settings, by their
usual names. The first install records them in machine state (`machine.json`
`inputs.agent_variables`), and the recovery actor sets them in the agent's environment
over its defaults. Like every seed input they are read once, on a clean machine. To change
one on an installed machine, use `reconfigure` (below), which re-creates only the node
agent:

```sh
docker exec -it quasar-recovery quasar-recovery reconfigure --yes QUASAR_APP_MOUNT_ALLOW=/mnt/games,/mnt/saves:rw
docker exec -it quasar-recovery quasar-recovery reconfigure --yes QUASAR_APP_MOUNT_ALLOW=   # removes it
```

The agent variables are the documented node-agent `QUASAR_*` settings in the "Node agent"
sections above, except the ones the install owns and the dev/test-only ones. The list is
`AGENT_VARIABLES` in `node-agent/crates/quasar-recovery/src/recipe/mod.rs`. The seed
ignores any other name; `reconfigure` refuses one, and refuses every agent variable on a
control-only machine. Not agent variables:

- **Owned by the install:** `QUASAR_ENROLLMENT`, `QUASAR_ENROLLMENT_FILE`,
  `QUASAR_RECOVERY_SOCKET`, `QUASAR_CONSOLE_ACCESS`, `QUASAR_PULSE_IMAGE`,
  `QUASAR_RENDER_NODE`, `QUASAR_HEALTH_ADDR`, `QUASAR_GPU_NVIDIA`,
  `QUASAR_NVIDIA_DRIVER_VOLUME`, `QUASAR_NVIDIA_DRIVER_HOST_PATH`,
  `QUASAR_APP_ENGINE_GROUPS`, `QUASAR_ALLOW_PLAINTEXT_AGENT`. `QUASAR_TEMPLATE_ROOT`,
  `QUASAR_APP_PUID`, `QUASAR_APP_PGID` and `QUASAR_CONTAINER_NETWORK` are seed inputs in
  their own right.
- **Dev and test only:** `QUASAR_BITRATE_KBPS`, `QUASAR_CODEC`, `QUASAR_H264_PROFILE`,
  `QUASAR_USE_TEST_SRC`, `QUASAR_USE_TEST_AUDIO`, `QUASAR_SYNTHETIC_GPU_CAPACITY`,
  `QUASAR_DIAG_NO_OBS`, `QUASAR_MEDIA_PROBE_DUMP`.

A setting Admin → Hosts also manages (the encoder and ABR knobs, for example) is the
host's deployment baseline: a per-host override in the console still wins.
`QUASAR_APP_MOUNT_ALLOW` is set only here. It decides which host paths a session can see,
and that decision belongs to the host, not the control plane.

### Library drives: preparing the host

A library drive (`GLOSSARY.md`) is one directory on one host that an admin declares under Library ▸
Sources. **No node agent supports library drives yet.** Do not declare one until that part ships: while
a drive's directory is reserved on a host whose agent does not support drives, no new session starts there.

Choose the directory and its aliases first ("Library drives: names and aliases" above). Then the host
needs all of this. The console shows the commands with the drive's own path filled in:

1. The disk is mounted and the directory exists on it.
2. The directory belongs to the user the Steam app runs as, and no other user can write to it. That user
   is `QUASAR_APP_PUID`:`QUASAR_APP_PGID` on that host, `1000:1000` when they are unset, or the app's own
   `PUID`/`PGID` when it sets them.
3. It holds a regular file named `.quasar-library-drive`. This marker is how the agent tells a mounted
   disk from an empty mount point.
4. `QUASAR_APP_MOUNT_ALLOW` lists the directory, or one above it, with `:rw`. **`reconfigure` replaces the
   whole list and restarts the agent: entries you leave out are lost, and that host's sessions end.** Read
   the list first, add the new entry to it, and look at the plan with `--dry-run` before `--yes`:

```sh
docker exec quasar-node-agent printenv QUASAR_APP_MOUNT_ALLOW
docker exec -it quasar-recovery quasar-recovery reconfigure --dry-run 'QUASAR_APP_MOUNT_ALLOW=<the list>,/mnt/disks/games:rw'
```

## Recovery actor (`quasar-recovery`, RH-06)

The Quasar-owned container that creates this machine's platform services through the
Engine API (`GLOSSARY.md` "Recovery actor"; `docs/rh06/2026-09-24-architecture.md`). It
installs a GPU host, a combined host or a control-only host (the Seed section above). The
seed creates it (above); it can still be
started by hand, as below. Image: `quasar-recovery` (`deploy/Dockerfile.recovery`,
built by `deploy/build-images.sh recovery`). Inputs are environment variables, so a
manager's stack can carry them; they are read **only on a clean machine**, from the seed's
container when the seed created the actor (`QUASAR_SEED_CONTAINER`, set by the seed), else
from its own environment. Once machine state exists (`machine.json` in the `quasar-machine`
volume) it wins, and a later start's inputs are ignored (a differing home root is logged
`token="actor-input-ignored"`). An actor keeps the fields of `machine.json` it does not know and
writes them back, so an older actor put back by a revert leaves a newer one's state intact. A seed-created actor takes the installation id from its
own container's label, so the seed, machine state and `seed.json` name one installation.
A machine installed before `seed.json` existed (an actor started by hand, then replaced by a
seed) is labelled with a new installation while machine state keeps the old one; the actor
logs `token="actor-installation-label-differs"` and the seed `seed-name-taken`. Remove the
actor once more (`docker rm -f quasar-recovery`) and the seed re-creates it with the
installation `seed.json` now names.
On its first start it writes `seed.json` if there is none (`token="actor-seed-file-unwritten"`
when it cannot tell its own image digest). It reports the seed it finds, by the container
named in `QUASAR_SEED_CONTAINER` or else by any running
`quasar-recovery seed` container, as `seed.version` in its status (the image's `org.quasar.version` label, or `unknown`
when it cannot be read), which the agent
registers as `seed_version`.

| Variable | Default | Notes |
|---|---|---|
| `QUASAR_ROLE` | `gpu` | `gpu`, `combined` or `control-only`; anything else is refused at start (`token="actor-role-invalid"`). |
| `QUASAR_ENROLLMENT` | — (**required** on a GPU host's first install) | The `qenr1.…` string from Admin → Fleet → Add host. Stored as a 0600 secret in machine state and handed to the agent as the read-only file `QUASAR_ENROLLMENT_FILE`; never put in the agent's environment. Read only on the first install: once machine state exists the stored secret wins and this value is ignored (logged at INFO), whatever a later start carries. A `docker run` container's environment cannot be edited, so the value stays visible in `docker inspect quasar-recovery` until the actor is recreated without it; the token is single-use and expires, so after enrollment it enrolls nothing. |
| `QUASAR_HOME_ROOT` | — (**required** on first install of a machine with an agent) | Host path of the homes root; bound into the agent at the same path, and the control plane's `QUASAR_HOME_ROOT` on a combined host. Optional on a control-only host. |
| `QUASAR_TEMPLATE_ROOT` | `templates` beside the home root | Host path of the templates root; bound at the same path. The default is the agent's own (`{QUASAR_HOME_ROOT}/../templates`, normalised: `/srv/quasar/homes` → `/srv/quasar/templates`); `/var/lib/quasar/templates` on a machine with no home root. A machine installed before this default keeps the root its machine state recorded. |
| `QUASAR_NODE_NAME` | the engine host's name | The agent's `NODE_NAME`; on a combined host also the node name its local enrollment token is bound to. |
| `QUASAR_AGENT_IMAGE` | — (**required** on first install of a machine with an agent) | The node-agent image, as `repository@sha256:<digest>` or a tag (**pinned at first install**, below). The image must carry an `org.quasar.recipe` revision this actor carries (on a combined host, 2 or later), else the install stops with `recipe_unsupported` before anything is created. On a combined or control-only machine it is also the agent image the control plane's Add host installs on new GPU hosts (`QUASAR_ENROLL_AGENT_IMAGE`, #359), beside this machine's own recovery image as their seed (`QUASAR_ENROLL_SEED_IMAGE`); a control-only machine creates no agent from it, and without it Add host has no agent to offer. Both are recorded at install and reach a revision-2 control plane as `QUASAR_ENROLL_FALLBACK_*`, below the installed release's images (#365). |
| `QUASAR_ENROLL_SEED_IMAGE`, `QUASAR_ENROLL_AGENT_IMAGE` | unset | A combined or control-only machine: overrides of the seed and node-agent images its control plane's Add host installs, as `repository@sha256:<digest>` or a tag (pinned at first install). Recorded at install and passed to the control plane under the same names; unset, Add host offers the installed release's images, then this machine's install-time ones. |
| `QUASAR_APP_PUID`, `QUASAR_APP_PGID`, `QUASAR_CONTAINER_NETWORK` | unset (the agent's defaults: image user, `none`) | Host defaults for the agent's app containers, with the agent's own meanings ("Node agent — app container & runtime"): numeric ids (Unraid: `99`/`100`), and `none`, `bridge` or `host`. Seed inputs recorded at first install and set on the agent (a GPU host's or a combined host's); an invalid value refuses the install (`token="seed-inputs-invalid"`). Unset renders exactly the agent container it always did. |
| `QUASAR_CONTROL_PLANE_IMAGE` | — (**required** on a combined or control-only first install) | The control-plane image, as `repository@sha256:<digest>` or a tag (pinned at first install), of a recipe revision this actor carries (`org.quasar.recipe`, stamped by `deploy/build-images.sh control`). |
| `QUASAR_POSTGRES_IMAGE` | the `postgres:16-alpine` digest this release carries | A Quasar-owned database's image, by digest or tag (pinned at first install). Created once, never updated (#352 R1). Refused together with `QUASAR_DATABASE_HOST`. |
| `QUASAR_PUBLIC_HOST` | unset | The name or address the console is reached by: a SAN on the control plane's self-signed certificate (the control plane's own `QUASAR_PUBLIC_HOST`). Set it: the control plane's container cannot see the machine's LAN address by itself. |
| `QUASAR_TLS_HOSTS` | unset | More certificate SANs, comma-separated (the control plane's own `QUASAR_TLS_HOSTS`). |
| `QUASAR_TRUSTED_PROXIES` | unset (empty) | The reverse proxies in front of the console, with the control plane's own meaning and rules (a `/0` or a malformed entry refuses the install). Recorded at first install and passed to the control plane. |
| `QUASAR_HSTS_MAX_AGE` | unset (off) | HSTS seconds on the console's HTTPS listener, with the control plane's own meaning and warning (top of this file): a whole number, `0` to `2147483647`; anything else refuses the install (`token="seed-inputs-invalid"`). Needs a control-plane image of recipe revision 4 or later: `reconfigure`, and a first install with an older image, stop before anything moves and name the revision. A seed from before this release does not know the input, so it installs without HSTS and says nothing: use this release's seed, or `reconfigure` after the update. `restore` back to a release before this one starts that release's control plane without HSTS; the value stays recorded and applies again at the next update. |
| `QUASAR_AGENT_REGISTER_TIMEOUT_S` | unset (`5`) | The pre-auth agent register window, with the control plane's own meaning (top of this file): whole seconds, 5 to 30; anything else refuses the install (`token="seed-inputs-invalid"`). Needs a control-plane image of recipe revision 6 or later: `reconfigure`, and a first install with an older image, stop before anything moves and name the revision. `restore` back to a release before this one starts that release's control plane without it (its window was 11 s); the value stays recorded and applies again at the next update. |
| `QUASAR_PLAY_DOCUMENT` | unset (`true`) | The `/play` off switch, with the control plane's own meaning (top of this file): a boolean (`1`/`0`, `true`/`false`); anything else refuses the install (`token="seed-inputs-invalid"`). Needs a control-plane image of recipe revision 5 or later: `reconfigure`, and a first install with an older image, stop before anything moves and name the revision. A seed from before this release does not know the input and ignores it: use this release's seed, or `reconfigure` after the update. `restore` back to a release before this one starts that release's control plane without it; the value stays recorded and applies again at the next update. |
| `QUASAR_HTTP_PORT`, `QUASAR_TLS_PORT` | `8080`, `8443` | The host ports of the control plane's HTTP (agents, `/health`) and HTTPS (console) listeners. |
| `QUASAR_DATABASE_HOST` | unset | Makes the database **the operator's own** (#352 R1-Q1): no Postgres is created, the console shows "Your own", and Quasar never dumps, restores or upgrades it. With `QUASAR_DATABASE_PORT` (5432), `QUASAR_DATABASE_USER` (`quasar`), `QUASAR_DATABASE_NAME` (`quasar`), `QUASAR_DATABASE_SSLMODE` (`disable`) they are copied into machine state at first boot and passed to the control plane under the same names. |
| `QUASAR_DATABASE_PASSWORD` | — (**required** with `QUASAR_DATABASE_HOST`) | The operator's database password: copied into machine state's secrets at first boot and given to the control plane only as a file (`QUASAR_DATABASE_PASSWORD_FILE`). Not read again once installed, so it can then be removed from the stack. Refused without `QUASAR_DATABASE_HOST` (a Quasar-owned database generates its own). |
| `QUASAR_AWAIT_RESTORE` | unset | `1` (or `true`/`yes`/`on`): a fresh combined or control-only install holds its first control plane back until `restore --dump -` has loaded a pre-RH-06 install's dump (#380, "A pre-RH-06 install's dump" below). Read only at the first install. Refused with `QUASAR_DATABASE_HOST` (load your own database with your own tools) and on a GPU host; any other value refuses the install. Not a `reconfigure` input. |
| `QUASAR_DOCKER_SOCKET_HOST_PATH` | `/var/run/docker.sock` | Only when the actor cannot inspect its own container: the daemon-host path of the engine socket it binds into the agent. Normally learned from the actor's own mount. |
| `QUASAR_MACHINE_DIR` | `/var/lib/quasar-machine` | Where the `quasar-machine` volume is mounted. The actor refuses to start without it rather than keep state in its container layer. |
| `QUASAR_MACHINE_DIR_HOST_PATH` | learned from the actor's own mount | Only when the actor cannot inspect its own container: the daemon-host path of the machine-state directory, whose `dumps/` the pre-update dump helper binds (#364). Normally the `quasar-machine` volume's mount point, which needs the engine's `local` volume driver. |
| `DOCKER_HOST` | `unix:///var/run/docker.sock` | The engine, with the same refusals as the agent (`DOCKER_CONTEXT`, TLS and API-version selectors are refused). |
| `QUASAR_UPDATER_ALLOWED_NAMESPACES` | `ghcr.io/accreleus/quasar` | The registry namespaces this machine's actor will pull platform images from ("Release trust" below). **A seed input** (#361): read from the seed's container at first install like the other inputs, checked, and recorded in machine state (`machine.json` `inputs.trust`), which the actor uses from then on; the seed-created actor's own environment holds none (ADR 0007's frozen profile). A developer apply from a test registry needs that registry's namespace here, set on the seed before the first install; `reconfigure` (#366) changes it later. On a control-plane machine the control plane is given the same list (its developer-apply check). A machine installed before these were recorded uses the actor's own environment, as before. |
| `QUASAR_UPDATER_SIGNATURE_MODE`, `QUASAR_UPDATER_TRUSTED_KEYS`, `QUASAR_UPDATER_MANIFEST_BASE_URL`, `QUASAR_UPDATER_MANIFEST_TIMEOUT_S` | `verify`, the org's release key, the org's GitHub Releases, `15` | ADR 0003 release signatures, verified by the actor ("Release trust" below). Seed inputs recorded at first install, exactly as the allowlist above (machine state wins over the actor's own environment once recorded). A developer apply names no release version, so `require` refuses it `signature_missing`. An invalid value refuses the install before anything is created (`token="seed-inputs-invalid"`), or stops a hand-started actor (`token="actor-trust-config-invalid"`). |
| `QUASAR_PLATFORM_INSECURE_REGISTRIES` | unset | A combined or control-only machine: the plain-HTTP registries (`host[:port]`, comma-separated) its control plane may read a developer apply's image identity from, for a test registry. A seed input, recorded like the allowlist and passed to the control plane. The engine pulling from such a registry needs it in its own `insecure-registries`. |
| `RUST_LOG` | `info` | Every WARN/ERROR carries a `token=`. |

**NVIDIA detection.** When the device probe finds an NVIDIA render node, the actor asks
the engine, just before it creates the agent (on install and on an update alike), with a
second disposable probe that requests the GPU the way the agent's recipe revision will
(RH-07 #399). From revision 3 that is the way every Quasar container on this engine asks;
before it, always `--gpus all`:
- **by CDI** (`nvidia.com/gpu=all`) on Podman, and on a Docker that reports an NVIDIA CDI
  device;
- **by `--gpus all`** on a rootful Docker that reports none. An app container asked this
  way is also given `NVIDIA_DRIVER_CAPABILITIES=compute,utility,display` (#413): the
  legacy hook behind `--gpus` adds `/dev/nvidia-modeset` only for `display`, and the
  driver volume's Vulkan driver cannot start without it (CDI always injects it);
- **not at all** on a rootless Docker that reports none: the agent is installed without the
  NVIDIA shape (`token="actor-gpu-injection-unavailable"`) and readiness `runtime_cdi`
  fails, naming host preparation (`deploy/prepare-host.sh` writes the CDI specification).
  Nothing falls back to more privilege.

Then:
- It starts and finds the NVIDIA control node inside (an engine may accept a request and
  ignore it, as rootless Podman does with `--gpus`): the NVIDIA shape is installed
  (`token="actor-gpus-served"`) and that yes is recorded in machine state, with the request
  it answered. A later create whose revision renders a different request asks again.
- The engine refuses the device request ("could not select device driver", or with CDI enabled "failed to discover GPU vendor from CDI") or the probe
  finds no NVIDIA device: the agent is installed without the NVIDIA shape, pointed at the machine's
  other GPU if it has one (`token="actor-gpus-refused"`, with the reason), and RH-02
  readiness reports the gap. The no is not recorded: the next time the agent is created
  (after removing it, for instance once the toolkit is installed) the engine is asked again.
- The engine does not answer, or fails for another reason (a timeout, a transient 5xx):
  asked up to 3 times (`token="actor-gpus-probe-retry"`), then the start fails
  (`token="actor-resume-failed"`) before the agent is created, with nothing recorded. Any
  other failure (a missing image, a name conflict) fails the start at once.
- A container this actor did not create that holds a helper's name (`quasar-gpu-probe`,
  `quasar-secrets-writer`) is left untouched, stops the start
  (`token="actor-helper-name-taken"`) and is listed in status `conflicts`.

**Replacing the node agent (#360).** The agent relays a `release_apply` to its actor over
the agent socket (`POST /v1/submit`), which may name only `node-agent` and
`recovery-actor` (the actor only on a GPU host; see "Replacing the recovery actor"
below). Components are replaced in the order sent. The actor journals
every phase to `journal/<request-id>.json` in machine state before acting on it, pulls,
stops the old agent, disables its restart policy and renames it
`quasar-node-agent.kept`, creates and starts the new one, and waits up to 300 s (or the
request's `wait_timeout_s`) for it to run and report healthy. A new agent that does not
is removed and the kept one put back (`restored: true`, ADR 0004); a verified one
replaces it and the kept one is removed. One attempt at a time; a re-post of the same
request id is answered from the journal. If the actor, the engine or the machine
restarts part-way, the next start settles the attempt before anything else: interrupted
before the old agent was touched, it ends `failed`/`interrupted` with nothing changed;
after, it continues to verification. Nothing is retried on its own. A request id is
admitted once per machine, ever (`journal/used-ids` outlives pruned journals). A journal
file that cannot be read (corrupt, or written by a newer actor) stops everything: submits
answer `busy`, status reports it in flight, and a start settles nothing
(`token="actor-journal-unreadable"`) until an operator deals with the file. Tokens:
`actor-attempt-failed`, `actor-verification-failed`, `actor-submit-refused`,
`actor-journal-write-failed`. `docker exec quasar-recovery quasar-recovery status`
shows the last attempt's result.

**Replacing the recovery actor (#362).** A request naming `recovery-actor` is a
hand-over (`docs/rh06/2026-09-24-architecture.md` §5.6): the running actor creates
`quasar-recovery.next` from its recipe, keeping its own `QUASAR_SEED_CONTAINER` and
`RUST_LOG` (and its `QUASAR_UPDATER_*` only on a machine whose state records no release
trust: recorded trust wins over the variables), starts it, and waits up to 60 s for its
ready marker (`handover/<request-id>.ready` in machine state). It then stops serving and
releases `actor.lease`; the successor takes it (`token="actor-handover-taking-over"`),
stops the old actor, disables its restart policy, renames it `quasar-recovery.kept`, takes
the name `quasar-recovery`, and verifies: it answers on each of its own sockets within 60 s
(time the container engine does not answer is not counted, up to ten minutes, so a
live-restore daemon restart does not fail a healthy successor), and on a GPU host the node
agent polls this attempt's status on the agent socket (`GET /v1/status?request_id=<id>`)
within a further 60 s. Its relay makes that call throughout an attempt and, when it connects
to a socket that is still dark (a daemon restart can start it first), keeps asking for up to
90 s and then adopts the attempt (`token="release-actor-dark"` if it never answers). Nothing
else counts: the image's healthcheck and an operator's `quasar-recovery status` mark their
requests as the actor's own and name no attempt. An agent that is down leaves the successor
unverified. Only then is `.kept` removed and `seed.json` rewritten to name the new image
(`token="actor-seed-file-updated"`). A write that fails is only a warning, and the verified
actor writes it again at every later start, while its attempt journal is kept
(`token="actor-seed-file-healed"`; `actor-seed-file-stale` while it still fails,
`actor-seed-file-differs` for an actor no journal shows verified). A successor that never becomes ready, never takes the
lease, fails to verify, or is started three times without verifying is removed and the
previous actor runs again: `failed`, `restored: true`. Every restart point settles to a
stated outcome, and throughout at least one container carries the actor's two seed
labels, or an unlabelled one holds the actor's name, so the seed never creates an actor
beside a hand-over. Only the two actors of a hand-over wait for the lease
(`token="actor-lease-waiting"`); any other actor process exits
(`token="actor-lease-unavailable"`) when the lease is held, when a party to an open
hand-over still exists, or when another container holds the name `quasar-recovery`, so a
duplicate actor never takes the machine in the moment the lease changes hands. An actor
that cannot take the name back after a failed hand-over serves nothing and exits
(`token="actor-name-not-taken"`). The one case needing a person, a successor that cannot
start at all after the old actor was stopped, is fixed by
`docker start quasar-recovery.kept 2>/dev/null || docker start quasar-recovery` (the old
actor is under the first name, or under the second when the successor stopped between
stopping and renaming it; it then takes the lease and restores itself); removing every `quasar-recovery*` container instead lets the
seed re-create the last verified actor. An attempt naming the actor and the agent moves
the actor first; a later failure restores only the agent, and the actor stays on the new
image (the output says so). After an attempt that replaced the actor, the agent
reconnects once (`token="release-actor-redial"`) so its `register` reports the new actor.
A hand-over may replace an actor started by hand without the installation's labels: it is
the actor handing over. An actor whose container carries `com.docker.compose.*` labels is
declared by an external manager, which only the seed may be (ADR 0007), and a request to
replace it is refused `owner_conflict` with nothing changed.

**One socket, one name.** On a GPU host the actor listens at `/run/quasar-recovery/agent.sock`, inside the `quasar-recovery-agent` volume it mounts read-write; that path is fixed, not an actor input. On a combined or control-only machine the same volume holds one subdirectory per socket: the agent socket at `agent/agent.sock` and the **control socket** at `control/control.sock` (owned by the control plane's uid, 1000). Each container is given only its own subdirectory, bound read-only by the volume's daemon-host path (Engine API 1.40 has no volume sub-paths; the seed's frozen profile mounts one socket volume): the agent sees `/run/quasar-recovery/agent.sock` as on a GPU host, the control plane `/run/quasar-recovery/control.sock` (`QUASAR_RECOVERY_CONTROL_SOCKET`). A request on the control socket is the control plane's, one on the agent socket the agent's. This needs the engine's `local` volume driver, which reports a host path for the volume. The agent it creates mounts the same volume read-only at the same path and is told where through `QUASAR_RECOVERY_SOCKET` (see "Node agent — connection & identity"), which the actor's recipe sets. Both names come from one constant module (`quasar_runtime::owned_install`), so the two sides cannot drift.

**A migrating control-plane update, and `restore` (#364).** On a combined or control-only
machine a control-plane step that migrates the database (the request says so, or the new
image's `org.quasar.schema.version` is above the running one's) is never restored
automatically (ADR 0004 amendment):
- **Quasar's own database.** After the pull and before the old control plane stops, the actor
  measures the database, refuses `backup_failed` unless the machine has its size plus a tenth
  (at least 64 MiB) free, and dumps it (`pg_dump --format=custom`, in a disposable
  `quasar-db-helper` container from the machine's own Postgres image, on the platform network)
  into `dumps/` in machine state, checking the dump reads back before it counts. A dump that
  fails, does not fit or does not read back refuses the step `backup_failed`: the control plane
  was not replaced and the database was not touched. The last three dumps are kept, each
  `dumps/<name>.dump` beside `dumps/<name>.json` (its schema version, sha256, and the control
  plane and recipe revision it was taken under); status lists them and reports
  `dump_free_bytes`, which the control plane's `backup_space` preflight reads.
- **The operator's own database.** The request must carry `external_backup_confirmed`, else it
  is refused `backup_unconfirmed` before anything stops. Quasar never dumps it.
- Before the new control plane starts, `schema-floor.json` in machine state records the schema
  it may migrate to. No control plane whose image declares a lower schema is ever created,
  started or put back on this machine after that (`token="actor-resume-failed"`, "an older
  control plane never runs against a newer schema"), until a restore lowers it. So once the
  floor is raised, going back to the older control plane always takes a full `restore`, even
  when the new one never got to migrate (its start was refused, or its container was
  removed): nothing else lowers the floor. A later migrating update is refused
  `backup_failed` while the database is ahead of the control plane this machine last
  verified (a failed migrating update nobody restored): a dump of it could not be restored.
- If the new control plane does not verify, the old one stays kept and disabled. On Quasar's
  own database the new one is left as it is (it matches the migrated schema, and serves the
  console if it can; the restore stops it). On the operator's own database it is stopped with
  its restart disabled: left running, its next boot would migrate the backup the operator
  restores. On either, one that never started is removed, since the actor's next start would
  otherwise start it and run its migration outside the update. A finished attempt's journal
  keeps only the request fields an older actor reads. The attempt ends `failed`, names its dump
  (`pre_update_dump`), and its output and the actor's log
  (`token="actor-migrating-control-plane-failed"`, field `restore`) end with the one command to
  go back, run on that machine:

  ```
  docker exec quasar-recovery quasar-recovery restore --dump <name> --to <version>
  docker exec quasar-recovery quasar-recovery restore --to <version>      # your own database: stop the control plane, restore your backup, then this
  docker exec quasar-recovery quasar-recovery restore --list              # the dumps kept here
  ```

  `--to` is the version the control plane was on (the dump records it); a dump that returns to
  another version is refused. The command talks to the actor over an operator socket in the
  actor's own container (`/run/quasar-operator/operator.sock`, the one `reconfigure` uses; in
  no volume, so only `docker exec` reaches it) and
  follows the restore to its end. Before anything is touched the restore checks the dump's
  checksum, that `pg_restore` reads it, that it is not marked dirty, and that its schema is the
  one the control plane it returns to declares; a corrupt or mismatched dump is refused with
  nothing changed. Then it writes `database-hold.json` (no control plane is created or started
  while it exists, `token="actor-control-plane-held"`), stops this machine's control planes,
  drops and re-creates the database and loads the dump in one transaction, creates that
  control plane afresh from its recipe, and waits for it to report healthy. A restart part-way
  continues it; a load that stops short (a helper error, or an engine restart mid-load) keeps
  the hold and says the database may now be empty (do not start the control plane by hand);
  the same command can always be run again. Once a restore has succeeded its dump is marked
  restored and the restore point is cleared, so running the printed command again is refused;
  `--force-again` restores the same dump anyway, discarding everything written since. On the
  operator's own database there is no dump: the command refuses while a control plane runs
  (`docker stop quasar-control-plane` first, or its next boot migrates the restored backup
  again), checks the live schema matches the version named, then starts that control plane.
  Dumps and the final `uninstall --purge` dump are written `0600`. Beside the dumps this
  machine's actor took, one more kind is restored: a pre-RH-06 install's (below).
- **A pre-RH-06 install's dump, into a fresh install (#380).** A combined or control-only
  machine installed with `QUASAR_AWAIT_RESTORE=1` on its seed (Quasar's own database only)
  writes `database-hold.json` before machine state (`token="actor-awaiting-restore"`), creates
  its Postgres, and creates no control plane, nor a combined machine's agent, until a restore
  (`token="actor-control-plane-held"` on every start). The operator then loads the old stack's
  `pg_dump --format=custom` file from stdin:

  ```
  docker exec -i quasar-recovery quasar-recovery restore --dump - < quasar-move.dump
  ```

  The command copies the file into `dumps/` as `import-<stamp>.dump` (`0600`, never listed or
  pruned as a pre-update dump) and submits it. It is accepted only while this machine has never
  created a control plane (no record and no container), and without `--to`. Before anything is
  touched the restore checks that `pg_restore` reads the whole archive, that its
  `schema_migrations` row is not dirty, and that its schema is **at or below** the installed
  control plane's (`org.quasar.schema.version`); a newer dump, a plain-SQL dump and a corrupt one
  are refused with nothing changed. The load is the same as a restore's, followed by one
  statement that sets every host to `offline`: their agents belonged to the old install, and a
  row left `online` or `draining` would read as a live agent and refuse the re-enrollment onto its
  node name (control-api.md "Redemption"). A drained host is drained again once it is re-added,
  unless the dump is older than schema 88, which kept a drain only in the status. Then the
  schema floor is raised to the installed
  control plane's schema, the hold goes, and the install creates its control plane (and a
  combined machine's agent, enrolled with the local token under `QUASAR_NODE_NAME`), whose first
  boot migrates the data; the restore ends once it reports healthy. The copied file is removed
  whenever the restore ends, so after a failure before the control plane was created the same
  command is run again with the same file; after it was created, only a reinstall
  (`uninstall --purge`, then the seed with `QUASAR_AWAIT_RESTORE=1`) loads another dump. GPU hosts
  are re-added from Add host under their old node names, which lands on their old host rows: the
  history and `user_homes` they keep stay theirs. Values the old control plane stored encrypted
  (`/v1/admin/secrets`) were under the old `QUASAR_SECRET_KEY` and are entered again.

On start the actor takes the machine's lease (`actor.lease`; a second actor on the same
volume exits, `token="actor-lease-unavailable"`, unless it is one of a hand-over's two
actors, which waits), creates machine state, detects the GPU
with a disposable probe container, and creates `quasar-node-agent` from its recipe with its
volumes (`quasar-agent-data`, `quasar-node-agent-secrets`, and `quasar-nvidia-driver` on an
NVIDIA host whose engine serves the GPU). A second start on an installed machine changes
nothing; an interrupted install is completed by the next start. A failed install (an
unreachable engine, an owner conflict) logs `token="actor-resume-failed"`, keeps serving
status (`stale: true` while the engine does not answer) and is retried only on the next
start. `docker exec quasar-recovery quasar-recovery status` prints the machine inventory.
A GPU host started by hand (the seed then logs `token="seed-name-taken"` and leaves this
unlabelled actor alone; remove it with `docker rm -f quasar-recovery` and the seed creates
the labelled one on the same machine state):

```
docker run -d --name quasar-recovery --restart unless-stopped \
  --security-opt label=disable \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v quasar-machine:/var/lib/quasar-machine \
  -v quasar-recovery-agent:/run/quasar-recovery \
  -e QUASAR_ENROLLMENT='qenr1.…' \
  -e QUASAR_HOME_ROOT=/srv/quasar/homes \
  -e QUASAR_AGENT_IMAGE=<registry>/quasar-node-agent@sha256:<digest> \
  <registry>/quasar-recovery@sha256:<digest> actor
```


### Taking a machine apart: remove host and `uninstall` (#366)

A GPU host is removed from the console: Admin → Fleet → the host → Remove host. The control
plane drains it, waits for its sessions to end, and sends `host_remove`; the host's recovery
actor records the removal, removes the node agent, then itself. Homes and volumes stay, and
so does the seed, which from then on stays idle (`token="seed-uninstalled"`). Forget the host
once the console reads it removed. A host whose agent is not connected cannot be removed this
way: the route answers 409 `host_offline` ("this host's agent is not connected, so its
recovery actor could not be asked; nothing was removed"). An owned host whose agent is gone
keeps an admission hold and so reads `draining`, never `offline`; the console tells it is not
connected by six missed heartbeats (about a minute). A removal that stops part-way leaves the
host visibly there: Retry removal on its page, the recovery actor's next start, or `uninstall`
on the machine finishes it.

**Bringing a removed GPU host back** is Add host: create a command with the same node name and
run it on the machine. The one-line command finds the removed install, clears it (its volumes
and the agent's old identity; never the homes, which are host directories) and installs
afresh, and the control plane keeps the host's history under its node name. The new
enrollment lifts the drain the removal took, and only that one: a drain an admin set before
the removal, and every platform hold, stay. If clearing the removed install fails, the
command prints what the recovery actor's `uninstall` said. The same holds
after a GPU host's `uninstall` that kept its data. A kept-data `uninstall` is otherwise for
decommissioning or moving a machine: there is no command that reinstates the old install on
its kept data.

Any machine, a combined or control-only one included, is taken apart on the machine, with the
console up or down, by running the recovery image with `uninstall` in its own container. The
seed runs that image and outlives an uninstall, so take the image from it (or name the
`quasar-recovery@sha256:…` digest yourself):

```sh
docker run --rm -it -v /var/run/docker.sock:/var/run/docker.sock \
  -v quasar-machine:/var/lib/quasar-machine \
  "$(docker inspect -f '{{.Config.Image}}' quasar-seed)" uninstall
```

For `--purge`, which refuses while a seed exists, note the image first:
`img=$(docker inspect -f '{{.Config.Image}}' quasar-seed)`, remove the seed the way you started
it, then run the same command with `"$img" uninstall --purge`. Each uninstall prints the exact
command, with the image, to run next.

- It marks the machine uninstalled first (`uninstalled.json`, and `seed.json` `uninstalled`),
  so neither the seed nor an actor started by hand brings anything back
  (`token="actor-machine-uninstalled"`), then stops the recovery actor, then removes this
  installation's containers in reverse order: node agent, control plane, Postgres, recovery
  actor. It never touches a container the installation did not create.
- It keeps the database volume, the machine-state volume, the agent's identity and the homes.
  It refuses while the recovery actor has an attempt in flight, and inside the actor's own
  container. Interrupted, it leaves the machine down; running it again finishes it.
- `--purge` also deletes this installation's volumes and network and empties machine state.
  It needs a typed confirmation: at a terminal it asks for the node name, or pass
  `--confirm <node name>` (or the installation id). It refuses while a seed is on the machine:
  remove the seed first, the way you started it. For a Quasar-owned database it first takes a
  final `pg_dump` (custom format) into the `quasar-final-dump` volume, which a purge never
  deletes, or into `--dump-to <absolute host directory>`; if the dump fails nothing is deleted.
  An operator's own database is never dumped or touched. Afterwards remove the emptied volume
  with `docker volume rm quasar-machine`. `--confirm` and `--dump-to` without `--purge` are
  refused.
- The one-line command's `QUASAR_RESET_IDENTITY=1` runs `uninstall --purge` for the
  installation it finds, from its containers, its labelled volumes or machine state, with the
  seed's image when the installed recovery actor predates `uninstall`.

### Changing machine inputs: `reconfigure` (#366, #386)

Run inside the recovery actor, which holds the machine's lease:

```sh
docker exec -it quasar-recovery quasar-recovery reconfigure --dry-run QUASAR_HOME_ROOT=/mnt/homes
docker exec -it quasar-recovery quasar-recovery reconfigure --yes QUASAR_HOME_ROOT=/mnt/homes
```

It takes the seed's variable names. On every machine, the release trust
(`QUASAR_UPDATER_ALLOWED_NAMESPACES`, `QUASAR_UPDATER_SIGNATURE_MODE`,
`QUASAR_UPDATER_TRUSTED_KEYS`, `QUASAR_UPDATER_MANIFEST_BASE_URL`,
`QUASAR_UPDATER_MANIFEST_TIMEOUT_S`, `QUASAR_PLATFORM_INSECURE_REGISTRIES`). On a machine with
a node agent (a GPU host or a combined host), the agent's inputs: `QUASAR_HOME_ROOT`,
`QUASAR_TEMPLATE_ROOT`, `QUASAR_APP_PUID`, `QUASAR_APP_PGID`, `QUASAR_CONTAINER_NETWORK`
and the agent variables ("Agent variables" above); a control-only machine runs no agent, so
it refuses them. On a combined or
control-only machine also the control plane's inputs: `QUASAR_PUBLIC_HOST`, `QUASAR_TLS_HOSTS`,
`QUASAR_TRUSTED_PROXIES`, `QUASAR_HSTS_MAX_AGE`, `QUASAR_PLAY_DOCUMENT`, `QUASAR_AGENT_REGISTER_TIMEOUT_S`, `QUASAR_HTTP_PORT`, `QUASAR_TLS_PORT`, `QUASAR_ENROLL_SEED_IMAGE`
and `QUASAR_ENROLL_AGENT_IMAGE`. An empty value unsets an optional one.

A change is checked as an install would check it, then applied as a replacement with the
same digests: each service whose container the change moves is replaced, verified, and
restored if it does not verify. The control plane goes first, then the node agent, because a
combined host's agent dials the control plane at the loopback of `QUASAR_HTTP_PORT`: a
combined host's home root or HTTP port moves both. A control plane is verified by its own
health check, and one that never becomes healthy (a port another process holds, say) is put
back with its old inputs, as a failed control-plane update is (#363). A change no container
renders (the signature mode, say) is only recorded. A reconfigure keeps every image, so it is
never a migration; it is refused while a restore holds the database, and when a service runs
another image than machine state records for it. Postgres and the recovery actor are never
replaced by a reconfigure.

The plan says what the change costs before anything moves, and a change that re-creates a
service needs `--yes`. Re-creating the node agent ends that host's sessions. Re-creating the
control plane restarts the console and every agent's connection; sessions keep streaming.
GPU hosts added with Add host dial the HTTPS port their enrollment string names, so after a
`QUASAR_TLS_PORT` change they stop connecting until they are added again. The control plane
keeps its certificate (agents pin it), so new `QUASAR_PUBLIC_HOST` and `QUASAR_TLS_HOSTS`
names reach the certificate only once it is re-issued ("Adding a name to the certificate"
below).

**Not reconfigurable: the database and the node name.** Changing the database mode (a
Quasar-owned Postgres or your own database) or the database itself moves data, and a
reconfigure never moves data: it refuses every `QUASAR_DATABASE_*` variable. To change it,
reinstall: back the database up, run `quasar-recovery uninstall`, install again with the seed
and the new database inputs, and load your data into the new database. The node name is the
machine's identity, which the control plane knows its host by; to change it, reinstall the
same way (a GPU host is then added again from Add host). The role is fixed the same way, and
images move by an update.

**How it settles.** `reconfigure.json` in machine state records the inputs before and after,
and, once settled, its `outcome` (`quasar-recovery reconfigure` prints it; `GET
/v1/reconfigure` on the operator socket serves it):

| The attempt | Machine state keeps | `outcome.settled` |
|---|---|---|
| succeeded | the new inputs | `applied` |
| failed, interrupted, or never journalled; nothing verified | the old inputs, put back | `put_back` |
| failed after the control plane verified (the agent did not) | the new inputs, which the control plane runs | `partial`, with `behind: ["node-agent"]` |

`outcome.behind` names every service not on the inputs machine state keeps (a `partial` always
has one, and a rerun that fails again keeps it). Running the same command again finishes it:
the values are already in force, and it re-creates only the services left behind. A kill of the recovery actor, or a
restart of the engine or the machine, at any phase settles on the actor's next start to one of
these, with one control plane running. A `reconfigure.json` that cannot be read is never
overwritten: reconfigure is refused, and the actor's next start sets it aside as
`reconfigure.json.unreadable` (`token="reconfigure-record-set-aside"`). Machine state then
keeps that reconfigure's **new** inputs, which its services run only if its replacement
succeeded, and the actor logs a service whose container differs from what it would render.
Compare the containers (`docker inspect quasar-node-agent quasar-control-plane`) with machine
state. A reconfigure changes only values that differ from machine state, so to keep the old
values reconfigure to them; to keep the new ones, reconfigure to the old values and then to
the new. Delete `reconfigure.json.unreadable` once you are done with it.

#### Adding a name to the certificate

On an owned install the control plane's self-signed pair lives in the `quasar-control-data`
volume, generated once (`QUASAR_TLS_DIR` above). After reconfiguring `QUASAR_PUBLIC_HOST` or
`QUASAR_TLS_HOSTS`, re-issue it to put the new names on it:

```sh
docker exec quasar-control-plane rm -f /var/lib/quasar-control/tls/cert.pem /var/lib/quasar-control/tls/key.pem
docker restart quasar-control-plane
```

The new certificate has a new fingerprint: every browser that trusted the old one asks again,
and every GPU host pinned to the old one stops connecting (`token="cp-tls-pin-mismatch"`)
until it is added again from Add host. A combined host's own agent dials the loopback and is
not affected.

---

### Release trust

What a machine's recovery actor admits a replacement under: the namespace allowlist and
ADR 0003 release signatures. The four `QUASAR_UPDATER_*` names are kept from the
retired Compose updater, whose rules the actor ported (`testdata/recovery/trust-vectors`); they
are seed inputs recorded in machine state at first install ("Recovery actor" table above) and
changed later with `reconfigure`.

| Variable | Default | Notes |
|---|---|---|
| `QUASAR_UPDATER_ALLOWED_NAMESPACES` | `ghcr.io/accreleus/quasar` | Comma-separated registry namespaces this machine will pull platform images from. Matched on `host/path/` segment boundaries, so `ghcr.io/accreleus/quasar` does not admit `ghcr.io/accreleus/quasar-evil/x`. Anything outside is refused `namespace_rejected` before a byte is pulled. **Unset or blank is the org default, never "allow nothing" and never "allow everything".** To lock a machine down, name a namespace nothing matches. |
| `QUASAR_UPDATER_SIGNATURE_MODE` | `verify` | `off` · `verify` · `require`. Unset or blank is `verify`. An unrecognised value refuses the install (`token="seed-inputs-invalid"`), never a silent fall back to `off`. Under `verify` a request that names a release version must find a good signature; a request that names none (a developer apply, an edge build, a revert to an unnamed build) has no published manifest to check and is applied with a WARN. Only `require` refuses that too. A machine that recorded a mode keeps it. |
| `QUASAR_UPDATER_TRUSTED_KEYS` | the org's release key | Comma-separated `key-id:base64`, each the raw 32 bytes of an ed25519 **public** key; a bare `base64` with no label is accepted. Unset or blank is the org's key, `quasar-release-2026:dvZHzSFv+4+++Ci+XrbakCozOv/13bsAGEo8nyemhZg=`, compiled into the actor; a value replaces it (a fork names its own key). Several at once is how a key rotation avoids a flag day. A malformed entry refuses the install. |
| `QUASAR_UPDATER_MANIFEST_BASE_URL` | `https://github.com/accreleus/quasar/releases/download/v{version}/` | Where the release manifest and its signature are fetched from. Must be **https** and must contain `{version}`; a trailing `/` is added if absent. A fork or an internal mirror points this at its own. |
| `QUASAR_UPDATER_MANIFEST_TIMEOUT_S` | `15` | Wall-clock bound on **both** asset fetches together, well under the agent's 30 s socket call. |

A platform release may publish a detached signature over its manifest
(`scripts/release/platform-release-signature.md`). When verification is on, the actor fetches
the manifest and the signature from `QUASAR_UPDATER_MANIFEST_BASE_URL` for the release's
version, checks the signature against `QUASAR_UPDATER_TRUSTED_KEYS`, and checks that the signed
manifest names the very images and digests the apply is asking for. It is a second gate beside
the namespace allowlist, and it refuses in the same way. **On by default** (`verify` against the
org's key). `off` fetches and checks nothing, which is ADR 0001 trust (the pinned digest plus the
namespace allowlist); a machine that cannot reach the release host directly over HTTPS runs it
(below). The release pipeline signs every release (`docs/upgrading.md` "Signing platform
releases").

Release detection on the control plane's machine asks the same actor (#824): under `verify` or
`require`, a new stable release whose `.sig` is missing or does not verify is not listed, and the
detection run counts it (`manifest_invalid`, `manifest_errors` in Fleet ▸ Jobs). Under `off`, or
with no recovery actor (a Compose or source stack), listing is unchanged.

| Mode | What the release publishes | Outcome |
|---|---|---|
| `off` | anything | Applied. Nothing is fetched. |
| `verify` | a good signature | Applied. |
| `verify` | no signature (the asset is a definitive 404), and the request names a version | Refused, `signature_missing`. Deleting the `.sig` does not downgrade a release to unverified. |
| `verify` | — the request names no version | Applied, with a WARN (`token="release-apply-unverified"`): nothing was published to check. |
| `verify` | a bad signature, an untrusted key, or a manifest that does not name this request's digests | Refused, `signature_invalid`. |
| `verify` | a signature that could **not be fetched** (network, proxy, 5xx) | Refused, `signature_invalid`. "Could not tell" is never read as "unsigned". |
| `require` | no signature | Refused, `signature_missing`. |
| `require` | otherwise | As `verify`. |
| `verify` or `require` | — with `QUASAR_UPDATER_TRUSTED_KEYS` unset or blank | Checked against the org's key compiled into the actor. A blank list is never "trust nothing" (#621); to trust only your own key, name it, since a list replaces the default. |

Under `require`, **a request with no release version is refused** too: a developer apply, an
edge-channel build, or a revert to a build the instance can no longer name by release carries no
version, so no published manifest signed it. Drop the machine to `verify` for those.

`verify` and `require` both need:

- **Outbound HTTPS from the actor** to the manifest base URL (not with `off`).
- **No proxy.** The fetch has no proxy client: a request that `HTTPS_PROXY` (honouring
  `NO_PROXY`) would route through a proxy is refused, so a machine that reaches the release host
  only through a proxy cannot run `verify` or `require`; it runs `off`. The console still offers
  releases there (the control plane's own egress uses the proxy), and every stable apply is
  refused `signature_invalid` until the machine runs
  `docker exec -it quasar-recovery quasar-recovery reconfigure --yes QUASAR_UPDATER_SIGNATURE_MODE=off`.
  An offline machine is the same.
- **Public trust roots only.** The fetch trusts the public web roots (Mozilla's set) and ignores
  `SSL_CERT_FILE` / `SSL_CERT_DIR`, so a mirror behind a private certificate authority is
  refused. Point `QUASAR_UPDATER_MANIFEST_BASE_URL` at a host with a publicly trusted
  certificate.

The fetch is unauthenticated, so on a **private** release repository every asset answers 404:
a named release is refused `signature_missing`. A fork publishing privately points
`QUASAR_UPDATER_MANIFEST_BASE_URL` at a mirror its machines can read, or runs `off`. What a machine records is
in machine state (`machine.json`, `inputs.trust`): key labels and public keys, never private key
material.

---

## Benchmark harness (`make bench-*`) — workstation environment only

Read by `scripts/dx/bench_*.{sh,py}` on the machine driving the benchmark. They
are **not** read by the control plane, the node agent, or any container, and they
belong in the operator's shell, never in `deploy/.env` and never in the repo.

| Variable | Default | Notes |
|---|---|---|
| `BENCH_URL` | unset; qbench's config (`~/.config/qbench/url`) is used | Your bench server (the quasar-bench results service; dashboard on the same URL). There is **no default address**: with neither set, every bench script stops and says to run `qbench doctor`. The server's `install.sh` writes the config file. Honours `XDG_CONFIG_HOME`. |
| `BENCH_KEY` | unset; qbench's config (`~/.config/qbench/key`, mode 600) is used — **required** from one or the other | An API key issued by the bench server's operator. A key file readable by group/other is refused. **Never commit it, echo it, or put it on a command line**; `make verify` fails if a literal key value appears under `scripts/dx/` or in the `Makefile`. `qbench doctor` checks the URL, the key and its permissions. |

`bench-run` and `bench-suite` additionally need `QSES_ADMIN_TOKEN` (and usually
`QSES_DEV_KEY`) exactly as `.claude/skills/quasar-session/SKILL.md` documents —
they launch real sessions and read/PATCH admin endpoints. See the benchmark table
in `AGENTS.md` for the verbs themselves.

---

## Reading a live session (`make session-*`) — workstation environment only

Read by `scripts/dx/session.sh` and `scripts/dx/admin_token.sh` on the machine
doing the diagnosing. Not read by the control plane, the node agent, or any
container; they belong in the operator's shell, never in `deploy/.env`.

```
make session-list     HOST=gpu-test                       # what is running
make session-verdict  SID=latest HOST=gpu-test            # the classifier's answer
make session-diagnose SID=latest HOST=gpu-test            # the full analysis
make session-metrics  SID=latest HOST=gpu-test SINCE=5m   # the sample table
make session-trace    SID=latest HOST=gpu-test            # window + events
make session-bundle   SID=latest HOST=gpu-test            # raw bundle JSON to a file
make session-logs     SID=<id>   HOST=gpu-test SINCE=10m  # the session's containers
```

`SID=latest` is the newest `state=running` session (resolved client-side —
`GET /v1/admin/sessions` has no state filter). `WINDOW=<from_ms>,<to_ms>` scopes
verdict/trace/bundle/diagnose; `JSON=1` makes any verb machine-readable;
`N=<rows>` and `SINCE=` bound `session-metrics`; `GREP=<pattern>` filters
`session-logs`; `OUT=<path>` places the bundle (default
`.diagnostics/bundle-<sid>-<ts>.json`, mode 0600).

### On-demand capture (`make session-capture`)

```
make session-capture SID=latest HOST=gpu-test KIND=pipeline_dot
make session-capture SID=latest HOST=gpu-test KIND=all OUT=.diagnostics/
```

A **capture** is a bounded, admin-triggered observation of a live session: arm it,
the agent observes within a byte *and* time budget, and reports once. It exists
so that three questions stop requiring an ssh hop or a rebuild — what the encode
graph is actually wired as right now, what the encoder's live properties are, and
what encode times look like at a finer grain than the heartbeat.

| KIND | what it captures | on disk |
|---|---|---|
| `pipeline_dot` | the encode pipeline's graph (`CAPS_DETAILS \| STATES`) | `.dot`, plus `.svg` when graphviz is installed |
| `encoder_props` | the live encoder snapshot: factory, codec, allow-listed properties, negotiated caps | `.json` |
| `burst_stats` | a short dense window series — encode/dwell percentiles, fps, bitrate, drops, setpoint | `.json` |
| `all` | the three above, **sequentially** (captures are single-flight per session, so a parallel fan-out would refuse two of its own three requests) | three files |

**What can and cannot be captured.** Never pixels, audio, or bitstream; never
input events or the microphone; never `node_secret`, a token, or the environment
wholesale; never a path outside the session's scratch directory. `encoder_props`
reads an *allow-list* of property names and elides long string values, and
`pipeline_dot` deliberately omits `NON_DEFAULT_PARAMS` because element parameters
can print paths. A capture is **not a probe** — nothing is inserted into the media
path.

**Bounds.** 256 KiB compressed and 10 s wall clock per capture; over the byte
budget the agent truncates at a line boundary and reports `truncated=true` with
`original_bytes`. `WINDOWS` (1–40) × `WINDOW_MS` (100–1000) plan `burst_stats`,
clamped by the control plane and again by the agent, and clamped once more so the
plan fits inside the time budget.

**Retention.** Captures are **exempt from the trace's one-hour rolling prune and
from the terminal prune** — they leave with the session row's `ON DELETE CASCADE`
and nothing else. "Why did that session behave that way" is asked in the past
tense, so a capture taken before a session was stopped must still be readable
after.

| Variable | Default | Notes |
|---|---|---|
| `KIND` | *(required)* | `pipeline_dot` \| `encoder_props` \| `burst_stats` \| `all`. |
| `OUT` | `.diagnostics/` | Directory (not a file — a capture may write several). Files are `capture-<sid>-<kind>-<ts>.{dot,json}`, mode 0600. |
| `WINDOWS` / `WINDOW_MS` | `20` / `250` | `burst_stats` only. |
| `CAPTURE_TIMEOUT_S` | `15` | How long to poll for the result: the agent's 10 s budget plus slack. A `404` while polling is the poll **signal**, not an error. |

Exit 2 always names the next command. The one to know: **`501` means this host's
node-agent predates captures** — it never acked, so retrying will never help;
`make rebuild HOST=<h>` will. A `409` means a capture is already in flight
(single-flight, never queued): wait. The captures also ride inside
`make session-bundle` as `captures[]`, so an archived bundle carries them.

### The admin-token ladder — one place, `scripts/dx/admin_token.sh`

`make admin-token HOST=<h>` prints a bearer on stdout (diagnostics go to stderr,
so `TOK="$(make -s admin-token HOST=gpu-test)"` is safe). Order:

| tier | source | notes |
|---|---|---|
| 1 | `$QUASAR_ADMIN_TOKEN` | always wins, **never cached** — it is often the identity that also owns the session, which owner-gated verbs need. `$QSES_ADMIN_TOKEN` feeds this tier for the older callers. |
| 2 | `${XDG_CACHE_HOME:-~/.cache}/quasar/<host>.token` | mode 0600, two lines: expiry epoch, then the token. Valid while more than 60 s remain. `--fresh` bypasses and overwrites it. |
| 3a | the host's per-boot dev key → `POST /v1/dev/agent-session` | one ssh hop; reads `/run/quasar/dev-agent-key` out of the `control-plane` container. Needs `QUASAR_DEV_AGENT_AUTH=1` on that stack and an `https://` `api` URL for it: the route is refused over plain HTTP. Survives a rotated bootstrap password. |
| 3b | `BOOTSTRAP_ADMIN_*` from that host's `<dir>/deploy/.env` → `POST /v1/auth/login` | last resort; 401s once the password is rotated. |

Tier 3 uses the host's **own** `api` URL from `.claude/skills/_shared/hosts.json`,
so no credential crosses the network. With `HOST=local` there is no ssh at all:
the key comes from this worktree's compose stack and the API is
`http://127.0.0.1:$DX_CP_PORT` (that stack sets `QUASAR_DEV_AGENT_INSECURE_HTTP=1`). An empty result is **exit 2** listing every tier
tried and naming the next command — never a bare `Authorization: Bearer `, which
comes back 401 and reads like a real rejection.

| Variable | Default | Notes |
|---|---|---|
| `QUASAR_ADMIN_TOKEN` | unset | Tier 1 of the ladder. Mint a long-TTL one with `make agent-creds ARGS='--role admin --ttl 2h'` when a verb must act as the session's owner. |
| `QSES_ADMIN_TOKEN` | unset | The historical name; still honoured by `qses`, `session_soak.sh`, `bench_run.sh`, `bench_suite.sh`, and fed into tier 1. |
| `XDG_CACHE_HOME` | `~/.cache` | Parent of the token cache (`quasar/<host>.token`). Delete the file, or pass `--fresh`, to force a re-mint. |
| `QUASAR_CURL_INSECURE` | `0` | `1` adds `curl -k`. The fleet certs are trusted on the workstation, so the default is a **verified** TLS connection. A host may instead carry `"tls_insecure": true` in `hosts.json`. |
| `QDIAG_CONFIG` | `.claude/skills/quasar-diagnose/config.json` | Analysis facts (classifier thresholds, experiment matrices, netem shapes) for `scripts/dx/session_diagnose/`. |

The workstation reaches a remote stack on its `api_external`; the host itself
uses `api`. Both live in `.claude/skills/_shared/hosts.json`, which is the only
host registry — no script keeps a second copy (the copy `quasar-diagnose`'s
`config.json` used to keep never learned about devbox).

### What `session-logs` reads

Container names are the agent's own (`node-agent/src/session/container.rs`,
`audio.rs`):

| container | what |
|---|---|
| `quasar-sess-<sid>-g<N>` | the app container for that session; `N` is the generation (a swap runs old and new side by side), so match by prefix |
| `quasar-pulse-<sid>` | its PulseAudio sidecar (absent when the session has no audio) |
| the `node-agent` container | resolved by `docker ps --filter name=node-agent`, filtered to the sid and stripped of EGL/GL/smithay renderer chatter |

**Where a host has a Dozzle MCP endpoint recorded in `.claude/skills/_shared/hosts.json`,
prefer it** — the same logs, already scoped, with no ssh round trip.

### The exit / RESULT contract

Every verb ends with exactly one line on stdout:

```
RESULT status=<ok|degraded|failed|error> target=session-<verb> sid=<sid> host=<host> [verdict=…] [reason=…]
```

With `JSON=1` the same fields also appear inside the JSON object.

| exit | meaning |
|---|---|
| 0 | ok — **including a classifier verdict the tooling does not recognise.** The control plane owns that vocabulary and grows it; an unknown string is printed verbatim with a note and `reason=unrecognised-verdict`. |
| 1 | degraded — a `likely_network_congestion` / `likely_encoder_saturation` / `likely_client_presentation_limit` verdict |
| 2 | tool error (auth, unreachable, 404). The message always names the next command: a 401 names `scripts/dx/admin_token.sh --host <h> --fresh`, a 404 names `make session-list HOST=<h>` (a stopped session keeps its row, so a 404 usually means the wrong stack). |
| 3 | usage |

Nothing prompts. `make session-verdict` is safe in a script or a cron line.

---

## Per-host runtime overrides (admin UI)

### Host drains after the RH05 admission migration

Migration 0088 conservatively records a `legacy_drain` restriction for every
host it finds draining. This includes a host already cordoned by a platform
apply: the previous single status column cannot reveal whether an operator
also requested a drain during that apply. A platform apply that delivers the
migration can therefore finish while one or more hosts remain draining. Check
each host's `admission_restrictions` in the Fleet console or Host read, confirm
that its remaining work may resume, then use **Release operator drain** on that
host. This releases the legacy/manual restriction only; a platform, recovery
or configuration operation retains its own restriction until it completes.

Most node-agent runtime knobs above are also settable **per host** from the admin
UI (`/admin/hosts` → **Settings**), so an operator can adjust them without editing
a host's `.env` and restarting the container by hand. The value is stored in the
control plane (`host_settings`, migration 0010) and pushed to the agent over the
agent WebSocket as a `config_update` message.

**Resolution precedence: `admin override → agent env (`QUASAR_*`) → catalog default`.**
The `config_update` carries only the host's **explicit admin overrides**; the agent
overlays them on its own env-derived baseline. So a knob you never override keeps the
**agent's env value** (e.g. a GPU host with `QUASAR_ENCODER=nvenc` and no override runs
NVENC — it is *not* forced to the `openh264` catalog default), and **clearing** an override
reverts the knob to the agent env, not the catalog default. A deployment that never touches
a knob behaves exactly as its `QUASAR_*` env dictates. (Before #194 the control plane pushed
the full resolved map, so the catalog default silently overrode the agent env — a GPU host
could do software encode with no visible error.) Note: the admin Settings page shows a
`resolved` value computed as `catalog-default ← overrides`; it does not see the agent's env,
so on a host whose env differs from the catalog default the displayed value can differ from
what the agent actually runs (effective-config surfacing is a follow-up).

Two classes:

| Class | Behaviour | Knobs (env var) |
|---|---|---|
| **Live** | Applies on the **next session**; no restart. | `QUASAR_ABR`, `QUASAR_ABR_FLOOR_KBPS`, `QUASAR_ABR_FLOOR_RATIO`, `QUASAR_ABR_EWMA_ALPHA`, `QUASAR_ABR_DEADBAND`, `QUASAR_ABR_MAX_UP_STEP`, `QUASAR_ABR_MIN_INTERVAL_MS`, `QUASAR_ABR_MAX_DOWN_STEP`, `QUASAR_ABR_DOWN_DWELL_MS`, `QUASAR_ABR_CLIFF_GUARD_FRAC`, `QUASAR_ABR_LADDER_MAX_BIAS`, `QUASAR_ABR_LADDER_ENGAGE_DWELL`, `QUASAR_ABR_LADDER_RECOVER_DWELL`, `QUASAR_ADAPT_ENCODE_BUDGET_FRAC`, `QUASAR_ADAPT_FPS_STEADY_FRAC`, `QUASAR_ADAPT_GCC_BELOW_FRAC`, `QUASAR_ADAPT_SEND_AT_CAP_FRAC`, `QUASAR_GOP`, `QUASAR_SLICES`, `QUASAR_TARGET_USAGE`, `QUASAR_QUEUE_BUFFERS`, `QUASAR_ZEROCOPY`, `QUASAR_LATENCY_PROBE`, `QUASAR_IDLE_TIMEOUT_SECS`, `QUASAR_APP_BOOT_TIMEOUT_SECS`, `QUASAR_INPUT_BATCH_MS`, `QUASAR_INPUT_CHANNEL_MODE`, `QUASAR_INPUT_TRACE`, `QUASAR_INPUT_CONTROLLER_NUDGE`, `QUASAR_AUDIO_DISABLED`, `QUASAR_AUDIO_NO_CLOCK`, `QUASAR_AUDIO_REQUIRED`, `QUASAR_MIC_DISABLED`, `QUASAR_HOME_ROOT` (storage-config: the per-host `home_root` knob — the effective managed-home root the control plane uses to synthesize `local` mounts; empty or absolute) |
| **Restart** | Read at first session build (`gst::init` is a process-wide `Once`), so a change triggers a **guarded agent restart** — confirmed when the host has live sessions, dropping them. | `QUASAR_ENCODER`, `QUASAR_RENDER_NODE`, `QUASAR_CUDA_DEVICE` |

The authoritative knob catalog (keys, types, defaults, classes) lives in
`control-plane/internal/hostcfg/catalog.go`. Endpoints: `GET /v1/admin/config/catalog`,
`GET`/`PATCH /v1/admin/hosts/{id}/settings` (`protocol/control-api.md`). Wire messages:
`config_update` / `restart` (`protocol/agent-api.md`).

### Console auto-start (`default_app` / `default_user`) — needs an entitlement

Per-host console-mode settings live in `console_config` (`GET`/`PATCH
/v1/admin/hosts/{id}/console-config`, admin UI → host → Console). Since protocol
amendment 19 (#455) there are six: `enabled`, `output_id` (the output pick; `null`
is automatic), `input_devices` (`"auto"` or the list of devices passed into the
console container), `auto_start_on_display`, `default_app` and `default_user`.
`connector`, `mode`, `compositor`, `audio_output`, `stream`, `stream_audio`, `grab`,
`auto_connect_controller` and `fullscreen` are retired: a PATCH naming one is
refused, migration 0099 removed them from stored rows, and a stored key the control
plane does not know is ignored on read. When `auto_start_on_display` is on and both
`default_app` and `default_user` are set, a display connecting to that host
auto-launches that app as that user.

**The default app must be able to run direct.** Its `runtime_spec` (a derived
tile's parent's) must declare `"direct_display": true`; a catalog image declares it
in its manifest `runtime` block. The console page offers only such apps. A default
app without the key fails the `console_default_app` readiness check on the console
page and is not launched.

An app that runs a catalog image through that image's own preset takes the key from
the manifest. An app made before the manifest declared it gains the key when the
control plane is upgraded (migration 0103) if its installed image is already the
declaring version, and otherwise when the image is installed or updated to it. An
install, an update or that migration never changes a `direct_display` the app
already has, `false` included. Saving an app you made on a catalog preset rewrites
the key to the manifest's value when the save changes its runtime settings or preset
and the manifest states the key; a save never touches a library provider's app,
Steam's for one.

**The console auto-start goes through the same entitlement gate as any other
launch** (steam-library-discovery Phase 2, migration 0043): the launch runs
`ScheduleAndCreate`, which refuses an app the launching user holds no
entitlement for. So if `default_user` is not entitled to `default_app` — because
an admin revoked it, or because the app was created with `entitle: "none"`, or
because the app was seeded by a raw SQL script that wrote no entitlement row —
auto-start fails with `not entitled to this app` and, after
`consoleBackoffMaxRetries` fast failures, stops retrying until the next capacity
report. This is correct behaviour (the console is a real session for a real
user), but it is not self-evident from the console settings page: grant the
entitlement via `POST /v1/admin/apps/{id}/entitlements`, or leave the app's
default `all` grant in place.

---

<a name="note-launch-resolution"></a>
## Note: launch resolution & tiers

For a control-plane-assigned session the **launch resolution/fps/bitrate** come
from the app's catalog defaults run through the AS-01 tier ladder and the client
connection probe. The current capping behaviour (a weak probe can
down-tier the launch resolution below the app's configured value) and the proposed
"app config authoritative + admin max-res/fps ceiling + per-app override" model are
tracked in issue #181. Until that lands, setting an app to e.g. 1440p does not
guarantee a 1440p launch.

---

## Session display: internal (render) resolution, external (stream) resolution, interface size

Not env vars: live, per-session, user-changeable knobs, distinct from the
launch resolution above. Two sizes matter here and they are independent axes
(amended 2026-08-16 — see below):

- **Internal resolution** ("render resolution" in the UI) is what the app
  inside the container actually renders/outputs: the app-facing `wl_output`
  logical mode.
- **External resolution** ("stream resolution") is what is encoded and
  streamed to the browser. Until this feature it was pinned for the whole
  session at the launch size. It is now **live-changeable, downward from the
  launch size, on a rung ladder**, independently of internal resolution.

> **Amendment 2026-08-16 (Michael): independent axes, not a clamp.** Internal
> (render) and external (stream) resolution are **independent**: each is
> bounded only by the session's pinned LAUNCH size (16 ≤ dim ≤ launch, even;
> external additionally must be a rung), never by the other. External may sit
> BELOW the current internal size — the encode-side scaler downsamples the
> compositor framebuffer — which is the intended use case: on a degraded
> connection, external steps down (e.g. to 1080p) while the app keeps
> rendering at its internal size (e.g. 4K) and never sees a mode change;
> stepping external back up is a passthrough. This replaces the earlier
> "internal ≤ external" clamp rule (stepping external down no longer clamps
> internal down with it).

**Interface size** is a `wp_fractional_scale_v1` preferred_scale hint sent to
toplevels, unrelated to either resolution. Live QA showed nested KWin (the KDE
image) keeps its own desktop scale pinned at 1 regardless of the parent's
`wp_fractional_scale_v1` / `wl_output` scale hint, so the KDE image does
**not** visibly follow `ui_scale` today; scale-aware native Wayland clients do.

### External (stream) resolution: rung ladder

The external size steps through a **rung ladder**, keyed by the launch
profile's aspect family, filtered to values ≤ the launch (launch = the
session's stream size at connect time, unchanged):

- `16:9`: 3840x2160, 2560x1440, 1920x1080, 1600x900, 1280x720, 960x540, 640x360
- `16:10`, `21:9`, `4:3`: equivalent per-family rungs (same construction,
  scaled to each family's aspect), unchanged by the 16:9 rungs under 720p

A session's available rungs are the family's list filtered `≤` the launch
WxH. Custom rungs and a client-aspect-driven family pick are architected for
later (the ladder is code-owned data today, `control-plane/internal/profile/rungs.go`,
migrating to a table is additive).

**Mechanism.** External resize is an **encode-side** change: a mutable scale
stage sits in the ENCODE pipeline, between `interpipesrc` and the encoder.
The compositor, interpipe boundary, and swap machinery are completely
untouched: they keep emitting session-size frames exactly as before. Only
the scale stage's output capsfilter moves (`set_property("caps", WxH)`); the
encoder re-configures on the new input caps via its live
`GstVideoEncoder::set_format` path. An IDR is forced on every step, and
`h264parse config-interval=-1` guarantees SPS/PPS land on that IDR. This
happens with **no WebRTC renegotiation** (no second offer, no ICE restart);
libwebrtc receivers handle a mid-stream coded-size change on an already
negotiated m-line without it.

**Per-encoder support.** External resize needs a live scale stage per
encoder path: VA (`vapostproc`), NVENC (`cudaconvertscale`/`cudascale`), and
openh264 (`videoscale`) all support it. Vulkan (#501): supported for **h264,
h265 and av1** when the image's `gst-wayland-display` fork carries `vulkanscale`
(a `GstBaseTransform` that scales `memory:VulkanImage` NV12/P010 frames,
passthrough at the launch size); the scale stage becomes `vulkanscale !
capsfilter`, the same shape as every other hardware arm, keyed on the
effective encoder (an AV1 session that fell back to the vendor HW path — because
`QUASAR_VULKAN_AV1=0` or the image has no `vulkanav1enc` — keeps that vendor's
arm, not this one).
**h265 was gated off for the first half of 2026-08-22 and is now open.** Live
validation that morning found a mid-stream size grow on
`vulkanh264enc`/`vulkanh265enc` is a GPU-level fault (Xid 31) without a
second vendored patch; with that patch h264 and av1 were proven live, while
`vulkanh265enc` appeared unable to start at all on the devbox (driver
610.57.04, `Video profile format not supported (-1000023003)`). That last
part was a **probe artifact, not a driver or encoder limit**: the element's
src pad template advertises a `main-444` profile its own `H265ProfileMap[]`
cannot map, so a pipeline that leaves `profile` unconstrained can negotiate
an invalid profile IDC. The production encode path always pinned
`video/x-h265,profile=main`, so it was never exposed. With the profile
pinned, the h265 grow/shrink is proven live at full rate, and
`scale_stage::vulkan_resize_validated_for_codec` now passes every codec (the validation
write-up, `docs/reports/2026-08-22-vulkanscale-validation/H265-PROFILE-CAPS.md`, was deliberately not carried over to the public repository). On an
image whose fork pin predates `vulkanscale`, the lever is still refused with
409 `external_resize_unsupported` and metrics report
`external_resize_supported=false`, exactly as before:
`vulkanscale`'s presence is probed at build time (mirroring the `videorate`
presence check for the fps rung), so an older image behaves identically to
today, not a broken new one. **The Vulkan lever must only be enabled on an
image that carries both the fork pin adding `vulkanscale` and the vendored
`vulkan-enc-output-state-on-resize.patch`**: the two land together in the
same image build, because `vulkanscale` present with the patch missing is
exactly the GPU-fault configuration the live validation found. `session_metrics`
always reports the computed `external_resize_supported: bool` for the
session's actual encoder/host, so a client never has to guess from the
encoder name alone.

**Driven by ABR, not only by the API.** This lever is also what the resolution rung
of the ABR ladder actuates: `abr_ladder_resolution` steps the same `EncodeResolutionLever`
(`node-agent/src/session/pipeline/abr_glue.rs`, `observe_resolution_rung`) from the
`LadderPlanner`'s decision (`node-agent/src/session/ladder.rs`). The two callers share
that actuator and nothing else. A manual `PATCH` of the stream size goes straight to the
lever (`apply_stream_update` in `node-agent/src/session/runner.rs`) — no window, no
dwell, no rung ordering — so it may move several rungs at once, and a non-launch size
**pins** the session where the operator put it: the ladder keeps observing but stops
moving the size until a `PATCH` back to the launch size releases it to `auto`. While
pinned, the resolution and frame-rate rungs take no step (their `observe` in
`node-agent/src/session/ladder.rs` returns before one can be emitted). The floor still
moves. Every window
re-derives it from the size the session is actually sending — after the resync, the
pinned one — and calls `set_floor` unconditionally, even in a window where the rung
decides nothing (`observe_resolution_rung`'s caller in `abr_glue.rs`), so the floor
still follows the pinned size. See "The ladder on each transport" below for what a
step does on the wire.

### The ladder on each transport (#1320)

The rungs are shared, not duplicated: `AbrLoop` and `LadderPlanner` are one
implementation and each transport only supplies the rate estimate and the
renegotiation. On **WebRTC** the estimate is `rtpgccbwe`'s `estimated-bitrate`
notification, armed on `webrtcbin`'s send path. On **WebTransport** it is the
client's own receiver `feedback` (`protocol/transport-webtransport.md` §Feedback),
which `feedback_abr` turns into the same governor input — there is no second
bitrate controller, and the ladder's "the governor is pinned at its floor" test
reads the one live floor either way. Only the transport that started last writes
the encoder, and a client's first estimate takes it over from a WebRTC peer's loop.

Everything below is about the **standard codecs** (h264, h265, av1). A **PyroWave**
session is outside it: while PyroWave is active the WebTransport loop drops the
client's receiver `feedback` before it reaches the ABR (`node-agent/src/webtransport/mod.rs`),
and a PyroWave client is not sent the standard-codec configuration when it changes
(`webtransport/media.rs`), so the governor never sees an estimate and the rung has
nothing to act on. PyroWave runs its own rate controller instead; the ladder does not
drive it.

A step changes the `convert/scale → encoder` link only. That means:

- **WebRTC:** nothing visible on the signalling side. `webrtcbin` is never
  renegotiated (the one-offer invariant), so the browser follows the new size from
  the in-band parameter sets the forced IDR carries.
- **WebTransport:** the agent sends `hello_ack` again with a new `config_id` and the
  new `video` (`width`, `height`, `fps` and the new description) on the control
  stream before the first frame encoded under it, which is a keyframe
  (`transport-webtransport.md` §Hello ack). The browser holds frames whose
  `config_id` it has no `hello_ack` for — at most 1 s — reconfigures the decoder
  under the new one (`web/src/webtransport/decodeStage.ts`), and the presenter
  rebuilds its texture at the new size (`web/src/webtransport/presenter.ts`).

  What that costs in media is only partly known. On the Vulkan encoder path a rung
  step restarts the encoder session, as any size change there does; on every path the
  step is an IDR plus a decoder reconfigure. The browser ends a WebTransport stream
  that has delivered no video for five seconds (`MEDIA_SILENCE_MS` in
  `web/src/pages/app/webTransportRuntime.ts`), and that end is not a no-op: the first
  end mints a fresh transport token and opens one new WebTransport connection, which
  is given the whole five seconds again to deliver a frame. The page reports
  `transport.fallback` with reason `stream_lost` only if that attempt fails, or a
  later end finds the one reconnect already used; until then it stays on WebTransport.
  A step is *expected*
  to sit well inside that five seconds, but **no bound on the restart's duration has
  been measured**: nobody has timed a step's silence on a real session, and a restart
  that overran it would cost a reconnect and a fallback rather than nothing.

**When it steps on WebRTC.** The rung is observed once per ~5 s metrics window, off the
governor's setpoint. A normal down-step needs `abr_ladder_res_engage_dwell` (two)
*qualifying* windows on top of the governor having already descended below
`abr_ladder_res_engage_frac × B(r)` — it is not a fixed delay from the collapse, and a
governor still above that band delays it further. The emergency path (congested **and**
the setpoint at the floor) skips the dwell, but not the settle window that swallows the
first window after a step, and not `abr_ladder_res_min_step_s` (10 s) since the last
step. In the common shape the first step lands about 5 to 10 s after the collapse
begins (a window is ~5 s, and the collapse can begin anywhere inside one), and it
takes two windows rather than one: the first is the governor's capped down-step, and
the window that closes it is the one that writes the congested hint, so no rung moves
yet; the next window's feedback `observe` reads that hint and drops the setpoint to the
floor in one protective step, and the rung observation that runs after it in the same
window takes the step. It takes longer if the classifier does not name the congestion
on that first window.

**When it steps on WebTransport (#1376).** In `smooth` the resolution rung follows the
governor's rate on each receiver report instead (the per-report loop, under "Node agent —
adaptive bitrate"), and the windows move only the frame-rate rung. The rate is not clamped
to the floor, so the rung sees how far under it the link is. Under
`abr_ladder_res_engage_frac × B(r)` for 1 s, the rung steps straight down to the least-deep
rung the rate fits (`engage_frac × B` at or under it; the floor rung when none does): one
step and one encoder restart, several rungs at once if need be. At or over
`abr_ladder_res_recover_frac × B(r−1)` for 1 s, it steps up to the least-deep rung the lowest
rate of that second reaches by `recover_frac × B`, again in one step. Between the two lines
it holds, so a rate noisy at a line never steps. The first step up after a step down also
waits until that step down is `abr_ladder_res_min_step_s` (10 s) old; a dip under the line
inside those 10 s only restarts the 1 s, not the 10 s. A link swinging across the whole band
therefore completes at most one down-and-up cycle per 14 s at the defaults (10 s, 3 s settle,
1 s; about 8.6 restarts a minute at worst). A step down never waits longer than the
1 s: a queue costs more than a size. `abr_ladder_res_engage_dwell` and
`abr_ladder_res_recover_dwell` are not used. The floor follows the new size, and the setpoint
and the encoder's bitrate move with it in the same action. On a 1440p120 session at 10 Mbit/s a cut to 6 Mbit/s lands on
1080p, a cut to 1.5 Mbit/s on 540p and a cut to 1.0 Mbit/s on 360p, each about 1.1 s after the first report that shows the
link short. Nothing counts while a step has not finished negotiating (a step that never
negotiates is given up at the next agent heartbeat window, so up to 5 s, then the 3 s settle:
the rate path is deaf for up to about 8 s), or for 3 s after any step of either lever or a
manual resize: the encoder restart pauses the stream and then sends
a keyframe burst, so what the receiver measures then is the restart, not the link (a chosen
bound, not a measured one). The step is traced as `abr.ladder.step` with reason `rate`. It
never moves the frame rate, and it follows the order: under `fps_first` the frame rate goes
first, under `hybrid` it stops at 1080p while 120 → 60 is still to come, and on the way up
the frame rate comes back first where the order says so. A human pin holds it. An outage
(no feedback at all) never steps it: the silence decay does not move the rate. How the
WebTransport estimate behaves under a deep cut on a real link, and how long a step's silence
lasts, are not measured yet. `rtpgccbwe` never reports under its `min-bitrate`, which is held
at the floor, so a WebRTC session keeps the window path alone.

What the rung will NOT do: at `abr_ladder_res_min_height` (360, the 16:9 family's deepest
rung, by default) it stops. An estimate under that rung's floor has no further remedy: 360p
keeps one sixteenth of a 1440p picture's pixels, and the ladder cannot give up more without
a rung below it. An operator who wants the old 720p floor sets the knob to 720.
`abr_ladder_floor_follows_rung` is what lets the encoder
actually go there; without it a step changes bits per pixel and not the bitrate the link
is judged to carry. With it on, the floor scales by the same power law as the comfort
bitrate, `launch_floor × (px_rung / px_launch)^k` with `k = abr_ladder_res_exponent`
(0.75): the height ratio squared is the pixel ratio, so `2 × 0.75 = 1.5` on the height
ratio is the same exponent, and a 1440p session launched with a 2600 kbit/s floor lands
on 2600 × (720/1440)^1.5 ≈ 919 kbit/s at 720p. With the frame-rate rung enabled and
down, the same scale is multiplied by 0.6 once more — ≈ 552 kbit/s here. Two floors
still bound it: the 300 kbit/s hard minimum, and an operator floor
(`QUASAR_ABR_FLOOR_KBPS` or a host `abr_floor_kbps`), which raises the result up to the
launch floor and no further — `floor_for` takes `min(launch_floor)` last, so an operator
floor above the launch floor does not win. At 360p the same 2600 kbit/s floor scales to ≈ 325 kbit/s, so with the frame-rate rung
down the 300 kbit/s minimum is what holds it.

### Flow (both internal and external)

Web session drawer issues `PATCH /v1/sessions/{id}/display` (owner or admin;
body `render_width`/`render_height` both-or-neither for internal, plus
`stream_width`/`stream_height` both-or-neither for external, plus `ui_scale`;
202 on accept). The control plane relays a `session_display_update` message
to the host agent, best-effort (a relay failure never fails the session),
and returns 409 `display_update_rejected` if the agent nacks or does not
ack (or 409 `external_resize_unsupported` for a stream-size change the
encoder can't perform live). The agent sets the `waylanddisplaysrc` element's
`render-size` (`"WxH"`, `"0x0"` = follow the encode size) and `ui-scale`
properties live for internal resolution, and the encode-pipeline scale
stage's capsfilter live for external resolution (forcing an IDR).
Constraints: `16 ≤ dim ≤ stream dim`, even; `1.0 ≤ ui_scale ≤ 3.0`; a
`stream_width`/`stream_height` pair must be a rung of the session's aspect
family, ≤ launch size.

**Ephemeral, not persisted.** Readback is `session_metrics`
(`render_width`/`render_height`/`ui_scale`/`stream_width`/`stream_height`,
present only when non-default) and, on the control-plane side, an
in-memory cache of the last-acked external size surfaced as
`stream.external_width`/`stream.external_height` on `GET
/v1/sessions/{id}` (`stream.width`/`stream.height` there stays the launch
size, unchanged) plus `stream.rungs` (the session's available external
rungs). The control-plane cache is **not** persisted to Postgres, so a
control-plane restart shows the launch size again until the next metrics
sample arrives. A swap re-applies the last-requested internal size to the
new generation before it starts; the external size needs no re-apply
because the encode pipeline itself survives a swap unchanged.

**Older compositor images** (a `gst-wayland-display` build predating the pin
bump that added these properties) leave the agent detecting the missing
properties and the session unchanged, so `session_metrics` never echoes a
size that isn't actually on screen.

**Interface size row is hidden by default in the web UI.** The API, agent, and
compositor plumbing for `ui_scale` is fully live, but the drawer's "Interface
size" row is gated behind `SHOW_INTERFACE_SIZE_CONTROL` in
`web/src/pages/app/hud/panes/DisplayPane.tsx`, default off, because of the KDE/KWin gap
above. Re-enabling it waits on a KWin-side fix in the KDE image, tracked as a
follow-up in the `quasar-images` repo.

**HUD badge.** The stream view shows the current external size and animates
on change (e.g. "Stream 1280x720"), with an "Adapting…" state while a
resize request is in flight. It shares the drawer's single-in-flight display
PATCH machinery with the internal-resolution and interface-size controls.

### Internal (render) resolution: fullscreen fit + mode ladder

The compositor now scales a fullscreen buffer smaller than its configured
logical size to **fit** the output (aspect-preserved, centred/letterboxed)
instead of drawing it 1:1 top-left. That means a native Wayland game's own
in-game resolution setting works: pick a smaller mode in the game, the
compositor fills the rest of the frame instead of leaving black borders and
an undersized image.

The compositor also advertises a **mode ladder** on the `wl_output` (one
mode per rung ≤ the session's current external size, in the profile's
aspect family), so in-app resolution menus and desktop display settings can
list real choices instead of one fixed mode. The 960x540 and 640x360 rungs
exist so a starved link can step the stream down; they are deliberately
**not** in that list, because a game that opens at the smallest mode it is
offered would open at 360p. The smallest mode a 16:9 game is offered is
therefore 1280x720 (or the size the session launched at, if it is smaller).

**KDE Display Settings** lists the ladder and applies a chosen mode only
with the **patched KWin shipped in the KDE image** (`quasar-images`); a
stock KWin nested backend does not read the parent's mode ladder. Desktops
built on other images fall back to setting internal resolution from the
drawer control only.

**Steam / gamescope is out of scope.** Gamescope sizes its nested output
from `-W/-H` at launch and cannot resize without a relaunch; games *inside*
gamescope keep their own in-game resolution setting (gamescope scales
them), which already works today. A launch profile pinned through nested
gamescope keeps its launch resolution regardless of the internal-resolution
control; changing it for a Steam session means relaunching.

### Harness

`qses display` / `qses matrix` (or `make session-display`) step a live
session through the external rung ladder and assert the one-offer
invariant, browser `videoWidth` following the step, and the encoder's
`encode_ms` improving at a lower rung; the validation matrix that documented this,
`docs/superpowers/specs/2026-08-16-adaptive-external-resolution-design.md`, was deliberately not carried over to the public repository.

`qses soak` (or `make session-soak SID=latest ARGS='--duration 180'`) is
the longer-form sibling: an on-demand **bad-connection simulation** against
a session someone is already playing. It walks the external size down the
ladder and back up over a fixed duration, samples agent and browser
telemetry throughout, and writes a report (step table, per-transition
boundary analysis, ASCII timeline, optimisation candidates) under
`.diagnostics/soak/`. It never sends `render_*`, restores the launch size
on exit including Ctrl-C, and is **not** wired into ABR — it is a manual
degradation driver for post-hoc optimisation review. A host whose encoder
cannot live-resize (`stream.external_resize_supported=false`, a Vulkan host
without `vulkanscale` in its image, #501) is refused with exit 3 and the
`QUASAR_ENCODER=nvenc`/`va` remedy.

See `protocol/agent-api.md` §session_display_update and
`protocol/control-api.md` §PATCH /v1/sessions/{id}/display.

### First-install generated configuration

The site's quick start (`site/src/data/stack-template.js`, tested by its
`stack-template.test.js`) writes the seed for one machine, combined, control-only
or GPU host, as a host script and as the same seed in a one-service stack for Dockge or
Arcane. It writes no Compose stack of Quasar services, no `.env` of secrets and no
`openssl rand`: the recovery actor generates every secret on the machine ("Seed"
above). The only `.env` it writes is the operator's own database password, interpolated
into the stack as `${QUASAR_DATABASE_PASSWORD}`; the script takes that from its own
environment and passes `-e QUASAR_DATABASE_PASSWORD` without a value.

Images: the script resolves the stable channel's `latest` tags of `quasar-recovery`,
`quasar-control-plane` and `quasar-node-agent` to their registry digests on the host
and starts the seed with those; the stack carries `@sha256:<digest>` placeholders and a
one-line command that prints the three pins. Since 0.4.0 (#409) new owned installs
follow the stable release channel; the edge channel is a later choice in Fleet ▸
Releases, not an install input. The script checks for Docker, curl and, on a machine with an
agent, `/dev/dri`, refuses a host that still runs Compose-labelled Quasar services
or an existing seed or recovery actor, and touches no kernel setting (it sets no
sysctl and loads no module). It does not restart Docker or reconfigure the host's
NVIDIA runtime.
A GPU host gets no script: Admin → Fleet → Add host's one-line command prepares and
installs it.

Owned app containers keep 1 GiB of shared memory (`QUASAR_APP_SHM_SIZE`, a Docker launch
setting; not an input of an owned install). Shared memory is a per-container tmpfs used
by Chromium/Steam; it is not a general filesystem cache. The agent entrypoint
establishes NVIDIA loader paths before exec; these cannot be set effectively after the
dynamic loader has initialized.

The control plane also accepts separate database fields when `DATABASE_URL` is
unset: `QUASAR_DATABASE_HOST` and `QUASAR_DATABASE_PASSWORD` are required;
`QUASAR_DATABASE_USER` and `QUASAR_DATABASE_NAME` default to `quasar`,
`QUASAR_DATABASE_PORT` to `5432`, and `QUASAR_DATABASE_SSLMODE` to `disable`.
It constructs the connection URL with proper credential escaping. An explicit
`DATABASE_URL` remains authoritative. Password-bearing parser errors are withheld
from startup error strings. An owned control plane is always given these fields, the
password as `QUASAR_DATABASE_PASSWORD_FILE`.

Control-plane state defaults to a Docker-managed volume. For an operator-supplied
bind mount on a source or Compose stack, the control entrypoint can prepare ownership
when the service starts with `user: "0:0"`; it then drops privileges and execs Go as
PID 1. It adopts the state directory's non-root owner, or uses 1000:1000 for a new
root-owned directory. `QUASAR_CONTROL_UID` and `QUASAR_CONTROL_GID` override that
choice. Only the state and private runtime directories are prepared; symlink roots are
refused and ownership traversal does not cross filesystem boundaries. The image itself
still defaults to its non-root user. A non-root start with inaccessible storage fails
immediately with an ownership error.

Kernel-log access is optional and outside an owned install: on a source or Compose
stack, add `/dev/kmsg:/dev/kmsg:r` to the agent's `devices` and `SYSLOG` to `cap_add`
for NVIDIA Xid diagnostics. Missing kernel-log visibility is reported by the existing
readiness check; it is not a prerequisite for streaming.

Connected agents refresh readiness every 15 seconds with one background probe
at a time; the setup page polls every five seconds. The container engine is
inspected first in each refresh, under a five-second budget, so an engine that
has hung — its socket accepts the connection and never answers — fails
`runtime_endpoint` on the next report rather than after the refresh has waited
on it. When that inspection says the engine is unusable, the refresh skips the
rest of its engine calls (the agent's own mount inspection, the sibling EGL
test, the image-storage lookup, the firewall's network-mode read): each would
spend its own deadline reaching the same answer it already reports when the
engine is unreachable. Every one of those calls also carries the same
five-second budget in its own right, which is what bounds a refresh that was
already running when the engine hung — that one saw a healthy engine, so it
does not skip anything. Expect a failing `runtime_endpoint` within about 20
seconds of a hang, and within about 45 in the straddling case; both are inside
the default `QUASAR_READINESS_STALE_SECS`.

Failed NVIDIA provisioning is reconsidered every minute, subject to the
artifact downloader's persisted backoff and integrity rules. New provisioning locks use kernel-held locks, so a
killed writer releases ownership immediately. Legacy lock markers retain their
conservative heartbeat/age timeout during upgrades.

A provisioned NVIDIA driver is also tested in a temporary sibling container using
the running agent's local image and the app's driver-mount arguments. Results are
cached for 60 seconds per image/driver/mount combination, with a 20-second
in-container timeout. When the cache misses, the whole container lifecycle —
create, start, wait, stop, remove — runs under one 30-second budget rather than a
separate engine deadline per step, so an engine that hangs during the probe
reports an inconclusive result instead of holding the launch. An outcome that
only says the probe could not run is not cached: the next caller retries rather
than reading a non-answer as a finished probe. A confirmed EGL failure blocks
launch; an inconclusive probe appears as a warning. This checks driver loading,
not a custom app's full renderer or the browser's video, audio and input path.
The final setup step offers
a manual streaming checklist; those confirmations are not a stored certification.
