# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and the version numbers are [semantic](https://semver.org/). `Unreleased` tracks
`develop`; each released version gets a dated section below it.

**Each released version needs a `## X.Y.Z — YYYY-MM-DD` section with a non-empty
body, and it must exist on `main` before the tag is pushed.** The Images workflow
publishes that section verbatim as the GitHub Release notes and **refuses a tag
whose section is missing or empty** — before any image is built, so the fix is to
add the section and re-tag, not to wait out an 85-minute build. A prerelease tag
needs its own section under its full version (`## 0.2.0-rc.1 — 2026-09-04`): a
`## 0.2.0` heading does not satisfy `v0.2.0-rc.1`. `scripts/release/changelog-section.sh <version>`
prints exactly what the release will carry.

The published runtime images (`quasar-control-plane` and `quasar-node-agent` —
named `quasar-control` and `quasar-vulkan` through 0.1.0, alongside a third,
`quasar-nv`, retired after it) carry the release version as an immutable
`:X.Y.Z` tag. The shared
`quasar-images` base family is versioned separately, on a CalVer cadence of its
own; the two do not move together, and that is deliberate.

## Unreleased

### Upgrading
- If you set `QUASAR_WEBRTC_PACER` (new in 0.6.8), unset it before reverting that host to 0.6.4 or older; recovery actors from 0.6.5 on skip settings they don't know (`docs/upgrading.md`). `QUASAR_WEBRTC_PACER=max-queue-ms=30` restores the 0.6.7 pacer; `upstream` restores the 0.6.6 one.
- **This release changes the database (migrations 0122, 0123, 0124, 0125 and 0126), so there is no going back below it.** Once applied, an older control plane will not start against that database; rolling the control plane back below 0126 is not supported, so restore the pre-upgrade dump instead (take a backup first if you use your own database and may need to return to 0.6.7). **Migration 0125 (`0125_drop_presentation_fails`, #1828) deletes data:** it removes every `user_device_profile_history` row with `outcome='fail'`, `codec=''` and `failure_reason='presentation_degrading'` (the "too slow" marks that stepped a device's quality down for 14 days; some were put there by a slow host, not a slow device, and cannot be told apart afterwards, so all are cleared on upgrade; a device that really is too slow earns its mark again on its next session). The down migration does nothing; the rows are not restored.
- **Rollback warning.** If the agent crashed while a Steam library scan was running and you then roll back to an older agent, that agent reports GPU, app and audio probes as busy. Before rolling back, start the newer agent once so it can finish the leftover scan, or remove the `library-scan-*` helper container and its journal.
- **This release changes the database (migrations 0122, 0123, 0124 and 0125), so there is no going back below it.** Once applied, an older control plane will not start against that database; rolling the control plane back below 0125 is not supported, so restore the pre-upgrade dump instead (take a backup first if you use your own database and may need to return to 0.6.7). **Migration 0125 (`0125_drop_presentation_fails`, #1828) deletes data:** it removes every `user_device_profile_history` row with `outcome='fail'`, `codec=''` and `failure_reason='presentation_degrading'` (the "too slow" marks that stepped a device's quality down for 14 days; some were put there by a slow host, not a slow device, and cannot be told apart afterwards, so all are cleared on upgrade; a device that really is too slow earns its mark again on its next session). The down migration does nothing; the rows are not restored.
- **Rollback warning.** If the agent was killed during a Steam library scan, the scan's journal file stays. An agent from 0.6.7 or older cannot read it and refuses every GPU, app and audio probe as busy until the file is gone. Before rolling a host back below 0.6.8, start the newer agent once so it finishes the leftover scan. Or, with the agent stopped, remove the `library-scan-*` helper container and delete the scan's journal: in `node-secret.runtime-images/helpers/`, next to the agent's node secret (`NODE_SECRET_PATH`), it is the file whose text contains `LibraryScan`. 0.6.8 reads it, and leftover `.lock` files there are harmless (#1832).
- A control plane now holds a database-wide advisory lock for its whole life and waits up to 2 minutes for it at start, so two control planes can no longer run against one database; one that loses its lock exits (#1762; see Known limits for the overlap during a database outage).
- **A new agent connection now has 5 s, not 11 s, to send its register (#674).** An owned agent before 0.5.0 can wait up to 10 s on a slow recovery actor before it registers, and is dropped on every attempt while its actor stays slow, and the retries can lock out new agent connections from the same address for a minute: while any GPU host still runs one, set `QUASAR_AGENT_REGISTER_TIMEOUT_S=11` on the control plane (5 to 30 s; anything else warns and uses 5). A Compose install sets it in `deploy/.env`, a control plane started directly (`make dev-cp`) in its process environment; an owned install, after the update, as a seed input or with `docker exec -it quasar-recovery quasar-recovery reconfigure --yes QUASAR_AGENT_REGISTER_TIMEOUT_S=11` (the 0.6.7 control plane refuses it, so the 5 s window applies from the update until you run it). The control-plane image moves to recipe revision 6.

### Added
- **A launch whose answer was lost can be repeated without launching twice (#1866, amendment 120).** `POST /v1/sessions` takes an optional `Idempotency-Key` header (16 to 64 characters, `A-Za-z0-9_-`). A repeat with the same key and body answers `200` with the session the first request made, in whatever state it is in, and launches nothing; the same key with a different body is `409 idempotency_key_reused`; a launch that made no session leaves the key free. `GET /v1/me` says `launch_idempotency_v1: true` so a client knows before it repeats, and the session shows the key as `idempotency_key`. A launch sent with a key finishes on the server even if its client disconnects. The web client sends a key with every launch and, on a server that advertises it, asks again when a launch gets no answer. Without the header nothing changes. Adds migration 0126 (two nullable columns and an index on `sessions`).
- **Couch co-op: a host can give each session up to four virtual gamepads (#1466, ADR 0015).** Set `QUASAR_VIRTUAL_PADS` (1 to 4) on the node agent and each player's controller drives its own pad. The default stays 1, which behaves as before: with more, every game on that host sees that many connected controllers. On an owned install set it with `quasar-recovery reconfigure`.
- Session reads serve `attachment`: `attached` says whether a client is attached to the session now, and `this_device` tells the caller whether that client is its own device or another one, without naming any device (#1867, protocol amendment 121). A host reports its WebTransport clients with the new agent message `media_client` (capability `media_client_v1`); a WebTransport session reads `attached: null` until its host has reported on it over its current connection, so also while the host is disconnected or runs an agent from before this. Migration 0127 adds `session_tokens.device_id`.
- An admin can clear a user's recorded playback failures from People ▸ Users, so every profile hidden by a playback failure is offered to them again (#1830, amendment 119).
- The control plane relays a host's `transport_failed` report (amendment 111) only to the client socket it is for: each signaling socket gets an attachment id that goes on the answers relayed to the host, and a report whose id is missing, invalid or no longer current is dropped without ending the session (#1837).
- **Steam library discovery finds games on a second library disk and on a disk mounted over `steamapps` (#1822, amendment 115).** Declare the disk as a mount on the Steam app and list it in `QUASAR_APP_MOUNT_ALLOW`; the scan reads it read-only, as the library's owner, in a short-lived locked-down helper container. A mount whose host path doesn't exist is skipped and the other mounts are still read; after two scheduled scans its games are hidden from the users who had them, the same as an uninstalled game, and they come back on the first scan after the disk returns. A mount that exists but can't be read removes nothing. Switching library discovery on makes the control plane auto-create a Steam provider app that is entitled to every user (see #490 for restricting it). Launching a real game from a second library is not yet proven (#1822).
- The session page's warning banner (network or device) can now be dismissed for the current session; the top-docked HUD offset clears when it is hidden, a new session shows it again, and critical banners remain undismissible (#1824).
- `QUASAR_WEBRTC_PACER` configures `rtpgccbwe`'s leaky-bucket pacer properties (`pacing-factor`, `max-carry-ticks`, `max-queue-ms`, `rtx-lead`) without rebuilding the agent image, including `upstream` (`1.0 / -1 / 30 / false`) to reproduce 0.6.6 behaviour; see Changed for the 0.6.8 default (#1755).
- **Host policy review warns before approving Vulkan encode on a Vulkan-excluded GPU (#1808, protocol amendment 114).** When an explicit or deployment `vulkan` encoder choice can run on a GPU whose driver excludes Vulkan encode, `approval_preview.warnings[]` names the GPU and recommends `nvenc` (NVIDIA) or `va` (AMD), and the admin console displays the warning beside the approve button without rewriting the choice or blocking approval.
- **Experimental, off by default: `QUASAR_NVENC_SOFT_RETARGET=1` lets NVENC change bitrate without a new keyframe (#1805).** On NVENC, every ABR bitrate step currently restarts the encoder and sends a keyframe, because changing the VBV buffer size forces a full reconfigure. With the flag on, a step writes only the bitrate while the buffer stays between one and two frames at the new rate, and resizes it (to 1.4 frames) only when it leaves that range. It is off until a lab comparison shows it does not raise overshoot after a step down.
- `GET /v1/sessions/{id}` serves typed lifecycle fields: `revision`, `launch_phase`, `ready_to_reveal` and `reveal_reason`, `needs_user`, `app_launch_state`, `end_reason`, `reconnectable`, `budgets`, `generation` and `last_swap` (#1762, contract accreleus/quasar-protocol#87). The control plane opens the reveal itself for an agent without `session_lifecycle_v1`, and after 180 s for any agent; it reads the agent's `session_lifecycle` snapshot, `end_reason` on `session_state`, and stamps each app swap with a `swap_id`. `stop_reason` is still served. Older agents keep working.
- `GET /v1/sessions/{id}/events` streams the session as server-sent events, one full session per change with its `revision`, a heartbeat every 25 s, and authorization re-checked on each heartbeat (#1765). The session screen reads it and pauses its polling while the stream is healthy; it falls back to polling on silence, after two stream failures, and against an older control plane.
- **The server describes your Region and Input settings (#1767).** `GET /v1/settings/descriptor` (amendment 109) lists the fields, their labels and what is valid, with the timezone list taken from the server's own tz database. The account page draws those two sections from it and writes through `PATCH /v1/me/region-input` as before; against an older server it keeps the built-in sections.
- **An owned install can turn the `/play` document off (#1768).** Set `QUASAR_PLAY_DOCUMENT=false` as a seed input, or on the first machine with `docker exec -it quasar-recovery quasar-recovery reconfigure --yes QUASAR_PLAY_DOCUMENT=false`. The control-plane image moves to recipe revision 5.
- **The web server hosts a bundled `/play` client as a preview (#1766, #1768, #1780).** `/play` ships as a preview in 0.6.8: `/play` and `/play/*` serve `play.html` with a policy that allows WebAssembly, same-origin workers and cross-origin isolation (the app's own policy is unchanged), static files are served from `.br`/`.gz` siblings when present, and a slow static download is no longer cut at 10 s. `QUASAR_PLAY_DOCUMENT=false` turns it off, including on owned installs. Sign-in accepts `?next=` for `/app` and `/play` paths.
- **Evidence telemetry for WebTransport pacing/reordering and WebRTC loss recovery (#1694, #1446, #1755; protocol amendment 113).** The web client posts `wt_reorder_late_p99_ms`, `wt_reorder_late_samples` and `wt_audio_arrival_p99_ms` on WebTransport and cumulative `total_freezes_duration_ms`, `nack_count` and `retransmitted_packets_received` on WebRTC; the node agent posts cumulative `encoder_forced_keyframes` on fixed-GOP hardware encoders and reports resolved `wt_audio_pacing` and `wt_capacity` in `capacity.effective_settings`; the control plane and metric manifest ingest and store all seven keys.
- **Hot Loading for WebTransport (transport-neutral parks, behind `QUASAR_HOTLOAD_CROSS_TRANSPORT=on`, default off; amendment 106, #1214, #1197).** When enabled on a host agent, it advertises `adopt_restream_transport_v1`: a WebTransport launch adopts a warm Steam instead of restarting it, a WebTransport play parks on exit, and the library page warms Steam for WebTransport users too. A PyroWave launch adopts warm only a runtime a PyroWave play left behind. With the flag off (or on an older agent), the control plane never dispatches a cross-transport adoption; what an upgraded agent and control plane still change with the flag off is listed under Changed. The WebTransport sender of an adopted runtime is registered under the play session, and a WebTransport-to-WebRTC fallback during a fresh build waits on the server's lifecycle state (`running` / `stopping` or terminal). Three cases were not run in the lab and are not proven in 0.6.8: adopting a PyroWave session, a rebuild during an adopted session, and first-frame time of an adopted session compared like-for-like with a cold start.
- **The host half of the transport-failure report (#1837, protocol amendment 111).** The node agent numbers every WebRTC offer as it is made (`offer_seq`) and drops an answer that names any offer but the newest on its transport, so a late answer can no longer end a newer ICE restart. When a transport's ICE fails after its DTLS handshake, the agent tells the client attachment that declared `transport_failed`, once per attachment, and leaves the transport standing for the client to rebuild. A client from before the amendment is served as on 0.6.8, with one change: an offer the host has already replaced with a newer one, or whose transport is gone, is no longer sent. The report reaches a browser only once the control plane and web client carry the amendment too.
- Session reads serve `budgets.assign_timeout_s`: how long the control plane waits for a session to leave `assigned` once it has started the assign (the two agent acknowledgements plus the start watchdog, 110 s today), so a client can time that state against the server. It is `null` before that (while the host builds or pulls the image), after `assigned`, and after a control-plane restart (accreleus/photon#113, amendment 118).
- The host's `pong` carries `frames: { captured, encoded }`, two counters that never decrease, on the WebRTC input channel and the WebTransport control stream, so a client that stops receiving video can tell a host that still produces frames from one that does not; an unchanged screen may produce none, so counters that stand still prove nothing. PyroWave frames count as encoded while a client is on PyroWave; a host that cannot count encoded frames leaves the field out. The web client reads the field into its stats snapshot and shows nothing new (#1868, amendment 122).

### Changed
- `docs/configuration.md` says which relay URL form to write in the experimental `QUASAR_ICE_SERVERS`, what protects the connection to the relay for a browser and for a GStreamer-based client, and that the configured credential is shared by every user (#1877).
- **Dev tooling:** the WebRTC pacer regression test also runs a 10-packet burst loss under the shipped `max-queue-ms=10`, not only under a pinned 30 (#1826). No product change.
- **Dev tooling:** in the WebRTC pacer regression test a machine stall is no longer read as a slow pacer. A late wake is the machine's only when the kernel's CPU-wait account or an independent timer thread accounts for it; a run where the pacer wakes late by itself, or with too little left to judge, is run again, and an arm with five such runs fails. The bounds are unchanged, and the live WebRTC job's log now shows each arm's numbers when the test passes (#1820). No product change.
- **Dev tooling:** `make test-rust` and CI's node-agent job now end with a list of the tests that skipped themselves there, by reason, and the command that runs them; before, a green run looked the same as a full one. CI's live run now fails when any test that needs the toolchain image's GStreamer cannot run, not only the takeover and media-probe tests (#1785). No product change.
- **Dev tooling:** a console power-off grace test no longer fails on a slow machine, where the grace could end under its database reads; three sibling tests built the same way are changed with it (#1786). No product change.
- **Dev tooling:** a warm Steam adoption test no longer fails when it looks for the held session's stop before the control plane has sent it (#1847). No product change.
- **Dev tooling:** a web test pins the raw button and D-pad layout reported in #348: scrambled with a notice while the remap table has no entry for the pad, every reported control in its place with one. No controller behaves differently yet; the table still waits for a real capture.
- The WebRTC pacer's default leak ceiling is now 10 ms (`max-queue-ms=10`, was 30 in 0.6.7). The new WebRTC pacer default is no worse than 0.6.7 under packet loss, but the lab did not show the hoped-for drop in freezes against 0.6.6; burst-loss tuning continues in #1826. `QUASAR_WEBRTC_PACER=max-queue-ms=30` restores 0.6.7 (#1755).
- Dependency updates: control-plane Go modules (x/crypto, x/image), node agent crates (hyper, bytes, regex, url, gstreamer-base), web and site npm packages (including `@testing-library/jest-dom` 8) and three GitHub Actions.
- The agent now hands freed memory back to the system at each session end by default, so memory no longer climbs over many sessions (#1788); set `QUASAR_MALLOC_TRIM=0` to turn it off.
- **Hot Loading, with `QUASAR_HOTLOAD_CROSS_TRANSPORT` off too (#1214):**
  - A GPU-global drain fails a play whose adoption restream it interrupts at once (`end_reason: launch_failed` on `session_lifecycle_v1` connections). Before, the play was rebuilt fresh, but a drain follows only a GPU-global Vulkan fault and the agent restarts 15 s after the drain begins (independent of whether the drain reports are delivered, while refusing new assignments across any reconnect in that window), so that build ended as host lost or agent restarted anyway.
  - An adoption restream in flight (WebRTC-only included) is cancelled when the control-plane connection drops, not at reconnect. Nothing is built for its play either way.
  - An agent with home cleanup sends a terminal proof whose send failed again, first on its next connection, for every session.
  - After a Hot Loading adoption, the control plane sends the adopted runtime's old id one `session_stop` at the adopter's first report, and one per live adopter each time an agent registers. An agent treats it as nothing to do; a 0.6.7 agent logs one INFO line for each.
  - After any declined adoption (WebRTC to WebRTC included), an agent with home cleanup starts the fresh build only once the old runtime's cleanup is verified, its id retired and its terminal proof sent; before, it waited only for the old runtime's thread to exit, which raced: in 10 of 10 lab runs the new play progressed before the old home was proven terminal, and in 8 of 10 the new app mounted the shared home before the old source's removal was verified (0 of 10 with this change). The agent now wakes the terminal proof as soon as the old runner thread finishes (with a 30 ms bounded backstop behind it) instead of waiting up to 5 s for the next heartbeat tick, so verifying cleanup adds no idle wait to a decline. A fresh build that gives up on this wait (90 s, or a stop) reports after the proof, and one still waiting when the connection drops is stopped and never built.
- **A held stop stores the agent's typed `end_reason`** (`game_exited`, where `other` was served before), or `other` when it sends none, and claiming a parked session stores `other` on it (amendment 108, #1214).
- **A WebTransport session's registration ends as soon as the session starts stopping** (#1214): its client reads `session_ended` at the start of teardown, not at its end.
- **The session screen takes the launch, quick-switch and end-of-session facts from the server (#1764).** It reads the typed fields on the same poll (reveal, end reason, swap outcome, time budgets) instead of matching status text and running its own reveal and swap clocks; against an older control plane or agent it behaves as before. Visible differences: the "still looking / still starting" notice now appears after the server's start timeout (90 s today), a failed quick switch no longer shows the agent's reason, and the session menu's **Exit session** is now **End session**.
- Contract wording (amendment 104, #1695): `schema.md` now says a stored platform release manifest is parsed JSON, not the published bytes, so its signature is checked on the fetched asset, never on the stored row. No migration, no behaviour change.
- Node agent (#1763, amendment 108): the agent advertises `session_lifecycle_v1`. To a control plane that echoes it, it sends each session's lifecycle facts (revealed and why, Steam needing the user, the launch state, its app-boot and reveal-cap budgets) as a whole `session_lifecycle` snapshot on every change, stamped with the last swap it received, and after each registration it replays every session's last swap resolution before its snapshot. Swap reports carry the swap's `swap_id`, and `session_state` carries an `end_reason` where the agent ended the session itself. An older control plane sees no change.
- **Dev tooling:** the end-to-end suite gains the `stream-shaped` scenario (#1286): a held stream with a network shape applied and cleared mid-run, marked in `marks.jsonl`, collected and posted to bench in phase. A shaped bundle from an older runner (no `shaped_rows: 2` in its manifest) is refused with what to do.
- **Dev tooling:** `make bench-check` refuses a verdict that compared unlike runs: when a paired base and head run differ in the transport asked, a fallback part-way or the clear method, it exits 6 (not like for like, not a verdict) and names both runs and the differing fact (#1446). `bench_submit.py` tags a run whose trace holds a transport fallback `fallback=<reason>` so it is told apart.
- **Dev tooling:** CI's live WebRTC test job may run 60 minutes, up from 30; the suite reached 42 minutes, and one green run was cancelled at the old limit.
- **Dev tooling:** CI's node-agent fmt, clippy and test job may also run 45 minutes, up from 30; the WebTransport congestion simulations take it to 23-30 minutes, and two runs were cancelled at the limit.
- **Dev tooling:** the forced-keyframe count now also counts a restream rebuild's keyframe and follows the encoder's own GOP, and the keyed WebTransport audio verdict is judged instead of withheld (#1694, amendment 113).
- **Dev tooling:** `make ci` runs the gates CI runs on a pull request for the areas a change touches, and counts the tests each executed. A suite that runs no tests, fewer than its floor or skips more than its ceiling (`scripts/verify/ci-floors.txt`) now fails, in CI too. `make preflight` calls it, and `make hooks` (also part of `make init`) installs pre-commit and pre-push hooks for every worktree of a clone.
- The NVENC and VA sender behind the `QUASAR_WT_AUDIO_PACING=keyed` opt-in is replaced (#1694). The `keyed` WebTransport audio sender is experimental and off by default. In the lab it did worse than the default on AMD (VA) and NVIDIA (NVENC), and on NVENC it can stall (#1811). Do not turn it on for normal use.

### Removed
- **Classic layout is gone (#857).** It was deprecated in 0.5.1. If you still had it on, you now get the current library, game page, search and single account page, with nothing to do; the Account ▸ Appearance section, which held only its switch, went with it, and a bookmark to it opens the account page. The stored choice is ignored.

### Fixed
- The session page stops and says why when the server refuses a signaling message from the browser (WebSocket close code 1003). It used to show "Connection lost. Reconnecting…" and try 12 times (#1879).
- **A browser is told why the server closed its connection, even when it was still sending (#1879).** The control plane closed the signaling socket at once after the closing message. On some systems the browser then lost that message, saw a network fault, and tried again. The control plane now waits up to one second for the browser to close its side.
- **WebTransport: a late stick update can no longer leave a controller's stick deflected after the controller unplugs or a button changes (#1858).** The web client now sends the full gamepad state again 100 ms after a button change that followed a stick update. An update that arrives later than that can still hold the stick until that controller's next input. Reported and fixed by an outside contributor, in PR #1864.
- A session whose PyroWave client left (the play parked, was rebuilt or ended its sender) no longer keeps being treated as on PyroWave: `encoder_forced_keyframes` (amendment 113) is reported again for the next viewer, and a WebTransport sender given to an adopted runtime is bound to the session's metrics (#1868).
- **Dev tooling:** `make bench-check` exits 6 (not a verdict) instead of 3 when every regressed metric is one the two runs' metrics manifest versions measure differently on their transport, lists those metrics in a `NOTE` whenever the versions differ, and labels its verdicts `n=1` (#1813).
- With forward error correction on (`QUASAR_FEC_MODE`, off by default), WebRTC video no longer builds a standing queue in the sender's pacer. The FEC packets go through the same pacer: at 20% FEC about 1.32x the setpoint (the encoder's overshoot included) against a 1.25x pacing rate. While FEC is sent, the pacing rate is now multiplied by (1 + FEC percentage / 100). A `pacing-factor` you set in `QUASAR_WEBRTC_PACER` is multiplied too, so a 1.5 set to work around this becomes 1.8 at 20%: go back to the default. The `upstream` preset is not multiplied, and nothing changes with FEC off (#1756).
- **The web client now acts on a host's report that a stream's network path is lost, instead of waiting for its own checks (#1837, #1802, protocol amendment 111).** It reconnects at once and keeps the old connection's picture until the new connection's video track arrives. A new connection gets 26 s to show video before it is replaced, a refused attach is retried with a new token, and a recovery stops with a verdict after 118 s at most. A failed or refused attach now backs off, 1 s at first and 16 s at most, instead of retrying at once, with a last try 5 s before that limit. A launch whose attach fails gets three quick retries first, and waits for as long as its session is starting: the recovery limit does not apply to it. An audio-only loss waits up to 10 s for a pause in your input first. A session that ended while the client was reconnecting is no longer shown as a network problem. With a host or control plane from before this release the client still finds a loss with its own checks, and the limits above apply there too.
- The control plane now drops a host agent frame that names `type` twice or in another letter case, and a signaling frame that does the same for `session_id`, `attachment_id` or `msg`, so a network-path-lost report with no valid socket id cannot pass as an ordinary frame. This is stricter than ignoring an unknown field: the whole frame is dropped, and the agent's connection stays up. On the handshake, such a `type` on the `capacity` frame fails the handshake, and `register` is read as before. A report addressed to one client socket is written only while that socket is still the session's current one. A later attach waits up to a second for a write already under way, then drops the old socket's connection, which gets no close code; an attach that cannot register within the 15 s token bound is closed `4404` (#1837, protocol amendment 111).
- Deleting a user can no longer lose its audit record. `DELETE /v1/users/{id}` writes the `user.deleted` record in the same transaction as the delete; if the record cannot be written, the request answers `500` and the user stays (#1852).
- `reconnectable` on a session is now true for an `assigned` or `starting` session with its host agent connected, as the API contract says and as the token routes already accept those states. `reconnectable.transport` still does not look at whether the host's WebTransport endpoint is usable (#1857). It was true only for `running` (#1848).
- A session that nobody ever connected to no longer ends as a clean stop when the host gives up waiting: it ends `failed`, with the code `client_never_connected`, so Admin ▸ Sessions lists it under Failed with the headline "Nobody connected to this session", the activity feed records it, and it no longer counts as play time. The launch page says the same in plain words. It raises no fleet alert: a user who walked away is not a fault. A session that streamed and then went idle still ends `stopped`. Takes effect once the host runs this version (#1795).
- Relaunching an app while the host is still closing a session nobody connected to no longer says the app is already running. The old session reads `stopping` from the moment the host gives up waiting, so the launch page waits for it to close and then starts the new one; it still ends `failed` with `client_never_connected`, whatever a stop request does in that time. A launch refused because the previous session is still shutting down now carries `Retry-After: 2`. Takes effect once the host and the control plane both run this version; the contract text (amendment 123) is a draft, not yet signed (#1862).
- Ending a session at the same moment its host reports it ended answers `200` with the ended session; it could answer `500` (#1862).
- **The Steam library scan can no longer be led out of a user's home by a folder swapped for a symlink while it runs (#1832).** The scan of the home now reads every folder through the handle it checked, as the second-library reads already did; it reports the same games, but a game or folder name longer than 512 bytes is now cut there, so a home full of huge names can no longer take the agent down. A scan that overlaps another, or fails to start, no longer leaves an empty lock file in the agent's helper state folder, the agent clears old ones when it starts, and a scan finishing at the wrong moment no longer gets a GPU probe refused as busy.
- Reconnecting to a session that has ended or is stopping now answers `409 session_not_reconnectable` from `POST /v1/sessions/{id}/signaling-token`, as the API contract says, instead of `409 conflict`. A stopping session whose host agent is away gets that `409` too, not a `503` that told the client to keep retrying (#1844).
- Session reads no longer serve a `budgets` value outside the contract (an integer of at least 1, or `null`). A host with `QUASAR_STEAM_REVEAL_CAP_SECS=0` made `budgets.reveal_cap_s` read `0`, which a strict client rejects along with the whole session; it now reads `null`, the contract's value for a cap that is off. In the web client the "still starting" notice during app boot then follows the app boot timeout on such a host, not a 0 s budget (accreleus/photon#113).
- Home no longer shows the standard sections for a moment before your own layout loads: the shelves, the featured rail and the banner wait for the server's answer, and a failed re-read keeps the layout you had (#1703).
- A Home section title takes 64 characters as the server counts them, so an emoji counts as one, not two; a longer title is marked and cannot be saved (#1703).
- Deleting a host while its agent reconnects could fail with a database deadlock, or fail the reconnect's compatibility-tool or settings report instead (#1835, #1787).
- Deleting a host could also deadlock with a library scan report, a game exit that parks Steam, a launch into a parked Steam, a swap to another app, an image report, a console access reset or a placement edit for that host. Deleting a user or an app that has a home on that host could deadlock with it too. Whichever side lost failed, or the park was silently dropped. A large compatibility-tool report no longer holds up the host's heartbeat while it is stored (#1843).
- The Home layout editor can save again when the stored layout holds a section kind this server does not know (after a downgrade, say). It names that section, leaves it out of the list and removes it on Save; before, the server refused the whole layout (#1840).
- Home and Library no longer say "Your library is empty" for a moment before the library starts to load (#1845).
- Home no longer draws the library and then pushes it down when your layout arrives: it shows "Loading…" until the layout is known (#1846).
- The Home layout editor can also save a layout whose section carries extra settings this server does not accept (it keeps the section and clears those settings), and one with only sections it does not know. Its notice says what Save clears or removes, and that a removed section cannot be added back there; screen readers now announce it (#1851).
- Cancel on the "Recovering connection" banner now stops the recovery: the client makes no further attempt to reconnect, and closes a new connection that has no video yet. If that connection was already up on the host, the session ends about 11 seconds later unless you resume it from the library. Before, it started a new connection and kept asking for tokens. Once the stream has been shown, the button is there for as long as the banner is, also while a new connection is being set up, until its video arrives (the banner used to go away in between); it is never there under the launch screen, which has its own exit. A click that lands after the stream is back, or after the recovery has already ended, no longer changes anything. The banner also no longer says "Connection recovery stopped" while the client is still reconnecting; it says that only once nothing more is tried (#1853).
- **Dev tooling:** the `user-account` validation journey reads the username from the current profile card; it waited for a heading the card no longer has and timed out (#1841).
- **Dev tooling:** the simulated WebTransport web tests build their test payloads with far less CPU, so they are less likely to time out on a loaded machine (#1850).
- A host that could not keep up no longer marks a healthy device as too slow and steps its quality down for 14 days; existing "too slow" marks are cleared on upgrade (#1828).
- A launch profile this device could not present smoothly is offered again after 24 hours, marked risky, instead of staying hidden for 14 days; one smooth session on it clears the mark. It is not recommended while the device has a fresh probe and another profile is fully eligible (#1830).
- The launch flash was blocky in Safari on large screens (#1819).
- The web library, the in-session games pane and the account page listed only the first 50 apps; they now list every app (#1823).
- The admin console's users list, managed homes list, fleet hosts list, command palette and image detail now follow pagination past the first 50 rows instead of silently truncating (#1823).
- When only part of your library loads, Home, Library and the game page now say "Some of your library didn't load" instead of claiming none of it did; when a later refresh fails with your whole library on screen, they say "Couldn't refresh your library" (#1829).
- An image's "Used by" card in the admin console no longer says "Nothing points at this image" or "0 apps" before the apps have loaded, or when they fail to load (#1829).
- When a game, session, account, sign-in, setup or admin page fails to download, "Try again" on the "This view could not be rendered" screen now recovers by reloading; retrying in place never could in Chromium (#1829).
- Leaving a page, signing out or starting a newer load now stops a long list read instead of fetching the rest of its pages (#1829).
- Short loss bursts that each deliver two or three packets 15 ms or more late no longer switch a WebTransport session to WebRTC. A second now needs at least four packets that late before it counts as severe reordering; with two or three, the last verdict stands (#1836).
- **Admin Overview: a long "Needs attention" message now wraps inside its card instead of widening the card and scrolling the page sideways (#1821).**
- Frosted-glass surfaces now blur in Chrome and Firefox too; the build kept only the Safari form of the rule (#1825).
- In Safari, avatar initials and the timezone map can no longer be accidentally selected, the console shell and mobile menu fit the live viewport height on iPhone and iPad, and sticky table headers and the user menu no longer lose their border or let underlying text bleed through (#1817).
- **In Safari, admin console context menus, modals, drawers and trace tooltips are no longer misplaced or hidden behind cards (#1817).** Fixed-position overlays rendered inside glass cards were trapped by the card's `backdrop-filter` containing block and stacking context in WebKit (such as row menus on Streaming profiles and column-one cards on Launch profiles); they now portal to `document.body` so they anchor to the viewport and sit above every card.
- **The admin row menu takes keyboard focus again after portalling (#1817).** Opening a row menu focuses its first enabled item; Arrow keys, Home and End move across items, Escape closes and returns focus to the trigger, Tab closes the menu and moves on, and the focus highlight shows only for keyboard focus.
- **WebTransport video from NVENC H.264 no longer waits about 66 ms in the Mac Chrome decoder (#1814).** The stream now says it has no reordered frames, so the decoder releases each frame at once (the decoder-hold fix itself was measured at 1.6 ms, down from 67.5 ms on Mac Chrome at 1080p60). The reference-frame part (S1) is unproven in 0.6.8 because NVIDIA's H.264 encoder never produced the case it covers in the lab. This applies where NVENC encodes H.264: `QUASAR_ENCODER=nvenc`, driver 620.70.06 (where NVENC is automatic), or the per-session fallback when Vulkan H.264 is off or missing; NVIDIA hosts using Vulkan and WebRTC sessions were not affected.
- **WebTransport video playout now paces buffered frames to the display refresh and sizes its display buffer from recent frame arrival delays instead of a smoothed average (#1790).** Under 10 ms of network jitter this keeps frames from being shown late and piling into the same refresh; when two frames land on the same refresh boundary on a matched-or-faster display, playout holds the second frame for the next refresh instead of dropping the first. A clean link drains to no added buffer about 11 s after a startup stall at 60 fps (about 9 s at 120 fps), while a link that keeps jittering keeps its cushion, and a hidden tab bounds queued frames and recovers on return. In the lab, AMD glass-to-glass was +2.81 ms vs A/A +2.61 ms at n=8 (same build against itself). A 4K120 stream on a 60 Hz display presents 60 frames a second. #1790 stays open for further tuning.
- **A device sign-in code is now cleared from browser history as soon as the outcome shows, including when the same link is opened again after approving or denying.** Before, a decided code could stay in the page's history state for a moment after the outcome appeared, or come back when the link was opened again. The server already refuses a decided or expired code, so a leftover one signs nothing in.
- **A browser media-path drop after an ICE restart is no longer reported as a DTLS failure, and a DTLS failure no longer triggers a reconnect loop (#1789).** When Chrome reports `connectionState: failed` while ICE stays `disconnected` or `checking`, or while an ICE restart is still pending (neither lapsed after 15 s nor answered with an error, and excluding a rebuild's own replacement ladder), the web client classifies it as ICE/path loss and rebuilds with the amendment 110 reconnect message; a failure while ICE is `connected` or `completed` with no restart pending is reported as a DTLS failure and ends the session without reconnecting.
- **WebRTC and WebTransport now measure present-σ and bench g2g the same way (#1791).** On WebRTC, the frames in a video-frame callback the browser bundled together were each given the same average interval, so a stall inside that callback never showed. Those frames now count as on time, and any time beyond that counts as one long frame. On WebTransport, bench g2g was measured when a frame was handed to the screen, one to two refreshes before the frame is actually shown. It is now measured when the frame is shown, as on WebRTC. Earlier bench runs that compare the two transports are not comparable with new ones; the metric manifest version moves to `2026-12-14.1`.
- **A host's capacity or readiness report can no longer deadlock with a write that references the host.** The report updated the host row and then took a stronger lock on it, so a concurrent foreign-key check on the same host could get in between and one side failed with a database deadlock. The readiness verdict now takes the same lock strength as the update.
- **Hot Loading now sends the immediate `session_stop` after a declined adoption even for Steam apps without a managed home (#1794).** Previously, that stop was keyed on a managed-home claim row moving, so an app with `managed_home = false` could repark at the old runtime's size after a failed proof apply and a control-plane restart until the next agent register.
- **A WebTransport viewer that is taken over or turned away now receives the closing message before the connection closes.** The agent closed the connection in the same instant it wrote the message, so the browser saw only the close code (4410 on a takeover) and never the `bye` or `error` saying why. The agent now waits for the browser to acknowledge the message, for at most 2 seconds, before closing.
- **A browser that refuses the video stream no longer takes a session from a WebTransport viewer (fix to behaviour shipped since 0.6.0, #1781).** Since 0.6.0, a second device that joined a session held by a WebTransport viewer but answered its video with port 0 or `inactive` (typically a device that cannot decode the session's codec, such as an HEVC session opened in a browser without HEVC decode) closed that viewer with "taken over" and left nobody watching. Only an answer that accepts the video stream now takes over the session or becomes the session's owner for the idle deadline. A refusing device also no longer touches the video encoder (bitrate control, a forced keyframe, sending): before, it could freeze the WebTransport viewer's picture for about 12 seconds until that viewer fell back to WebRTC. This needs WebTransport turned on in the launch profile and a second device joining, so it was rare.
- **A browser session whose video connection failed (or stopped returning RTCP receiver reports) and that no client rebuilds now ends one idle window (120 s by default) after detection (the ICE failure or the evidence loss, with no backdating), where it used to stay `running` with frozen video (#1781).** This holds for a connection that never came up and while the app is still starting. The agent logs `token="transport-ice-failed"` once per failure (a reporting connection that recovers with receipt evidence and fails again logs again; a non-reporting connection never leaves `failed` in place). That deadline survives restart offers, answers, a rebuild's new connection and a rejoin; only a connection the host counts as routed (see below), a WebTransport takeover or a new session adopting the runtime ends it. Once a video transport has received a second RTCP receiver report that advances on an earlier one for the video stream (a duplicate non-advancing report does not promote; `idle-evidence-rule`, `rule=rr`), routing requires advancing receiver reports within a dynamic evidence window (30 s floor, widening to 2× observed interval for slower reporters), `failed` and the deadline clear only on receipt evidence, and if reports stop while ICE stays connected the deadline arms at detection (`transport-video-evidence-lost`); a transport with no advancing second receiver report keeps the legacy ICE/DTLS/sending check (plus readable `get-stats`, `rule=legacy`) only while its ICE has never failed, so non-reporting peers (and peers that emit a stray or duplicated report) are never reaped while playing or after a rebuild onto a successor transport (known limits: a rebuilt transport that reads connected, carries no video and never reports keeps the pre-0.6.8 behaviour for that transport; a peer that never sends reports and whose ICE truly recovers in place without rebuilding is ended one idle window later, which fails safe because amendment 110 measured that a failed transport does not carry video again in place; and a peer whose receiver reports have advanced and that then stops reporting while still receiving video is ended one detection window plus one idle window after its last report). The agent logs when the idle deadline starts (with `detected_at` and `last_evidence_at` in RFC 3339 UTC), is kept across handoffs, clears and fires (with the selected ICE candidate pair on start and clear), at most once per episode. Other idle deadlines behave as before. The idle reap and the peer-rejoin grace follow the client that holds the session, which only an answer the host actually applied or an accepted WebTransport `hello` makes: a connection that client is not using (an unused WebRTC connection beside WebTransport, one a takeover displaced, or the previous viewer's after an adoption) never starts or ends the window, a `hello` racing the grace's deadline is either accepted before it or refused, and a WebTransport client that came and went between checks counts, with the window running from its leaving (part of protocol amendment 111).
- **The admin console's Automatic encoder choice now honours the agent's per-GPU Vulkan encode exclusion (#1793, amendment 112).** Each GPU in `capacity.gpus[]` reports `vulkan_encode_excluded` from the agent's compatibility table (today NVIDIA 620.70.06), and both the control plane and the agent's policy check resolve an excluded GPU to its vendor hardware encoder (`nvenc` on NVIDIA, `va` on AMD) while leaving an explicit `vulkan` choice unchanged; a change of the flag supersedes a waiting approval, and a mixed-version mismatch rejects before restart with `resolved_mismatch`.
- **NVIDIA Vulkan encode is disabled on driver 620.70.06, and NVENC is used instead (#1783).** On that driver every Vulkan video encoder corrupts memory and aborts at teardown, so the media probe crashed and blocked the GPU, and a single-GPU host on the default encoder took no sessions until an admin set `nvenc`. The automatic encoder on 620.70.06, and only that version, is now NVENC, and a new readiness check, `nvidia_vulkan_encode_compatibility`, names the driver and the issue. A host explicitly set to `vulkan` still fails its media probe on that driver.
- **Game controllers now work in `/play`, and its fullscreen button works.** The bundled `/play` client never read the browser's controllers, so a pad did nothing in a `/play` session, and the fullscreen button in its overlay did nothing. The image now ships Photon `/play` bundle `play-web-fedddf65`, which also carries the next two `/play` fixes. It sends controller input the same way the classic client does, its fullscreen button puts the page in fullscreen, and the F11 hint is gone.
- **`/play` no longer fails to launch on an install whose launch profile picks WebTransport.** The bundled `/play` client reused the classic web client's device and sent no capability report of its own, so the server planned WebTransport from the classic client's report and `/play`, which streams over WebRTC only, refused the session. The bundled `/play` client now reports its own capabilities (no WebTransport) before every launch and asks for `webrtc` on each launch. The classic client sends its full report again on its next load, so its launches can still use WebTransport.
- **A `/play` browser session whose video stops without its connection ever failing now recovers.** A browser can keep reporting the video connection as connected through an outage that fails the host's side, so the bundled `/play` client never tried again and the picture stayed frozen. The bundled `/play` client no longer ends the session when the video connection fails, asks the host to restart ICE after 6 s without video, and once those attempts are spent in silence rebuilds its connections (protocol amendment 110, second erratum, which the protocol pin moves to). In a 30 s lab drop of the video path, video came back about 48 s in with the session intact.
- **A browser whose network dropped long enough for its connection to fail starts reconnecting about 15 s sooner (#1776).** Once the video connection's ICE reads `failed`, the web client now rebuilds its connections at once instead of first asking the host to restart ICE three times over 15 s, which cannot work then (#1775; protocol amendment 110 and its erratum, which the protocol pin moves to). A short drop (`disconnected`, or a stall the client notices itself) still asks for a restart, and never sends a second request on the same signaling socket while the first is unanswered (#1774).
- **A burst of ICE-restart requests no longer leaves a session unrejoinable (#1774).** The agent made a fresh offer for every `restart_ice`, so a client in recovery that asked three times at once answered an offer the agent no longer held, and the idle reaper ended the session. While a restart offer awaits its answer, further requests make no new offer: one that arrives once the offer has gone out is sent that same offer again (a retry, or a replacement signaling socket that never got it), and an offer unanswered after 15 s lets go, offering once more if a request joined it before it went out.
- **A host agent reconnecting with a live session no longer loops (#1771).** It sent the session's lifecycle snapshot before its capacity report, so the control plane closed the connection about once a second after a control-plane restart; the session lived only on the agent's grace and its lifecycle read stuck at booting.
- **An app that exits by itself after it has streamed now ends its session with `end_reason: app_exited` (#1770).** It read `other`, so a client could not tell it from an unknown end.
- **A control-plane restart no longer drops a revealed session back to `booting` (#1773).** Until the agent re-registered, the envelope read `launch_phase: booting` and `ready_to_reveal: false`; the generation's reveal latch now survives the connection that wrote it, as the contract says.
- **When the game exits by itself mid-stream, the web shows "Game closed" and returns to the library (#1772).** It showed "Connection recovery stopped". An exit before the stream appears, including a crash after the first frame, keeps its launch-failure card with the exit code, as in 0.6.7.
- A session that reaches running just as its start timeout fires is no longer failed and torn down; the timeout now applies only while the session is still starting on its host. A failed session's failure code is saved in the same step as the failure, so a reader never sees the failure without it (#1761). This fix is covered by unit and database tests and a code review; it was not exercised in the lab.
- The control plane no longer logs "session moved on; not failing it … start timed out" at info level for every session that started normally; that check now logs at debug.
- **WebTransport falls back to WebRTC when frames are lost in 3 of the last 10 seconds while packets arrive 15 ms or more out of order (was 3 of 5 seconds at any reordering) (#1446).** The 15 ms is the 99th percentile of how late a reordered packet arrives, measured before the retransmission budget caps it. A second of lost frames still counts when the last measurement in those 10 seconds was 15 ms or more and too few packets arrived late to measure again. Fallback triggers only from about 15 ms of reordering; around 10 ms it stays on WebTransport (in the lab, Chrome discarded about 1 in 50 packets at a 10 ms spread and the picture fell to 640x360). A tighter rule is planned for 0.6.9.
- **A single late datagram in a sparse second no longer forces the WebTransport-to-WebRTC fallback (#1446).** When a 1-second window has fewer than 100 filled frames, the reorder check now uses the second-largest late arrival instead of the single largest; dense seconds keep the 99th percentile.
- The phone sign-in screen no longer says a pairing "was started in another session" when it simply expired and was cleaned up; it now says the pairing is no longer available (#1753, amendment 107).
- Parent row deletion and token cleanup can use indexes for all three device-pairing foreign keys (#1753).
- An empty `X=` line in `deploy/.env` for an agent setting now means unset (#1718). Before, an empty `QUASAR_APP_PIDS_LIMIT` failed every app launch, an empty `QUASAR_IMAGE_SOURCE_HOSTS` refused every image build, an empty `QUASAR_CAPTURE_BITSTREAM` hid `QUASAR_CAPTURE_H264`, and the app boot timeout, Steam reveal cap and NVENC and Vulkan session limits logged a warning. A whitespace-only seccomp, 32-bit NVIDIA library path, RTP MTU or mic jitter value is fixed too.
- The node agent no longer starts with glibc's mmap threshold at 0. Compose and the recovery actor pass `MALLOC_ARENA_MAX`, `MALLOC_TRIM_THRESHOLD_` and `MALLOC_MMAP_THRESHOLD_` with an empty value when you have not set them, glibc reads an empty value as 0, and a threshold of 0 put every allocation on its own pages: about 100 MiB more memory at start and about 0.5 MiB more after each Hot Loading encoder rebuild. In the dev container 60 rebuilds grew 0.5 MiB each with the empty variables and 23 KiB each without. The agent image's entrypoint now drops them when empty, as it already did for `LIBVA_TRACE`; a value you set still applies. Owned installs get it with their next agent image (#1188). Not fully proven in 0.6.8: over 200 Hot Loading rebuilds on the NVIDIA test host the environment check passed and growth was about 60 KiB per rebuild (bound 100 KiB), but the agent's mapped heap sat at 20.8 MiB, over the test's 10 MiB bound. It stayed flat across all 200 rebuilds, so it is a fixed size rather than growth.
- **WebTransport capacity detection v2 (`QUASAR_WT_CAPACITY=v2`, opt-in): a policer that drops only during busy scenes after Wi-Fi bursts now sets a hold (#1652).** Each of its loss runs counted as another Wi-Fi burst, so no hold was ever set and the rate climbed back over the policer (10 of 64 simulator seeds; now none). A run where the sender rose over its earlier rate and the loss took only that rise no longer counts as Wi-Fi. Legacy is unchanged.
- **WebTransport capacity detection v2 (`QUASAR_WT_CAPACITY=v2`, opt-in): a hold whose probe got too few datagrams out now probes again, and a probe that meets the link's edge ends its blind climb and puts the line back under what that probe got through (#1652, #1725).** Before, that climb could pass a later, higher policer and end the hold at the ceiling, with the setpoint over the policer (3 of 16 simulator seeds on a 6600 kbit/s policer with a 1.95 s bucket). Cost, over 64 simulator seeds: back at 1080p within 25 s of a cap lifting 51 → 47 seeds behind a 750 kB bucket and 48 → 50 behind a 1.5 MB one; the seeds lost are starved holds that came back fast only by climbing past the policer. Legacy is unchanged.
- WebRTC sessions under packet loss: retransmissions no longer wait in the sender's pacer behind the video queued before them. They used to wait behind the rest of a frame being paced, a keyframe's last 30 ms, or the queue that builds when loss cuts the estimate below what the encoder sends (up to about 30 ms each); at normal rates they now leave at the pacer's next 5 ms tick, ahead of queued video. While video is waiting, retransmissions get about half of the sending budget, at any bitrate, so a large batch cannot hold video back for long. 0.6.7's pacer froze more often than 0.6.6 under 2 % loss (about 2.5 short freezes in a 90-second run instead of 1.1); in the lab this change alone was neutral against 0.6.7 under 2 % loss; see Changed for the 10 ms leak ceiling and its lab result. A clean link sends no retransmissions, so it is unchanged. The change is a patch to gst-plugins-rs, in the toolchain image (#1755).
- The E2E `stream-hold` runner no longer copies the whole bench frame ring and window list out of the page every 10 s: `__qBench.dump(since)` returns only what is new, so the measurement no longer stalls the page it measures as a long hold ages. Windows from holds past 60 minutes are now all kept, not the last 3600.
- The E2E `stream-hold` runner now launches a 4K profile: `profile: 2160p120` asks the Launch options sheet for its "4K" resolution row instead of "2160p", which it does not have (#1717). `docs/testing-e2e-suite.md` lists the accepted heights.
- The WebGPU presenter no longer tracks submit completions for frames it draws without the sharpen pass, so the sharpen self-disable check costs nothing while the pass is off (#1754).
- **Bench g2g on WebTransport no longer counts a frame the viewer never saw (#1797).** When two frames were drawn before the same screen refresh, the first was drawn over but still measured, so g2g read slightly high under bursts. It is now skipped and counts in `missing_indices`, as on WebRTC. Earlier WebTransport bench runs are not comparable under bursts; the metric manifest version moves to `2026-12-25.1`.
- **Bench g2g on WebTransport now includes a frame shown over 250 ms late (#1796).** On a visible page a long main-thread stall used to drop exactly the worst frames from g2g. Now a frame gives up only when the page is hidden, or when 120 later frames are waiting on a page that gets no refresh, so g2g p95 and max can read higher than in earlier runs (same manifest version as #1797).

### Security

- **The page's Content-Security-Policy allows WebSockets only to the page's own origin and the signaling origin (#1149).** `connect-src` was `'self' ws: wss: https:`; on a page it is now `'self'`, the signaling origin and `https:`, and on files and API responses at most `'self'`. HTTPS to any host stays allowed on a page, because WebTransport connects to each host's own origin and those are not listed. A signaling origin on another host than the page's must have a plain or punycode name (`docs/operations/hardened-deployment.md`).
- The control plane is built with Go 1.26.12 (was 1.26.8), clearing 19 Go standard-library advisories in net/http, mime/multipart, net/textproto, crypto/tls, crypto/x509 and html/template that its HTTP server can reach (govulncheck on the built binary: 19 before, 0 after). 0.6.7 shipped with the same 1.26.8 builder.
- serde_json 1.0.157 and rustls-webpki 0.103.16 in the node agent (RUSTSEC-2026-0650, -0649, -0659, -0382). The agent's build was not exploitable through the WebTransport handshake (serde_json's `raw_value` feature is off); this removes the latent case. The agent now rejects distrusted emSign intermediates on its outbound TLS.
- The control plane rejects unsupported SDP attributes from clients: a signaling message that names one, that repeats a JSON member, or whose `sdp` is not a string is refused with WebSocket close code 1003 and is not relayed to the host. The messages browsers and the native client send are relayed unchanged.

### Known limits
- **Instance lock during a database outage (#1762):** if a control plane loses its database connection and a second control plane takes over the same database, both can run at once for a short time: about 5 seconds on a clean disconnect, up to about 15 seconds if the first can still reach the database, and up to about 75 seconds if it cannot. During that time the first one's background workers can still send commands to agents before it exits.
- **WebTransport fallback on light reordering (#1836):** a link that really reorders, but delivers fewer than four packets 15 ms or more late in any one second, stays on WebTransport even when frames are lost. How often real Wi-Fi delivers packets that late has not been measured.
- **VA encode sends a keyframe at every bitrate change (#1809):** on hosts set to the VA encoder (`QUASAR_ENCODER=va`, and the Intel default), each adaptive-bitrate step restarts the encoder's keyframe cycle, for H.264, HEVC and AV1. GStreamer's VA elements have no way to change the bitrate without it. Vulkan, the default on AMD and NVIDIA, is not affected.
- **WebTransport fallback on sparse reordering (#1446):** a second with only a few datagrams no longer falls back over a single late datagram, but sparse loss bursts that each carry two or more datagrams at least 15 ms late can still switch the session to WebRTC, which 0.6.7 did not do. Whether real Wi-Fi produces this pattern is not known (#1836).
- **Native client recovery:** 0.6.8 claims no native-client recovery behaviour. After a lost transport, a native client's session is reaped one idle window later unless the client rebuilds. Recovery is claimed only for the web clients that rebuild.
- **Protocol amendment 111 scope:** 0.6.8 implements amendment 111's restart gate, the media owner and idle deadline, and the relay rules. It does not implement the transport-failure report path (`transport_failed`, `attachment_id`, `offer_seq`, `accepts`); that is planned for a later release.
- **Safari release testing waived:** the Safari release-test rows were not run for this release.
- **WebTransport stays opt-in:** there is no WebTransport default flip in 0.6.8; WebTransport remains opt-in.
- **Client advisories:** the bundled `/play` preview and the alpha native client carry serde_json 1.0.154, url 2.5.8 and heapless 0.9.3 advisories, reachable only through data from the user's own server; they are fixed in the next client build.

## 0.6.7 — 2026-12-06

### Upgrading
- **This release changes the database (migrations 0120 and 0121), so there is no going back below it.** Once applied, an older control plane will not start. For Quasar's own database the way back is a restore of the dump the update takes first (`docs/upgrading.md`, "The one-way migration rule"); on your own database, back up first. Fleet ▸ Releases ▸ Update Quasar waits for live sessions to end before it replaces the control plane (or tick "Update now" to end them), and automatic updates never install a release that changes the database.

### Added

- The page a non-Photon camera lands on after scanning a sign-in QR code (`/app/device-pair`) now links to Photon's download page and says it is available for Mac and Linux (alpha); it still makes no request and never reads the code (#1730).
- Groundwork for signing in a phone or tablet with Photon, not linked from the account pages until Photon is generally available: at `/app/account/devices/pair` the web client shows a QR code for Photon to scan, then the phone that scanned it, and approves it with the 4-digit code the phone shows. A camera that is not Photon lands on `/app/device-pair`, which only says to scan with Photon. Closing, reloading or leaving that screen cancels a pairing nobody has approved (amendment 103, #1727).
- Sign in a phone or tablet by QR code (control plane): a signed-in screen shows a QR code, the phone scans it in Photon and shows a 4-digit code, and the owner types that code on the screen to approve. A second phone scanning the same code cancels the sign-in, three wrong codes deny it, and the phone gets a normal, revocable session with no admin power (amendment 103, #1727).
- Device sign-in by QR code (control plane): a TV or other device with no keyboard shows a code and a QR link, a signed-in user approves it on their phone, and the device gets a normal, revocable session on that user's account. The device's token never has admin power, and approving needs a sign-in from the last 15 minutes (amendment 102, #1720).
- A device approval page, `/app/device`, for signing a TV in by QR code: after signing in, you see what the device says it is, the requesting IP and time, and the account it will use, then Approve or Deny. The code comes from the link or is typed (amendment 102, #1720).
- The session trace's Client lane now plots a WebTransport session's capture-to-present time ("WT capture-to-present ms"), so such a session no longer shows no client latency. It is not glass-to-glass: it starts at encoder output, so capture and encode are not in it, and ends when the frame is handed to the presenter (#1035).

### Changed

- WebTransport sessions with **Sharpen an upscaled picture** on cost the viewer's GPU much less: the upscale pass takes 5 texture samples per pixel instead of 14 (26-51 % less of the pass's GPU time on the Mac test client), and if your GPU still cannot keep up while it draws (in 5 of the last 10 seconds, most frames drawn while an earlier one was still unfinished after 3 frame intervals), the player turns the pass off until you leave the session view and says so once in the browser console. A game that renders slowly or unevenly, or a stalling network, does not turn it off. The setting stays off by default. `?sharpen=old` draws the previous pass, for comparison (#1449).

### Fixed

- WebTransport streams: after a stalled browser tab, reordering seen long before is no longer counted as fresh, so loss reports for the next gaps are not delayed (#1726).
- A session the control plane ends because its host disconnected or its agent reconnected now gets the same `session.failed` activity entry and cleanup as one the stale sweep or a heartbeat ends (#1723).
- New opt-in for hosts that encode with NVENC or VA on the default WebTransport sender: `QUASAR_WT_AUDIO_PACING=keyed` keeps the sender's own queue out of a rate-capped link. Off by default: those encoders keep the 0.6.6 sender unless you set it, so #1694 is not fixed on a default install. On the lab (VA) audio under a 2 and 5 Mbit/s cap was 204-233 ms late at p99 where it was 2-5 s, and broke up 2-74 times a minute where it was 283-407. Don't use it where the link is shared with large downloads (video can fall to a few hundred kbit/s until they end) or where the route changes length by 200 ms or more. NVENC was not measured. Adaptive bitrate on and a standard codec only (#1694).
- A late "signed out" answer to a request made with an older sign-in no longer signs you out of a newer one in the same browser (#1727).
- Device sign-in polls with unknown codes now share one rate limit per IPv6 /64 (#674).
- WebTransport sessions on a link that reorders packets no longer report a delayed keyframe after a quiet scene as lost, which made the host cut the bitrate. Real losses are reported as fast as in 0.6.6, except that a packet lost right after the stream suddenly gets busier (a keyframe, or a scene picking up) can be reported up to one reorder window plus one feedback interval later than in 0.6.6 (#1622).
- The Vulkan encoders (H.264, HEVC, AV1) now treat 1 kbit/s as 1000 bit/s, not 1024, so a stream no longer runs about 2.4 % over its configured bitrate. The change is in the toolchain image, which has to be rebuilt. On NVIDIA the lab read 7986-7998 kbit/s at 8000; on AMD a test scene whose keyframes the encoder does not pay back still read 8336-8553, Steam 8002 (#1715).
- The NVENC encoders (H.264, HEVC, AV1: `QUASAR_ENCODER=nvenc`, or a per-codec fallback from Vulkan) now treat 1 kbit/s as 1000 bit/s, not 1024, as the Vulkan encoders already do, so an NVENC stream no longer runs about 2.4 % over its configured bitrate. The change is in the toolchain image, which has to be rebuilt (#1721).
- WebRTC sessions: the sender's pacer now targets 1.25 times the estimated link rate, and carries at most one 5 ms tick of unused allowance; the estimate and the bitrate ceiling are unchanged. With #1715's exact bitrate an AMD Vulkan stream sat at the pacer's rate and kept a standing queue, so presentation cadence got worse than 0.6.6. On the lab (AMD, H.264 1080p60) late-cadence frames are back to 0.6.6's level (about 0.6 % against 0.7 %; without this change about 2 %) and glass-to-glass latency is about 20 ms lower than 0.6.6; NVIDIA showed no significant change. Trade-off: with 2 % packet loss and 40 ms added one-way delay, that test stream froze more often than on 0.6.6, about 2.5 short freezes in a 90-second run instead of about 1.1 (about 0.25 s more time frozen), while its latency was about 15 ms lower. The change is a patch to gst-plugins-rs, in the toolchain image (#1715).
- WebTransport sessions: if the picture moves to PyroWave while the standard video decoder is still being set up, a setup that then fails no longer ends the session as `decoder_unsupported` (#1702).
- Stopping a session on an unresponsive host now returns `202 Accepted` before the HTTP write deadline (#1716).
- With capacity detection v2 (`QUASAR_WT_CAPACITY=v2`, opt-in), a client that does not decode FEC (its `hello` names no `xor`, or the ABR is off) now gets the default sender's capacity detection: v2 had no probe for it, and after a cap lifted it took 84-110 s to return to 1080p in the simulator where the default took 18-46 s; it now takes 8-31 s. The shipped web client always decodes FEC. On the lab it came back in 52-57 s where 0.6.6 took 82 s or never did, but while the cap lasts such a client now gets the default sender's lower rate (about 0.7 Mbit/s at 360p where 0.6.6's v2 held 3.9 Mbit/s at 540p) and can fall back to WebRTC. The agent logs `webtransport-capacity-legacy` when this applies (#1675).
- No change in behaviour: capacity detection v2's simulator rows that failed on most seeds (#1696) now run over 16 seeds and check what the design promises. A v2 capacity probe's repairs can still take a session over its configured bitrate while the probe runs (up to 1.4 × it, 3 × while it proves a lifted cap): capping probes at the maximum slowed the return to 1080p after a cap lift (simulator: 15 s where the default took 7, and 89 s on a policer with 4 % random loss) and let one row's setpoint go over its policer, so it was left out.
- One client-performance failure on an H.264 rung no longer bans whole launch profiles. A
  decode failure now makes only that codec's rung ineligible, so a device that decodes HEVC
  keeps the HEVC rungs of 1080p60, 1440p60 and 4K60 after one bad H.264 session. Only a
  later smooth session on the failed rung itself clears the failure, so a smooth session
  on the lower rung a launch fell back to no longer unbans the failed one, and failures
  stop counting after 14 days. A launch with an explicit codec is judged on the rung that
  codec dispatches, and an encoder-certification cap no longer moves it onto a failed
  rung. The launch gate now reads the same host codecs as the menu. A device that decodes
  only H.264, or has no fresh probe, is still refused when its H.264 rungs failed. A
  session launched with a size or frame-rate override, resized live away from its rung,
  or decoding another codec no longer records a result.

## 0.6.6 — 2026-11-29

### Upgrading
- **This release changes the database (migration 0119), so there is no going back below it.** Once applied, an older control plane will not start. For Quasar's own database the way back is a restore of the dump the update takes first (`docs/upgrading.md`, "The one-way migration rule"); on your own database, back up first. Fleet ▸ Releases ▸ Update Quasar waits for live sessions to end before it replaces the control plane (or tick "Update now" to end them), and automatic updates never install a release that changes the database.
- **Compose and source installs:** node-agent settings already set in `deploy/.env` that did nothing before (the ABR ladder and adaptation knobs, app container hardening, `QUASAR_GOP` and others, 56 in all) take effect at the next recreate. Check `deploy/.env` for stale lines before you update (#1714).
- **It worked when** Fleet ▸ Releases shows this release everywhere and the run ends `succeeded`.

### Added

- Home layout is set by the server: an admin picks the default sections, their order and titles in Settings, and each user can set their own on the account page (new layout). Clients render it, skip section kinds they do not know, and fall back to today's order on an older server (amendment 101, #1701).

### Changed

- CI now lints `web/` with ESLint (React hook rules, dropped or misused promises, non-exhaustive switches, and bans on async `setInterval` polls, per-render effect calls and unbounded WebGPU requests). Existing findings are counted in `web/eslint-suppressions.json`; only new ones fail.
- The node-agent tests now fail when the agent reads a `QUASAR_*` setting that is not in
  `docs/configuration.md`, cannot be set on an owned install, or is not passed through by
  Compose, unless it is listed with a reason. `QUASAR_HOST_FUSE` and the node agent's own
  `QUASAR_SESSION_GRACE_SECS` are now documented.
- Each pull request whose title starts with `fix` gets a "revert proof" CI job: the Go and
  vitest tests it adds or edits run on the code before the fix, and the job summary says
  which of them fail there (proved), still pass (unproved) or do not compile. Warn-only for
  now; `revert-proof: skip <reason>` in the pull request body exempts one.
- CI runs shellcheck over every shell script in the repository and the scripts the site
  generates, and fails on new findings. Two harness bugs it found are fixed: the NVENC fallback
  smoke now searches the agent's stderr during teardown, and `run-apitest.sh` honours
  `RESULTS_JSON`.
- CI now lints the control plane with golangci-lint (staticcheck SA, sqlclosecheck,
  rowserrcheck for pgx, and a ban on building an `http.Client` outside
  `internal/outbound`); four database reads no longer treat a partial result as
  complete.
- CI runs one lint entry point (`scripts/verify/lint.sh`, every check in
  `scripts/verify/lint.d/`) on each pull request and push, including the DX, release,
  web schema and served-script checks it did not run before. Clippy in CI now covers
  test code, and a `protocol/` change also runs the web jobs.
- CI: a pull request into `develop` or `integration/**` now builds the images its changes affect with `deploy/build-images.sh` and validates them against `deploy/image-contract.json`, publishing nothing. `build-images.sh --cache registry:` reads the cache packages the Images workflow writes (`<image>-cache`) and no longer exits 255 with no message on a `docker-container` builder.
- Clippy now rejects, in the whole `node-agent/` workspace, a lock or tracing span guard held across `.await`, a future bound to `let _`, and `tokio::sync::watch::Sender::send` (it drops the value when nothing is subscribed; the four calls now use `send_replace`).

### Fixed

- WebTransport sessions: a late error from the standard video decoder, after the picture has moved to PyroWave, no longer restarts it or leaves a keyframe wait that could end the connection as a lost stream; it is logged as a late error and not counted in `wt_decode_errors` (#1700).
- WebTransport sessions: a video decoder failure the player recovers from on its own is now written to the browser console, once per failure with a running count, so a test pass can count it, and the session's browser metrics carry the page view's total as `wt_decode_errors` (amendment 100). It was silent before (#1674).
- The E2E stream-hold runner takes its screenshot after recording the hold, so capture stalls no longer inflate WebTransport client loss during the measurement (#1642).
- No change in behaviour: the three WebTransport outage follow-ups of #1591 were already fixed in 0.6.4. A test now also holds the default sender (`QUASAR_WT_CAPACITY=legacy`) to not reading an outage's own losses as congestion, across the packet-number wrap.
- A session you stopped is no longer recorded as `host_lost` when the host's heartbeat or connection is reaped before the stop finishes. It ends `stopped` with no error and no `session.failed` activity row, so a native client no longer says the host went away after your own Leave. A host lost while a session is starting or running is reported as before (#1697).
- A bitrate cut the agent makes only to keep video plus FEC repairs under the configured maximum is traced as `abr.retarget` with reason `fec_bound`, so diagnostics can tell it from a congestion cut (`gcc_downshift`); the session verdict does not cite it as an ABR downshift. Capacity detection v2 (`QUASAR_WT_CAPACITY=v2`, opt-in) now applies that bound too: its sessions no longer send up to a quarter over their configured bitrate while FEC is on (a capacity probe's repairs apart: a probe can send up to about 1.4 × the bitrate, a lift probe up to 3 ×). In the simulator a v2 session then spends longer under 1080p after loss bursts (median 11 to 25 s of 240 s with bursts every 10 s) and can freeze a few more times on some rows (#1660).
- On a rate-capped link the default sender (`QUASAR_WT_CAPACITY=legacy`) should no longer stay a few percent over the link while the link's queue is still draining (#1693). A few seconds of loss, such as a full queue dropping, made it lose track of the queue for the rest of the cap, which also ended video pacing. The agent now logs why the follow-down is or is not acting (`webtransport-follow-down`).
- A PyroWave session at 4K120 should no longer fall back to the standard codec a few seconds after it starts. The first full-rate frames can cost the host's bandwidth estimate a cut to under PyroWave's floor, from which it climbs back over about 5 s; in the first 10 s after PyroWave starts, an estimate that is climbing no longer counts toward the 1 s step-down. A link that stays under the floor steps down as before (#1664).
- H.264, HEVC and AV1 streams from the Vulkan encoders now signal the colours they carry (BT.601 matrix, BT.709 primaries and transfer), so they are no longer shown as BT.709, which removes a small colour shift. The encoder input is tagged with the compositor's colorimetry in every session, not only PyroWave ones, and `vulkanh264enc` and `vulkanav1enc` write it into the stream with two new vendored GStreamer patches; HEVC already did. Pixels do not change, and input with no colorimetry writes none, as before. A session with a PyroWave grant signals BT.709 (its compositor converts with that matrix) even when the encoder starts before the compositor has negotiated, as it often does on AMD; such sessions came out untagged before. The NVENC encoders (`QUASAR_ENCODER=nvenc` or the per-codec fallback) convert with BT.709 and now say so (#1227).
- A release re-run without a signing key (a fork's lane) now removes the earlier run's `platform-release-manifest.v2.json.sig` instead of leaving a signature that no longer describes the manifest. ADR 0003 no longer claims the signature format can take a new field without a format bump: the verifier refuses unknown fields on purpose, so only a new algorithm that fits the existing entry shape can be added beside ed25519 (#155).
- Session verdicts report inconclusive when presentation and transport measurements are missing, and now include Photon stats in those measurements when the client sends them (#1690).
- Containerized make targets (`make test-web` and the other `verify.sh` and `dev.sh` runs) no longer
  leave root-owned files such as `web/dist` or `web/node_modules` in the checkout, which made the
  next host-side `lint.sh` fail with a permission error.
- On a Compose or source install, 56 node-agent settings (the ABR ladder and adaptation knobs,
  app container hardening, microphone, RTP MTU, `QUASAR_GOP`, `QUASAR_LOG_FORMAT` and others)
  now reach the agent from `deploy/.env`; before, setting one did nothing. An unset one stays
  unset. A line for one that was already in `deploy/.env` takes effect at the next recreate.
- A long error, reason or note with a multi-byte character at the length limit is now cut before that character instead of through it. Postgres refused the half character, so the host image error, catalog sync error, release failure reason or library rule note was not saved.
- The image checks for the PyroWave library's dependencies and the recovery binary's contents now fail when the tool they run is missing, fails or prints nothing, instead of passing.

### Security

- Release detection checks release signatures on an owned install (#824): the control plane asks its own recovery actor to verify each new stable release's `.sig` over the manifest it fetched, and under `verify` or `require` a release whose signature is missing or does not verify is not listed (counted in the detection run's `manifest_errors`). An actor that does not answer refuses the release for that pass; an actor too old to answer the question leaves listing as before, with a WARN. Under `off`, or without a recovery actor, nothing changes.

## 0.6.5 — 2026-11-28

### Fixed

- WebTransport audio breaks up much less on a rate-capped link with the default sender (`QUASAR_WT_CAPACITY=legacy`): on the lab at a 2 Mbit/s cap, audio underran a median 1.9 times a minute on NVIDIA from 15 s into the cap (0.6 on a clean link) and 0 times on AMD. Audio waited in the link's queue behind video: an unpaced keyframe once a second, and a bitrate left 10-16 % over the host's estimate inside the ABR's deadband (#1503), which kept up to 5 s of queue standing on the lab. Once the link's queue has stood for a second, the host now paces video at 1.25 × the estimate, as `v2` does, for as long as the estimate stays at its delay bound and the path does not keep reordering, and while the queue stands it lowers the bitrate to the estimate; after a Wi-Fi burst's loss, a short delay spike, or on a path that keeps reordering (half of a second's reports or more), neither applies (paced video on a reordering path reads as queueing, which made video less smooth on the lab's reorder row and could keep pacing on after a cap lifted). This runs only on encoders whose bitrate change is free (Vulkan, the default on NVIDIA and AMD, and openh264); on NVENC and VA every change costs a keyframe, so they keep the 0.6.4 sender. **Not fixed:** the first seconds of a new cap still fill the link's queue before the estimate comes down, so audio can still break up in the first ~15 s. `QUASAR_WT_AUDIO_PACING=off` puts back the 0.6.4 sender exactly. In the simulator, audio lateness at its p99 from 15 s into the cap drops from 93 to 18 ms at 5 Mbit/s and from 124 to 29-37 ms at 1.8-2.2 Mbit/s (#1321, #1433).
- A session with reference recovery on (`QUASAR_WT_REF_RECOVERY=on`, opt-in) no longer fails at its first resolution rung step on the Vulkan H.264 and HEVC encoders: they kept the input buffer of every frame they held as an anchor, which ran the scaler's four-slot ring in front of the encoder dry (`vulkanscale: output slot 1 still held by the encoder`). They now drop it once the frame is encoded, as the AV1 encoder already did; every Vulkan H.264 and HEVC session now releases it early, with reference recovery on or off (#1348).
- The release manifest lists the five encoder patches 0.6.4 added (reference recovery and non-reference P frames), so the release preflight records their sha256 like the other vendored GStreamer patches.
- A cause of the node agent hanging when a PyroWave stream stopped on NVIDIA (#1663) is removed: PyroWave's Vulkan library waited for the whole shared GPU device while the compositor and video encoder were still submitting on it; a vendored Granite patch makes it wait only for its own work.
- Reference recovery on H.264 (`QUASAR_WT_REF_RECOVERY=on`, opt-in) works in Chrome with VA-API hardware decode: the Vulkan H.264 encoder no longer sets `gaps_in_frame_num_value_allowed_flag`, which made Mesa's VA-API decoder fail every recovery frame and Chrome restart the decoder and ask for a key frame.
- **WebTransport capacity detection v2 (`QUASAR_WT_CAPACITY=v2`, opt-in) no longer climbs into a deep policer bucket after a Wi-Fi burst, and the browser leaves a reordering link sooner (#1652).** A burst that looks like Wi-Fi now releases the hold only after a probe proves the rate it was set from; a policer that drops only on the encoder's busy bursts no longer passes for Wi-Fi; a probe repair QUIC refuses no longer uses a sequence number, and a skipped one is no longer counted as too large. The keyframe the browser asks for after a Wi-Fi burst is no longer held back by the pacer, and a keyframe no longer stops a later burst from counting as Wi-Fi.
- The browser falls back from WebTransport to WebRTC when it gives up frames in 3 of the last 5 seconds on a reordering link, not only 3 seconds in a row. This applies to every WebTransport session, with or without capacity detection v2 (#1446).
- WebTransport capacity detection v2 (`QUASAR_WT_CAPACITY=v2`, opt-in) gets back to 1080p as soon as the default after a cap or a reordering link clears. It used to take 20-27 s against the default's 8-12 s, because its capacity probe climbed in 5 s steps. A probe that carries cleanly at a rate the link refused earlier in the same hold now doubles every second. The line then reaches the ceiling about 3 s after that probe starts. The faster climb and the end of the hold go only by what the browser reported receiving, so a link that lifts only part way keeps the hold at the line its probes proved.
- The recovery actor skips an agent variable it does not know instead of refusing the machine (#1667): it logs `actor-agent-variable-unknown`, does not pass the variable to the agent, and `reconfigure` can unset it. A host that set a 0.6.4 variable can now be reverted to 0.6.5 or later without unsetting it first; reverting to 0.6.4 or older still needs the workaround in `docs/upgrading.md`.
- **Flaky test: the PyroWave pacing timer's sub-millisecond wake test held an absolute 200 µs median, which a loaded CI runner missed (353 µs).** It now times the timerfd beside tokio's millisecond timer in the same run and asserts the timerfd wakes sooner and never early. Test-only.

## 0.6.4 — 2026-11-24

### Upgrading
- **Platform releases are signed and verified by default (#621).** A machine whose recovery actor reaches GitHub only through an HTTPS proxy, through a mirror behind a private certificate authority, or not at all refuses every stable apply with `signature_invalid` (the console still offers the release) until it runs `docker exec -it quasar-recovery quasar-recovery reconfigure --yes QUASAR_UPDATER_SIGNATURE_MODE=off`. A machine that recorded a signature mode keeps it. The releases published before this one (v0.4.0 to v0.6.3) get their signature uploaded by the maintainer; a named apply or revert to a release with no signature is refused `signature_missing`. See [Signing platform releases](docs/upgrading.md#signing-platform-releases).

### Security
- The recovery actor verifies release signatures by default: `QUASAR_UPDATER_SIGNATURE_MODE` defaults to `verify` and `QUASAR_UPDATER_TRUSTED_KEYS` to the org's release key, and under `verify` a release that names a version but publishes no signature is now refused `signature_missing`, so deleting a release's `.sig` no longer downgrades it to unverified. Requests that name no version (developer apply, edge, an unnamed revert) still apply with a WARN. The release signing key is a secret of the `release` environment, which only a run on a `v*` tag can use; the release job checks every signature against the org key compiled into the actor, and a tag release with no key fails instead of publishing unsigned (#621).

### Added
- `make release` can sign the release commit and tag with an SSH key (`QUASAR_RELEASE_TAG_SIGNING_KEY`), so GitHub shows them as Verified.
- The Vulkan H.264, HEVC and AV1 encoders can hold anchor frames and code the next frame from one after a loss instead of sending a key frame (the encoder half of #1348; off unless `QUASAR_WT_REF_RECOVERY=on`).
- The NVENC H.264 and HEVC encoders get the same anchor control; NVENC AV1 answers every recovery with a key frame (#1348).
- **A user-space UDP impairment relay for lab rows where the kernel has no netem (`scripts/harness/udprelay`, #1644).** It relays one WebTransport flow and applies a rate cap with a queue limit, a policer, delay and jitter, random loss, outages, burst drops and reordering, changed at run time over a loopback control and logged per second; `redirect.sh` routes one local user's UDP through it. Test tooling only ([guide](docs/testing-e2e-suite.md#shaping-without-kernel-netem-the-udp-relay)).
- The app editor warns, under the Steam library switch, when no (or more than one) enabled Steam provider app exists, so sharing launches would not share the library (#1631).
- **Opt-in (`QUASAR_WT_CAPACITY=v2`): WebTransport sound no longer drops out on a slow link (#1433, #1321).** On a link the stream filled, audio waited in the link's queue behind video the host sent faster than the link carried (each keyframe, once a second), and played about one gap a second. The host now sends audio ahead of any video it holds, and, once its estimate of the link is under the ceiling, paces video at 1.25 × the higher of that estimate and what the encoder sends (its bitrate plus FEC), so a keyframe waits at the host instead of in the link. A frame that finds the host's queue empty still goes to the network whole.
- **Opt-in (`QUASAR_WT_CAPACITY=v2`): WebTransport steps the picture down instead of freezing on a capped, shallow or policed link, and a rise in delay alone no longer cuts the bitrate (#1433, #1503).** The host sends video at no less than what the encoder produces, so an overload shows on the link instead of in the host's own queue, where the stall guard read it as a dead path. After a window that loses over 10 %, the host holds its bitrate under 0.85 × what that window delivered, at once, and the resolution does not step up while it holds. While it holds, the host probes the link with extra FEC repair datagrams sent right behind each frame (video stays at the line, and at the link's edge it is the repairs that overflow, so a probe costs no frame): a step carried at twice the line raises the line to 0.72 × that and the next probe doubles again (each step runs about 5 s, long enough to drain up to 2 s of a policer's burst bucket, which otherwise passed it clean and froze the picture, so the line never lands over the policer), and a probe that loses stops at once, so a link that lifts is back at 1080p in about 24 s instead of over a minute (23–31 s on the lab, up to 32 s over 2 % random loss) (a client without FEC still waits 60 s and probes at 2 % a second); a burst that comes back a second later from a sender under that line lowers it again, and a burst that loses as much at the lower bitrate and is over with the bitrate and the line where they were (Wi-Fi) ends the hold instead, so bursty Wi-Fi keeps 1080p, while a link that steps down again under the hold keeps it and steps down with it. A burst that begins on a keyframe never ends the hold (a bitrate just under a policer overflows it only on keyframes), and loss lasting a second sets a hold even soon after one ended. A hold set by delay alone is never ended that way. A quiet scene sets no hold, an encoder sending under its bitrate does once the heavy loss lasts half a second, the line reaches the encoder as video under the FEC its loss called for (so the resolution fits the link at once), the resolution waits 5 s into a hold before it steps down, and a keyframe stays paced while a hold is on. The bitrate also drops to 0.85 × what the link delivered when the datagrams that arrived came slower than they were sent, with the two largest delays between arrivals beyond their send gaps taken out, so a route change or a short blackout moves nothing; every loss but a short blackout or an outage counts. Loss that does not fall when the bitrate falls (random loss, as on Wi-Fi) is not congestion, so a link losing 3-6 % at random keeps the bitrate, and under a hold it keeps the line while the probe climbs over that loss. QUIC's window covers paths up to a 200 ms round trip. A probe that gets none of its datagrams out within 3 s falls back to that slow climb, and the stall guard reads only QUIC's own queue, so the resends, FEC and keyframe after a Wi-Fi burst no longer read as a dead path. v2 does not yet match the default on every lab row (Wi-Fi bursts and reordering are worse), so by default (`QUASAR_WT_CAPACITY=legacy`) 0.6.4 keeps 0.6.3's capacity detection and bitrate reading, with the sender fixes listed under Changed; set `v2` to try it.
- **Opt-in (`QUASAR_WT_REF_RECOVERY=on`): WebTransport repairs a late frame from the last frame the browser decoded instead of sending a key frame (#1348).** The browser reports that frame (`decoded`) in feedback and keyframe requests and resumes at the agent's recovery frame without resetting its decoder; the agent holds anchors on Vulkan H.264/HEVC/AV1 and NVENC HEVC and falls back to a key frame when none qualifies. Off by default until every hardware decoder row passes: off, the encoders' output is unchanged.
- PyroWave over WebTransport counts frames dropped by the receiver's pending-frame cap (`dropOldest`) and frames skipped by the in-flight decode gate separately in client diagnostics (`TelemetrySnapshot`, canvas `data-pyrowave-*-drops`, and per-window `bench.window` trace payloads) (#1635).
- **`QUASAR_NON_REF_P` (off by default):** every second P frame of an H.264 session on the Vulkan encoder is a non-reference frame (NVENC's driver ignores the request), flagged `discardable`; over WebTransport the host drops such a frame without a keyframe when held video has waited too long (a stalled path, or the pacer under `QUASAR_WT_CAPACITY=v2`) (#1322).

### Changed
- **WebTransport's default sender (`legacy`) changes in four small ways.** When QUIC's 1 MiB datagram buffer is full, video now waits at the host for up to the 250 ms resend window instead of QUIC dropping its oldest datagrams. A resend counts against its retry limit only once it is actually sent. Packet numbers follow send order for all video. A new `webtransport-keyframe-sent` log line records each keyframe. Everything else in `legacy` behaves as 0.6.3's sender.
- CI vets and tests the UDP relay module (`scripts/harness/udprelay`) (#1653).

### Fixed
- A Compose or source install can now turn on the opt-in WebTransport settings (`QUASAR_WT_CAPACITY`, `QUASAR_WT_REF_RECOVERY`, `QUASAR_NON_REF_P`) from `deploy/.env`; the Compose file did not pass them to the agent.
- **PyroWave over WebTransport keeps a 4K120 frame inside half a frame interval, climbs back from a rate cap, and counts what it holds (#1633, #1430).** The slices of a frame are woken by a sub-millisecond Linux timer instead of tokio's 1 ms one, which stretched a 4K120 frame's quarter-interval spread to the whole interval and left the pacer behind on about 25 frames a second; a frame whose slices are not all out when the next arrives sends what of the rest fits the burst budget at once and drops the remainder (counted in the per-second slice-spread line); with the precise timer the pacer never hands QUIC more than 200 kB without a gap between, however many frames a stalled sender finds queued. Where no such timer is available (`pyrowave-pacing-timer-unavailable`) the frame is cut in fewer slices so the pacer still keeps up, at the cost of one slice slightly over 200 kB at 4K120 and a spread that may pass half the frame interval. A cap that let go handed back the whole target, so on a link between the floor and the target the budget swung between the two every ~400 ms; it now climbs back at 1.5× a second, and only while the encoder fills its budget. The rate controller counts video held for room in QUIC's queue as waiting on QUIC, and the send log and arrivals deque hold the 0.5 s rate window at the 1 Gbit/s a profile can grant, not 400 Mbit/s.
- **Release signing follow-ups (#1646):** the release job treats a repository owned by `accreleus` as the org repository by owner rather than by name, so a rename inside the org still fails closed on an unsigned release instead of silently taking the fork path, and the Upgrading page now says a verifying machine refuses every stable (named) apply, while a developer apply or edge build applies with a warning.
- **WebTransport: the first receiver report after an outage no longer cuts the bitrate (#1433).** The losses of an outage are read from what the client's reports covered. On in both `QUASAR_WT_CAPACITY` modes.
- **WebTransport FEC no longer takes a session over its configured bitrate (#1301).** In legacy WebTransport sessions (the default) with ABR on and FEC on, the bitrate's ceiling is the configured maximum divided by one plus the repair share (up to 25 %). It applies at the next ABR write after the share rises (one second by default) and lifts only after the share has stayed lower for 10 s, so video plus repairs stays within the maximum, give or take one repair datagram (it could run up to 15 % over). A step down with FEC on no longer waits for the share to run out: from 8000 to a 5000 kbit/s link it took 22 s before, and on the lab it now lands within about a second of the FEC-off time on most runs. `QUASAR_WT_CAPACITY=v2` sessions are unchanged (#1660).
- PyroWave over WebTransport counts far fewer packets lost when the page stalls briefly (53–83 % fewer on the lab): a frame's deadline timer that fires late now waits four more frames for the datagram reads queued behind the stall (#1635).
- Warm Steam: when an adopting session's start ack is lost, the old runtime's cleanup proof can no longer release the managed-home hold while that session's stop is still in flight; the hold passes to the failed session and clears at its own proof (#1615).
- Node-agent tests that read their own log lines no longer fail at random under the parallel test runner (#1650).

## 0.6.3 — 2026-11-21

### Upgrading
- Callers of `make e2e-post` must now supply operator leak-scan patterns, including for dry runs (`DRY_RUN=1`). Use `LEAK_SCAN_OPERATOR_PATTERNS` or `LEAK_SCAN_PATTERNS_FILE`. See [posting in the E2E suite guide](docs/testing-e2e-suite.md#what-the-host-half-adds).
### Added
- **The end-to-end suite's `builds.json` now names the web client and the encoder (#1281).** The web build carries its commit and build time (bench mode reports them as `window.__qBench.build()`), and `e2e-collect` adds the negotiated encoder from the session's `caps.negotiated` event; `reference_app` and `gpu_driver` stay `null` with a reason: nothing ties either to the session (the host policy preview names a candidate GPU's driver, not the session's).

### Changed
- Dependency updates
- E2E hooks stop their process group on a failed ledger write, share a recovery wait deadline, and record uncleared hook warnings in run bundles. E2E posting leak-scans run bundles and refuses ambiguous conditions or empty app slugs (#1341).
- `make e2e-review` ranks `bench_n` (lowest) with accurate `offset_unknown` clock notes and control-plane-matching `is_hidden` handling, `stream-hold` captures `present_interval_sd_ms`, `present_interval_p95_ms`, and `is_hidden` from the page's own `/stats` posts so review anomaly rules run on client-only runner bundles without duplicating collected host samples, empty error messages always write a non-empty scenario reason, and `docs/testing-e2e-suite.md` and counter-rule comments are corrected (#1303).
- **E2E bench folds, review and `stream-hold` tighten unmeasured counts, non-marker apps and cadence guards (#1334).** `benchfold.mjs` and `bench_app_samples.py` omit `missing_indices`/`duplicated`/`reordered` on windows with no decoded marker (`e2e-review` skips ranking them when `bench_decoded <= 0`), `stream-hold` adds optional `expect_marker` (excluded from bench scenario names) and finite-number instrument guards, cadence tests pin `hitchCount`'s hidden-span exclusion and `>=` boundary, and `docs/testing-e2e-suite.md` wraps the runner sections.
- **E2E fallback/input scenarios and bundle credential checks tighten lock-log isolation, honest lock wording, surface/move-log guards and glued credential names (#1343).** `input-kbm` starts its page recorder after pointer lock settles so lock clicks stay out of `input-sent.json`, states only the observed wait and unknown cause when no "Click to play" layer appears, and guards unreadable or throwing move logs as `pass: null`; `transport-fallback` records freeze as `null` with a reason (never `0`) when no visible `<video>`/canvas surface exists at the fault; and `bundle.mjs` flags glued credential names (`accessToken=`, `authtoken=`, `myApiKey=`) linearly without breaking prose exemptions.
- **E2E client pack follow-ups tighten the Windows launcher notes, sign-in diagnostics, `playwright-core` resolution, archive name limits and headless/error handling (#1280).** the README says to quote an address that holds `&` or `=`, `doctor` reports which sign-in source was used (without printing credentials) and flags a Notepad `signin.txt.txt`, the pinned `playwright-core` wins over an unrelated `playwright` above the unpacked folder, `README.txt` clarifies that `doctor` writes no zip, `archive.mjs` enforces tar's 100-byte name limit in UTF-8 bytes, default `quasar-e2e-pack-*` archives are git-ignored, `QUASAR_E2E_HEADLESS=1|0` overrides headless mode (default unchanged), and `pack-run.mjs` reports `reason=browser-close` (or `runner-error`) instead of `reason=no-bundle` when the runner wrote a bundle before failing on browser close; offline tests now cover the full unpacked run path and the real `npm ci` spawn environment.

### Fixed
- WebTransport PyroWave frames are handed to QUIC in slices of at most 128 KiB, one per timer deadline across a target of a quarter of the frame interval (audio and control keep running between slices), instead of one ~435 KB burst per frame, which lost thousands of datagrams at 1080p60 (#1606).
- WebTransport keeps its initial 100 ms video repair estimate until the first retransmission is measured, so a faster control-stream pong no longer causes premature repeat NACKs or keyframe requests (#1436).
- End-to-end review anchors hitch warm-up on browser telemetry, and collection accepts a diagnostic read with exactly 1,000 raw samples when its event responses are below the cap.
- End-to-end collection now splits capped trace reads by raw sample count, validates session and host setting vocabularies, and shows each collected window's verdict in offline diagnoses (#1331).
- WebTransport repeat NACK timing now waits on the longer of the smoothed control-stream path round trip that caps the reorder window and the measured repair round trip, avoiding premature duplicate NACKs on congested links (#1436).
- WebTransport input detects full writers, combines pending relative mouse deltas, and keeps the latest absolute position when datagrams back up. Pending relative motion goes out before the next button, key, scroll, or other input event (#1154).
- WebTransport preserves session-ended and takeover close reasons during connection and keeps the WebRTC fallback cause visible after reload (#1478).
- A failed start during warm Steam adoption immediately queues teardown of the new session (#768).

## 0.6.2 — 2026-11-20

### Upgrading
- **This release changes the database (migration 0118), so there is no going back below it.** Once applied, an older control plane will not start. For Quasar's own database the way back is a restore of the dump the update takes first (`docs/upgrading.md`, "The one-way migration rule"); on your own database, back up first. Fleet ▸ Releases ▸ Update Quasar waits for live sessions to end before it replaces the control plane (or tick "Update now" to end them), and automatic updates never install a release that changes the database.
- **It worked when** Fleet ▸ Releases shows this release everywhere and the run ends `succeeded`.

### Added
- **CI now scans pull requests for credentials (#595).** A new gitleaks job in `.github/workflows/leak-scan.yml` runs on the pinned `ghcr.io/gitleaks/gitleaks:v8.30.1` image (pinned by version and digest) with no repository secret, so a fork pull request scans too; it scans the pull request's own commits, and a credential-shaped string fails the check before merge. Test fixtures and known false positives are allow-listed in the committed `.gitleaks.toml`.
- **The app editor can set GPU access and the two container opt-outs for an app that brings its own image (#179).** A new Container group on the Runtime tab has switches for GPU access, privilege-escalation blocking and unmasking /proc and /sys. It is hidden when the app uses a runtime preset, which supplies them.

### Fixed
- **A stream lowered below the compositor's size no longer freezes or shows the cursor seconds late (#981).** The compositor's scale stage on the Vulkan path handed the encoder frames with no timestamp, so the video's RTP timestamps stood still and a browser dropped the frames as duplicates while it kept decoding at 60 fps. The scale stage now carries each frame's timestamp and duration through (compositor pin moved to the fix).
- The control plane logs why a desktop's Steam library could not be shared (#1246).
- **A reload rejoins its own live session instead of ending it (amendment 92, #1005).** When a page reloads during a live session, the agent holds the session for a ten-second peer-rejoin grace after the existing one-second stop grace: it stays `running`, encoding to nobody and keeping the application, the pipeline and signaling alive, so the reloaded page's new peer connections rejoin the same session (same id, stream and app) instead of the mint answering `409 session_not_reconnectable`. If no peer rejoins inside the grace, the session ends exactly as before: `stopped` with `peer disconnected: WebRTC data channel closed`.
- **A WebTransport reordering window no longer waits out a bad ping sample, and a session with no video ends on its own (#1436).** The window the agent may repair behind is now bounded by a smoothed path round trip: one pong 3 s late can no longer double the sample once and open the window for its second, nor drop a fresh cap to 0 on a spike, and before the first pong the path is unknown so nothing is held (the full 150 ms clamp still limits the hold). A connection that has carried no video datagram at all is now bounded from when it opened instead of never ending. A session that switches to PyroWave mid-stream clears the standard decoder's stale keyframe wait, so a reconnect is not ended as a lost stream by a wait that no longer belongs to the picture; the keyframe-lost end already names its path in the log and the fallback's cause (#1443), now pinned by a test.
- **A PyroWave session tells the player why it stepped down once, not on every reconnect, and its rate estimate reads the whole 0.5 s window at a 400 Mbit/s grant (#1430).** The notice fired from every connection's `hello_ack`, so a resync repeated the session's step-down record and could show it twice; the runtime now announces each reason once per session, whichever connection carried it. The send log and the arrivals deque were sized for the standard codec's 100 Mbit/s, about 0.38 s at PyroWave's 400 Mbit/s grant, so windows there could read as application-limited; both now hold the whole 0.5 s window (~21 800 datagrams). A new test pins a whole-frame burst phase-locked to the 100 ms backlog judgement: the queue waits at the tick but the report between ticks shows it drained, so it is not the standing queue that caps.
- **The HUD Display pane's sharpen row no longer sits between the stream-resolution control and its caption (#1470).** The sharpen switch (and, on a WebRTC session, its disabled-reason note) came before the resolution note, so the caption read as if it belonged to the sharpen switch; the caption is back under its control and the sharpen row after it.
- **A swap into a managed-home app is refused on a node agent without terminal home cleanup (#1429).** Such an agent takes no hold on the target's home, and the session keeps the old `app_id` until the agent reports the swap complete, so a launch of that app or another session's swap into it admitted in between passed the single-writer guard and mounted the same home twice. The swap now answers `409 session_not_swappable`, as the swapper already answers a managed-home swap whose agent connection is gone; an agent that loses cleanup between the swap's guard and its handoff is refused the same way, releasing what the guard took. This replaces the swap's earlier answer on such an agent, which ran a sharing desktop without the Steam library (#1253): the swap is refused instead. Every agent that reports `terminal_home_cleanup_v1` is unchanged.
- **The Releases tab names a held-back release instead of saying nothing newer was detected (#1484, amendment 83).** When the channel selects no release at or above the installed control plane, `available` is empty and the view carries `held_back` — the newest release the channel picks, omitted only because its schema is below the installed control plane's. The empty release card now reads that note (the channel, the held-back schema, the installed schema) rather than the blanket "Nothing newer … detected", and it never offers to apply it, per the rule that `held_back` gates and offers nothing. **The app editor shows a derived tile's managed home, read from the API (#1484, amendment 82).** A tile discovered under a parent had no managed-home line; it now shows `effective_managed_home` / `effective_home_container_path` as the control plane resolved them. The editable form still previews the launch's own rule, because it shows unsaved edits the API has not resolved yet.
- **The bench settle wait for in-flight readbacks is bounded by one deadline on one clock (#1575).** `settleReadbacks` raced a fresh `settleDelay(READBACK_SETTLE_MS)` on every pass and checked the deadline only afterwards, so the deadline (on the injected `nowEpochMs`) and the wait (on real `setTimeout` time) were two clocks and the settle could run to about 500 ms with frames still arriving. It now starts one timer for the whole wait and races every pass against it, so the wait is at most `READBACK_SETTLE_MS` even with a frozen injected clock. This follow-up to #1571 also gains the two tests its guards lacked: one for the loop that waits until `readTail` stops changing (a frame submitted during the wait is measured in its own window, not pushed to the next, #1454) and one for the `if (!this.running) return` guard in `tick()`, each a reversion test that fails if that logic is replaced.
- **ABR rung steps re-check the encoder's owner under the write lock, and a takeover drops the previous loop's window hook before writing the launch point (#1582).** #1572 put bitrate and speed-bias writes under one owner-checked lock, but `step_rung`'s `actuate` → `lever.set_rung` ran after only `report`'s early owner check, and the previous loop's window hook could still step a rung between `take_over` and the new loop's `set_on_window`. The rung write now re-checks the owner under `lock_abr_write`, and `take_over` drops only the window hook (leaving the drain hook and the claimed owner) before it writes the launch point; a deterministic pause between the planner's decision and the lever write pins that a step cannot land after a takeover restored the launch size.
- **ABR rung steps no longer publish their floor/rung echo over a launch point a takeover just wrote (#1599).** `step_rung` writes the rung under an owner check, then publishes the rung's floor and ladder rung to the metrics — but a takeover that claimed the encoder in that gap would have that step's echo land on the launch point the takeover just wrote back, so the metrics showed a rung the new loop never set. The echo publish now checks the owner and stores under the same write lock the takeover writes the launch point under, so a step that lost the encoder between its write and its echo publishes nothing; a deterministic pause between the write and the echo pins it (a takeover between them leaves the echoed floor/rung at the launch values).
- **A render-only display PATCH no longer reports the launch size as the external size (#1587).** `displayState.setRender` created a cache entry before any metrics sample, and the Session resource's external-size overlay treated an entry with no size as "at launch", so the `202` and the next `GET` emitted `external_width`/`external_height` at the launch size even though neither a stream `202` nor a sample had reported the encoded size. The cache now tracks whether the external size is known at all separately from whether it differs from launch, and omits the pair until a stream `202` or a display-aware sample sets it.
- **A WebTransport session no longer loses its fast regrow after an outage (#1557).** The first receiver report after an outage counted the packets sent during it as congestion, so the loss cut dropped the estimate's memory of what the link carried and the estimate fell back to the ordinary 8 %/s regrow even when the path's capacity had returned. Losses inside a detected silence are now read as the outage's own and skipped for that first report; a later loss cut on packets really sent under congestion still ends the regrow (#1417).
- **The CI package install's apt mirror fallback works on runners whose sources are deb822, switches mirror and installs from it (#1580, #1581 r2).** The fallback concatenated the runner's `ubuntu.sources` into a one-line source list, which apt rejects (`Type 'Types:' is not known`), so every switched-mirror retry failed at once; the regenerated sources now keep one file per original, in its own format, and the runner's mirror list (`mirror+file:` URIs) is replaced by the target mirror too, so a switch really leaves the stalled host. The CI install script retried the runner's regional mirror, which can hang for minutes on the large ROCm/HIP packages; on a stalled download it now regenerates apt's sources at the next mirror in the list (archive.ubuntu.com, then azure.archive.ubuntu.com) and refreshes that mirror's indices before retrying, so the download continues from a host that answers. The sources-swap passed `apt -o Dir::Etc::sourceparts=…` glued to its value, which real apt treats as an unknown option and silently ignores, so apt kept reading the runner's real `sources.list.d` and the mirror switch did not take; each `-o` is now a standalone option followed by its own `key=value`, and the read-only `sourceparts-` default form is dropped. The final install ran against the runner's default sources even after a mirror switch, so with the switched mirror's lists gone apt reported "Unable to locate package"; it now installs against the same mirror the successful download used. The self-test asserts the exact `-o` argv, the final install's mirror, that the cleanup trap removes only the script's own temp dir, that with `CI_APT_CONF_DIR` unset the config is written to the real `/etc/apt`, and that the retry switches mirror and reverts to giving up without the change. CI only.
- **A compatibility-tool mapping committed after a session's launch is no longer treated as part of its launch table (#1555).** The per-game mapping stamped `updated_at` with `now()`, the time its transaction started, so a mapping transaction that waited behind the mapping lock while a Steam session launched could commit after it carrying a time before the session's start; a quick switch into that game was then admitted without the mapping. Mappings now carry a revision assigned in commit order under that lock, the launch records the highest revision it read, and the swap guard compares revisions; a mapping committed after the launch is refused and the game is launched on its own. Sessions already running at upgrade have no mapping watermark, so a quick switch into a game with a GE mapping is refused for them and the game launches on its own instead (fails safe).
- **The nightly toolchain refresh rechecks the tag it decided to build, not one re-derived from a base that may have moved (#1092).** Its pre-build recheck hashed `quasar-base:latest`'s current digest, so a base rebuilt between the `check` job and the build made it look at the new base's tag while the build still published the tag and base the check job recorded — and it could rebuild a tag an Images run had already published meanwhile. The recheck now hashes the base digest the check job recorded, with a test that pins that (and that an unreadable live base cannot change the answer).
- **A resume's WebTransport retry budget is a wall-clock deadline of about 15 seconds, and a session that ended while the agent was away is told so (#1490).** The resume retried the contract's retryable `503 agent_not_connected` over five backoff delays ("about 15 s"), but each attempt could also wait the server's 5 s agent-ack timeout, keeping the loader for about 45 s against a connected-but-silent agent. The budget is now a deadline an attempt's own wait spends like a delay, and each delay is clamped to the time left, so the fallback lands at about 15 s instead of ~45 s; when the budget is spent the page re-reads the session before claiming a transport fallback, so a session that ended meanwhile is reported as already ended rather than as an unreachable stream; the 503-then-409, 503-then-404 and unmount-mid-retry orders and a 201 with no WebTransport coordinates are pinned by tests.
- **ABR no longer writes the encoder after a transport replacement put the launch point back (#1489).** The owner check and the encoder write are one critical section, so an in-flight observe→retarget cannot land on an encoder a takeover reset.
- **Audio sidecar readiness waits for the session's devices, not only its socket (#479).** With PipeWire, `pipewire-pulse` binds the socket before `pulse.cmd` creates `quasar_output` / `quasar_mic` / `quasar_mic_src`, and a stream naming a device only completes once WirePlumber links it. Readiness is now the socket AND all three devices, read back with `pactl` within the same 2 s silent-audio budget, so a sidecar whose devices never appear falls into silent audio instead of leaving `pulsesrc` / `pulsesink` blocked in `prepare`, and the host probe applies the same check. Listed devices do not prove WirePlumber linked them.
- **Quick-switch no longer lets the old game's sound leak through the swap.** The sound is held the instant the swap starts (before the switching screen is up) and stays held through the error and timeout screens that cover the stream, so it releases only once that screen is gone (Refs #768).
- **A bench-mode texture frame is measured in the window it was submitted, and a map that never settles no longer holds the readback chain (#1454).** `onTexture` stamped a frame at its submit but measured it when the GPU readback resolved, so a slow map could count it in the next 1 s window and its submit time would fall outside that window's bounds; `tick()` now waits for in-flight readbacks to settle (bounded by `READBACK_SETTLE_MS`, so a device whose maps never settle cannot stop the windows) before closing the window, and waits until the chain stops changing (not just one snapshot), without closing a window a `stop()` already closed during that wait. Each readback now bounds its own map wait by `READBACK_SETTLE_MS`, so a device whose maps never settle no longer holds its in-flight slot and the `readTail` link forever — the frame counts as `no_image`, releases the slot, and later frames are measured instead of vanishing into silence.
- **Audio code comments describe the send path as it is since #1441 (#1479).** Comment only; no behaviour change.
- **A register preparation slower than its 60 s TTL is no longer born stale (#1558).** The agent's preparation age was stamped when the preparation started, so a slow container runtime could spend longer than the TTL preparing and the next attempt would repeat every probe instead of reusing it. The preparation is now stamped when it finishes; a reused preparation keeps its own age, so reuse cannot stretch the TTL.
- **The own-machine 409 tells the operator to apply the NEXT platform update (#1521).** Fleet ▸ Releases only offers Apply when a newer release exists, so an install already on the latest release was told to apply "the platform update" with nothing to apply; the message now says "the next platform update". The register-prep reuse test also pins that a second attempt reused the first attempt's preparation, so a broken reuse cannot pass it (test-only).
- **A throttled or failed GHCR anonymous token request is no longer read as "not published" (#1556).** The registry check keeps that request's own error (429 or 5xx) and returns it when the unauthenticated manifest read that follows is denied too, so the preview check fails and retries instead of reporting the tag as absent.
- **The platform apply suite's setup truncate no longer races a live apply attempt (#1329).** `TestDeveloperApplyRefusals` accepted a developer apply, which left the apply runner driving an attempt against the same database, and then built a second harness whose `TRUNCATE ... CASCADE` raced those writes into a 40P01 deadlock under load; the test now stops the runner and fails if anything is still driving before the truncate. Test-only.
- **The cleanup-duplicate recovery test no longer fails when the journal request arrives late (#1354).** It read the fake journal queue as if only the test itself asked for a journal, but the first cleanup's own dispatch goroutine can ask for one under the same completed-scan gate once the scheduler lets it see the scan recorded complete; on a loaded machine that second request overflowed the fake's one-request queue and panicked the run. The test now parks that goroutine inside the fake's reconcile send, records the scan's completion while it cannot yet observe it, and reads the resulting journal request explicitly, keeping the "no journal before the fresh scan" check strict. Test-only.
- **The WebTransport hello test presents each frame before feeding the next (#1531).** The display cushion holds a frame behind a timer, so two frames due under one late timer made the playout show the newer and drop the older — 2 of 3 presented on a loaded machine; each frame is now fed and presented before the next, and the frames, chunks and timestamps are asserted as before. Test-only.
- **The warm-Steam claim test no longer reads the parked session's own `effective_media` report as a second one for the adopter (#1549).** The adopter's window starts at its own `starting`, so a pump that stops on `running` and leaves the paired report in the event channel cannot land it behind the adoption boundary; the CI flake under load is a deterministic pass now. Test-only.
- **A WebTransport client displaced while its `hello_ack` write stalled no longer turns the new client's FEC telemetry off (#1554).** The displaced connection's attach published after the new connection's, and its teardown then cleared it, so `wt_fec_overhead_pct` and `wt_fec_kbps` read absent while the new client's repairs continued. A connection publishes its attach only while it is still the session's current one; the stalled-ack order is now covered by a test that fails without the check. Telemetry only; repair itself was unaffected.
- **A WebTransport client displaced between the FEC attach's check and its publish no longer overwrites the successor's telemetry (#1569).** The check and the publish are now one step under the lock that replaces a session's client, so a successor's takeover that lands between them can no longer let the displaced client's attach publish last and turn the successor's `wt_fec_overhead_pct` / `wt_fec_kbps` off. Telemetry only; repair itself was unaffected.
- **The PyroWave CPU path's hand-off bounds are covered by tests (#1229).** A download whose copy outlasts the hand-off switches PyroWave off, and a slow encoder alone does not: the copy is handed on at the download's src pad, ahead of the encoder. The tests use a device-less download stand-in, so they run without a GPU. Test-only.
- **A mouse button pressed on the picture is released over the HUD (#1464).** The release lands on the HUD overlay, not the video, so it used to be dropped and the host kept the button down until capture ended; a button this capture pressed now lifts wherever the pointer comes up, while a HUD-only click still sends nothing.
- **The session view keeps adopting the session's render and interface sizes until this tab changes them (#1491).** A tab that loaded in the ~1 s window where a stale pre-PATCH metrics sample had overwritten the newer value latched the stale one for good; adoption now runs on every poll, so the next sample corrects it, while a change this tab ACKs ends adoption permanently — a delayed poll sampled before that PATCH can no longer overwrite the UI, the stored ack or the cursor scaling. Reported values go through the display patch contract's own bounds.
- **A WebTransport close that races a `hello_ack` on a dead datagram reader is reported as that close's refusal (#1478).** The accept check could not see the session's own close once the reader had died, so a takeover (4410) or a session end (4404) resolving in the same instant as the `hello_ack` degraded to `internal`; it now reads the close that already settled and reports `taken_over` / `session_ended`. The fallback cause's 200-unit cap also no longer ends on half of a surrogate pair (`😀` in a device name), which the HUD showed as a replacement character.
- **Flaky test: a swap back into a sharing desktop read the session detail before the rejected swap wrote it.** The test now waits for that last write.
- **Hot Loading no longer parks Steam on a GPU a WebTransport launch cannot adopt (#1224).** On a host with mixed GPUs (for example one PyroWave-capable and one not), the library-open warm is now placed on a GPU where the launch plans WebRTC, instead of any GPU; when every GPU would plan WebTransport it still parks nothing. A host where every GPU plans WebRTC places the warm as before.
- **Fleet ▸ Hosts holds "Remove host" until the control plane has identified its own machine, and the removal hint uses the services banner's wording (#1499).** Before that identity read returns the row cannot tell a removable host from the control plane's own machine, so a click could land on the host page with no dialog or on the own machine's page instead of its still-connected dialog; the item is now disabled, with a reason, until the read settles. For an owned host whose recovery actor went silent, the hint now says "has not answered", like the banner above it, and "has not reported" only while the actor never answered.
- **Flaky test: the WebTransport admission-cap test bursts a cap of 4 instead of the production 64 (#1496 flake).** Every raw peer completes a QUIC handshake, and on a loaded runner 200 of them outlasted the five-second hello deadline and freed a slot for the next connection; a burst this small fits inside one deadline, while the assertions still prove silent peers hold a slot until the deadline and never pass the cap, and the documented 64 stays pinned by its own assertion. It failed 48 of 50 runs under CPU load before, 0 of 50 after.
- **Bench present metrics are read from the frame callback's metadata, not the page's callback cadence (#552).** The present-cadence keys take intervals from RVFC `expectedDisplayTime` (else `presentationTime`) and count presented frames from `presentedFrames` deltas, so a callback the UA coalesced over several presentations counts every presented frame and contributes one per-frame interval rather than one long frame, and a page change with no effect on the stream no longer moves them; the `requestAnimationFrame` fallback keeps callback-cadence samples and labels them. Stored present series from earlier runs are not comparable: `docs/testing-bench-mode.md` records the cut-over and the re-baseline.

### Internal
- **Two node-agent tests pin the codec-advertisement reconnect follow-ups (#309).** The first asserts `begin_connection` keeps the agent's current runtime settings, so a reconnect re-advertises the codecs the live stack proved instead of dropping back to the Openh264 baseline; the second drives a codec probe through the real scheduler to the advertised set and pins the scheduler running on exactly the inputs the manager notified. A test-only change: the advertisement behaviour is unchanged, and each test fails if its invariant is broken.

## 0.6.1 — 2026-11-18

### Upgrading
- **This release changes the database (migration 0117), so there is no going back below it.** Once applied, an older control plane will not start. For Quasar's own database the way back is a restore of the dump the update takes first (`docs/upgrading.md`, "The one-way migration rule"); on your own database, back up first. Fleet ▸ Releases ▸ Update Quasar waits for live sessions to end before it replaces the control plane (or tick "Update now" to end them), and automatic updates never install a release that changes the database. The migration only marks apps that run on a managed image declaring direct display, which an earlier migration missed; it changes nothing an operator set.
- **It worked when** Fleet ▸ Releases shows this release everywhere and the run ends `succeeded`.

### Added
- **The session's FEC repair work is measured, on both ends (#1302, amendment 85).** On a WebTransport session that is sent forward error correction, the host's metrics now carry the repair it sent as a share of the video (`wt_fec_overhead_pct`, in percent) and as a rate (`wt_fec_kbps`); the browser posts how many video fragments FEC rebuilt (`wt_fec_repaired`, a running total for the page, so a reconnect adds to it rather than resetting it). A rebuilt fragment is never asked for again, so `packets_lost` on that transport is the loss FEC did not heal and the two together are what the path lost — which is what the congestion classifier and the bench need to tell a clean link from a lossy one FEC is covering. The keys are present only while FEC is negotiated (0 for a window that sent or rebuilt nothing) and absent otherwise, never zero on a session without FEC.
- **A session's live packet-size steps are in its trace, not only its log (#1152, amendment 81).** When the agent shrinks its video packets because the client's path drops the full-size ones, it now records a `transport.rtp_mtu_shrunk` event with the size before and after and the loss counts that decided it, alongside the existing log line. The events are on the droppable diagnostics lane, so a missing one means nothing on its own; a step whose event was dropped shows as the next step's `from` not being the previous step's `to`.
- **A second tab, a reload or a takeover starts from the session's real render size and interface size (#996).** The session resource now reports the render resolution (the size the app draws at inside the compositor) and the interface size in use, alongside the streamed size it already reported, so a client that did not make the change — another tab, another device, a page reload — no longer assumes the launch size. The reported values follow the session: a tab opened, reloaded or taken over afterwards starts from the size another tab set (open tabs keep their own, #1491), and a render size that is the session default keeps following the stream. Absent means the control plane does not know it yet, never that the size is the launch size. The control plane learns them from the display change's own reply or from the host's next telemetry sample.
- **The admin app API now says what home a launch of an app really gets (#1201).** Every admin app shape carries `effective_managed_home` and `effective_home_container_path`: the app's own setting merged with its runtime preset's, computed the way the launch path computes it — including a derived tile, which follows its parent's values and preset. The stored `managed_home` / `home_container_path` keep their meaning, the public app shape is unchanged, and both fields are ignored on write.
- **The platform release API says when a release was held back (#1211).** When the only releases the configured channel knows about are older than the installed control plane's database schema — so installing one would run the database backwards — the empty `available` list now carries `held_back`: that release's channel and schema version, and that this is why. It is an explanation only, never an offer: nothing can be applied from it, and it is `null` whenever a list was offered or nothing was found. A preview release whose commits are all already in the installed control plane now counts `0` new commits rather than all of them.

### Changed
- **The compositor is rebuilt on the current upstream gst-wayland-display (#1081).** Quasar's compositor features are carried on top of upstream's latest release line, which brings its own fixes: bounded waits so a session stop never hangs on a frame, a clean failure when the compositor cannot start, HDR rework, input fixes and a newer Smithay. The Vulkan encoders now share one submit lock per GPU queue instead of one for the whole process. Streaming should look the same; this needs its hardware check before it ships (#1083). The HEVC encode-ring override is now `QUASAR_VULKAN_RING`, so an owned install can set it with the recovery actor; `WOLF_VULKAN_RING` still works.
- **Two launch-helper tests no longer read a dropped connection as a lost one (#1110).** They waited for the helper's replacement connection only once and failed on a loaded machine when that connection was not there yet; they now wait for it the way the helper's own loop does, and still fail at the deadline if it never comes.
- **A game is no longer offered 960x540 and 640x360 as screen modes (#1418).** The two sizes exist so a slow link can step the stream down, and they were also advertised to the app as display modes on every 16:9 session, so a game that starts at the smallest mode it is offered starts at 360p. The stream still steps down to them; the smallest mode a 16:9 game now sees is 1280x720 (or the size the session launched at, if that is smaller).
- **A test now fails if the release-webhook host check is left unwired (#156).** The save-time refusal reaches the settings route through one line at startup, and deleting that line used to leave every test green; no change for operators.
- **CI checkouts no longer leave the job token in the workspace (#877).** Every workflow checkout now sets `persist-credentials: false` (the one release-gate step that fetches afterwards keeps it), and a CI check fails a new checkout that does not.
- **The e2e compare test now pins the decode-support read (#1410).** A client that reports a codec named like something every object has (`constructor`) is read as absent on the other side, never as an inherited value; the test fails if the guard is removed.
- **A test now covers a preset gained in the same image update (#583).** The provider app that the update re-links onto a preset materialized by that same update gains `direct_display` without a second pass; it fails if the stamp runs before the re-link. Test-only.

### Fixed
- **A WebTransport takeover no longer leaves the old peer's low ABR setpoint published (#1462).** When a new client takes a session, the agent returns the encoder to its launch bitrate but had kept reporting whatever setpoint the displaced loop had last published. With no ABR feedback from the new client, the control plane judged that stale (possibly floor-pinned) setpoint and could end a healthy stream. The agent now publishes the launch setpoint at the same moment it writes the launch bitrate.
- **A source comment named a lab machine instead of its role.** Comment only; no behaviour change.
- **`make test-db` no longer times out in a suite's setup when the machine's disk is busy (#1121).** Each suite resets its tables with a `TRUNCATE ... CASCADE` across about 80 tables; with the throwaway Postgres fsyncing every one of them that took about 300 ms on an idle machine and past the suite's 10 s limit when other builds shared the disk. The throwaway Postgres now runs without durability, as CI's already does (about 50 ms per truncate). Tooling only.
- **The test suite no longer leaves fake timers on for a later test, and the DX self-tests no longer die on an empty background-pid array under `set -u` on bash older than 4.4 (#1411).** Test and tooling only.
- **A control plane that is down no longer makes every reconnect wait on a slow container runtime again (#192).** The agent re-checks its recorded images and its install facts before each connection attempt; an attempt that fails to connect now leaves that result for the next one, for a minute, instead of asking the runtime again. Any attempt that does connect clears it, so the reconnect after a registration still notices an image removed behind the agent's back.
- **A reused register preparation now sends the host's current image records (#192).** An image operation that finished while the agent was disconnected used to be registered with the state it had when the dial failed, until the attach flush corrected it; the next attempt now reads the current records, skipping the runtime reconcile it would repeat.
- **Four more agent threads are named inside the kernel's 15 bytes (#573).** The warm-up, provisioning-heartbeat, console-input-learning and relative-mouse-flush threads were cut short in a crash report; one test now checks every thread name the agent sets, and another that the crash handler really installs its signal mask.
- **A console's default app now gets `direct_display` whenever its image declares it, not only when the image moves (#583).** The catalog sync stamps every app on a managed preset whose installed image declares the key, so an app linked back to the managed preset is no longer left out; an app that sets its own image is never stamped; each rewrite leaves one log line with the number of apps (migration 0117 catches up existing installs). When the default app cannot run direct, the console readiness check now says to update the app's image if the picker is empty.
- **Two controllers no longer fight over one host pad (#1428, amendment 80).** The browser now numbers the controllers it sends 0 to 3 in the order they connect, and keeps the numbers dense: when one disconnects it sends that controller a neutral state and moves every controller above it down a number, so a lone controller is always 0 whatever slot the browser gave it. The host presents one virtual pad, number 0, so a second controller's state is now dropped (logged once per number per session) instead of being merged into the first's.
- **The fake-transport takeover test accepts openh264 repeating the keyframe's PTS on the second access unit (#1520).** It failed once in CI when the second unit carried the keyframe's PTS rather than no PTS at all; the strict rise is still held from the third unit on, and the check is unit-tested with that exact sequence. Test-only.
- **Warning rows in the session overlay's Detailed stats are amber (#1136).** A codec mismatch, a failed check, a stalled audio buffer and similar warnings were drawn in the same grey as every other row; they now use the warning colour.
- **The Detailed stats in the session overlay no longer scroll sideways on a phone (#1413).** Its four tables now drop to two columns on a narrow screen and one column on a portrait phone.
- **The Images workflow's release gate accepts a checkout with `persist-credentials: false` before `fetch-depth` (#877).** Its self-test only allowed comments between `with:` and `fetch-depth`, so every Images run failed at the gate after the job-token change.
- **A WebTransport session held at the lowest picture size's bitrate is no longer ended while its link carries it (#1434, amendment 79).** The control plane ends a session whose bitrate has been at or under its floor for 3 minutes. At the lowest size the bitrate sits exactly on that floor and cannot go lower, so a floor-pinned session was ended even when the link carried more than the floor. The agent now reports the rate its reports say the link carries, beside the bitrate (`abr_link_rate_kbps` in `session_metrics`), and the 3 minutes are counted on that rate, which is above the floor whenever the link carries more. A link that really cannot carry the floor ends the session as before. Readable in the session's metrics; an agent from an earlier release reports none and is judged as before.
- **The PyroWave step-down test no longer fails on a loaded machine (#1440).** `pyrowave_feedback_under_the_floor_for_1_s_steps_down_for_congestion` counted a feedback the client had written just before reading the step-down's answer as PyroWave feeding the ABR; it now counts only what is fed while PyroWave is still the client's codec. It failed 8 of 60 runs under CPU load before, 0 of 100 after. Test-only.
- **A host whose agent is gone can be forgotten from the console, whatever its status reads (#634).** After a control-plane restart a host whose agent never came back stays `draining`, and the Hosts tab only offered the delete for `offline`; it now offers it once the host's heartbeats have stopped. The dialog says the host's GPU records and session history are deleted and that each managed home claim then needs releasing by hand in Storage.
- **A failed image catalog sync no longer points an admin at a control that does not exist (#999).** The error says the catalog ref is admin-editable, but no API route or console control sets it. It now names the documented statement that moves it, alongside the deploy-time repo and path variables, and it tells the ref it fetched (a commit, when a branch is configured) apart from the configured one.
- **Forget and Remove host refuse a host they cannot tell apart from the control plane's own machine (#1395).** An identity the configuration cannot produce — a role with no node name — and an install whose recovery actor owns its machine but whose configuration names no machine shape (an older or hand-edited configuration) used to read as "not the control plane's machine", so the row of its own agent could be forgotten or removed. Both refusals now fail closed with `409 host_not_removable`. A correctly shaped combined host, a control-only machine and a control plane with no agent of its own behave exactly as before.
- **Refusing to forget or remove the control plane's own host now says what is true (#1395).** The 409 told you to set `QUASAR_MACHINE_ROLE` and `QUASAR_MACHINE_NODE_NAME` and retry, which the recovery actor writes and an operator never sets, and which cannot help on the machine's own host. It now says to take that machine apart with its uninstall command, and, when the control plane never recorded which machine it runs on, to apply the platform update from Admin › Fleet › Releases › Apply so its recovery actor re-creates the control plane with a recipe that names its machine.
- **A release webhook outside `QUASAR_PLATFORM_WEBHOOK_HOSTS` is refused when you save it (#156).** Saving a URL whose host the control plane's own allowlist excludes used to succeed and only fail at Send test or the next weekly check. The settings save now answers `400 validation_failed` and says why; delivery is unchanged.
- **A `make` knob holding a make function is refused instead of run (#1296).** Make expanded a knob's command-line value itself before any recipe ran, so `make help 'DIR=$(shell cmd)'` ran `cmd`. Any command-line value holding `$(` or `${` now stops make with one error naming the knob; ordinary values are unchanged. Matters only where a wrapper builds the `make` line from a value it did not write.
- **The agent's crash report is steadier and its thread names are readable (#573).** While a crash report is written every signal but the reported ones is now held back, so an unrelated handler can no longer run on the report's small stack and cut it short; a call the report repeats after an interruption is now repeated a bounded number of times; and the console hotplug and console access threads, whose names the kernel cut to the same 15 bytes, now have distinct short ones (`qsr-con-hotplug`, `qsr-con-access`).
- **The image contract's unresolved-libraries check no longer passes when `ldd` cannot run (#1000).** `agent_no_unresolved` read a missing or failing `ldd` as "nothing unresolved"; it now fails, like the DT_NEEDED check beside it, and `deploy/test-validate-image-refs.sh` covers it.
- **Two rare races when a WebTransport client re-takes a session's encoder are closed.** A WebRTC viewer that had just started could lose its adaptive bitrate for the rest of the session, and a session ending in that same instant could keep the encoder (and its GPU memory) allocated.
- **A host held by a restart attempt that never proved itself can now be released (#968).** When an agent's journal said a restart had been applied but the host's verified snapshot for that configuration was missing, the replay kept an idle-apply hold that nothing could lift: the recovery release refused it, uncordon refused it, and the host stayed draining until a database edit. That hold is now the ordinary recovery hold, so Fleet ▸ Hosts ▸ Idle apply offers *Release recovery hold* on the applied attempt too and ends it at once (`POST /v1/admin/hosts/{id}/idle-apply/{attempt_id}/release-recovery`): the audit row is written in the same transaction as the release, nothing is sent to the agent, and the attempt stays applied with its setting group unchanged. A later journal that does carry the proof still releases it, exactly as before.
- **A ladder override saved before the typed host-policy upgrade is offered again (#1444).** Such an override was carried into the typed policy with no pending change behind it, so the host never received it and played with the control plane's defaults — turning the resolution rung on against the operator's choice. Confirming the host's policy now offers every such saved choice (the admin settings screen saving the value again also fixed it, and still does).
- **A WebTransport client that takes a session over from a WebRTC peer starts it at the full launch quality.** The displaced peer's ABR loop had kept the encoder until the new client's first rate feedback, so a client that sends none (the transport allows it) streamed at whatever point the old peer's link had fallen to — and if that peer's connection had already failed, nothing ever moved the encoder back. The takeover now puts the encoder back at its launch point and lets go of it.
- **Remove host from the Fleet row menu always lands somewhere that explains itself (#1240).** An owned host whose recovery actor is not answering, or on a machine with another owner's container in the way, was sent to its page's Remove dialog by a looser rule than the one the page opens it on — so nothing opened and nothing said why. The menu and the page now use the same rule, and the page says why removal is not on offer where the button would be.
- **Two PyroWave tests no longer count held frames with a subtraction that reads 0 on a loaded machine (#1269).** `one_frame_at_most_is_held_behind_a_slow_download` and `one_frame_at_most_is_held_behind_a_slow_encoder` now count the frames PyroWave holds at once by frame, the way the product's own gate does, instead of subtracting one probe's total from another's; they failed under CPU load before (1 of 40 runs), and not in 100 runs after.
- **A launch on a browser with no WebGPU adapter starts on WebRTC instead of falling back on every launch (#1424).** WebTransport's picture is drawn with WebGPU, so a browser that has WebTransport and WebCodecs but no usable adapter was planned onto WebTransport and fell back to WebRTC seconds after every launch. The stream plan now checks the device's WebGPU as its fourth device check, after the codec and Opus checks, and the session records `transport_reason: device_no_webgpu`; a browser whose only adapter is a software one counts as having none. An earlier failing check keeps its own reason.
- **Reloading a live WebTransport session keeps it on WebTransport (#1415).** A reload, a bookmark or the library's Resume used to reconnect the session over WebRTC and say nothing about the switch, which also dropped an Ultra-low latency (PyroWave) session to its standard codec for the rest of its life. The resume now asks for the session's own WebTransport token and reconnects on the transport the session was planned on, carrying its PyroWave choice. A host agent that is briefly away is retried for about 15 seconds before anything else happens, so a five-second ack delay no longer costs the transport; when the session's transport really is no longer WebTransport, or the agent never comes back, the session carries on over WebRTC, says so, and records the fallback like any other, so a reload after that goes straight to WebRTC.
- **A WebTransport session whose encoder is rebuilt for another codec or profile keeps its client (#1197).** The rebuild no longer ends the session's WebTransport registration: the old tap's client reconnects onto the new encoder, and a `hello` that arrives before it is ready waits instead of being refused for good.
- **The API reference now says that the single-row admin routes answer in an envelope (#1293).** `GET /v1/hosts/{id}`, the host drain and uncordon answers and `PATCH /v1/users/{id}` return `{"host": {...}}` / `{"user": {...}}` and always have; the published schema declared a bare object, so a client written from it found nothing at the top level, and the web client's generated types now match. A new control-plane test fails if a single-row response and the schema disagree again.
- **A WebTransport session wins its bitrate back in seconds, not a minute, after an outage (#1417).** Feedback silence of about ten seconds decays the agent's estimate of what the link carries down to its floor, and it then climbed back at 8 % a second, so a 20 Mbit/s session needed close to a minute of busy content to get its bitrate back. The estimate now grows back toward the rate the link carried before the outage at 2 × a second, and stops there when the link's own delay or loss says it no longer carries that rate. The memory of the old rate expires 20 seconds after the outage, so a still screen afterwards leaves no stale target for busy content to race toward. The picture size a slow link stepped down is a separate ladder and returns on its own timer.
- **Session audio no longer opens with one stale packet ahead of a gap (#1441).** When a client took longer than about 200 ms to connect, the host sent one audio packet captured at the start and then jumped a second or more ahead, which a receiver had to treat as a burst of loss. The host now sends no audio until the client has connected, so the first packet it sends begins the continuous stream.
- **Ultra-low latency (PyroWave) now skips frames instead of falling behind on a GPU that cannot keep up (#1416).** The client holds at most two decodes in flight and keeps only the newest frame that arrived meanwhile, so a slow GPU drops frames rather than growing a queue of work that would show ever-older pictures; a GPU that keeps up decodes every frame as before.
- **On a slow link, WebTransport no longer gives up on the picture before the link can deliver it (#1445).** The check for a stream that sends frames but shows no picture now waits as long as the keyframe wait does while frames keep arriving — 5 s plus four of the link's round trips, at most 30 s — instead of a fixed 5 s, and the fallback row names the check that ended the view (`no_picture`, with the round trip and the limit it used).
- **A browser with no WebTransport datagram API now falls back to WebRTC with a reason (#1412).** Some iOS builds ship WebTransport without `datagrams` at all (a WebKit bug), and a launch there was refused as an internal error with nothing the player could read. The connection is now refused as `connect_failed` with a plain cause, and the browser's capability record keeps reporting it as having no datagrams, so a launch is planned onto WebRTC from the start.
- **Input comes back by itself when a phone or tablet returns to the session page (#1414).** Hiding the page — switching apps, locking the screen — still releases everything the host holds, as before. On a device whose capture needs no Pointer Lock, the page now takes input back the moment it is visible again, so the next tap plays the game instead of opening the session menu. Where the session uses Pointer Lock the browser requires a tap to give it back, so input stays released until one, as it was before.
- **The session overlay's *Sharpen an upscaled picture* switch now says why it is inert on a WebRTC session (#1409).** The sharpen pass is drawn by the WebGPU presenter, which only WebTransport uses, so the switch stays visible but disabled on any other transport, with the reason under it; the stored value the device's next WebTransport session will use is still readable there.
- **A mouse button held when input capture ends no longer stays down on the host (#1406).** Without Pointer Lock — a tablet with a trackpad, or a browser that refused the lock — a button held on the picture stayed pressed on the host after Esc, alt-tab or the page being hidden, until the player clicked again. Ending capture now lifts every held button, exactly as it already did for held keys and controller buttons.
- **A quick switch into a Steam game whose compatibility-tool mapping was added or re-saved after the session started is refused, instead of running the game on Steam's own choice (#1427).** A session carries the tool table it mounted when it launched, and a mapping written or re-saved since then is not in it, even when its tool is mounted for another game. The refusal says to launch the game on its own, which reads the mapping and carries it.
- **A launch the player cancels within a moment of starting no longer ends `failed` with "agent rejected start: no assignment".** The control plane stops short of sending the start once the session is stopping, and a command the agent refuses while that stop is in flight — the assignment or the start — ends the session as the stop it was: no error message, no `failed` state, no failure audit. A launch abandoned that way also ends as the stop on a node agent too old to report the stop; the control plane ends it itself. The node agent now says why it refused an assignment, and says so when a stop drops an assignment that had not started (#1451).
- **Bench mode (`?bench=1`) now measures a PyroWave session (#1344).** The marker is read off the decoded picture on the GPU, only its corner of the frame and without holding up the frame, so glass-to-glass, the marker counts and input-to-photon exist for PyroWave as for the other codecs. A browser that cannot read the picture back counts its frames as `no_image` instead of reporting none.
- **The end-to-end suite's browser no longer stops at Chrome's "Allow access to other devices on your network" prompt.** Each scenario's fresh browser context is granted local network access, so a WebTransport stream no longer stalls into a WebRTC fallback while the prompt waits. A Chrome without that permission runs as before.
- **`make e2e-run WEB_DIST=<dir>` no longer fails sign-in from the second scenario on.** The runner cleared the stored sign-in on an app page, where a build served from memory booted fast enough to restore it; it now clears it on `/health`, where the app never runs.
- Bench mode no longer reads the video's pixels on every frame while no marker is located (only on the four-a-second search), which cost WebRTC presentations on an app with no marker; `__qBench.stats()` now reports `skipped_reads`, `missed_presentations` and the callback's own time. A bench-mode page also no longer posts a client-health class, so a bench hold cannot make its user ineligible for the next launch (Refs #1304).
- **`make validate` journeys no longer stall on Chrome's local-network prompt (#1456).** The journeys runner now grants `local-network-access` to the browser context it opens, as the end-to-end suite already does, so a session page that reaches a LAN media address is not left waiting on a per-site question.
- **The bench submit script no longer trusts the files in a run directory (#1407).** A `conditions.json`, caps or verdict file with an over-long value, control or bidi characters, odd keys or deep nesting, or a suite or scenario name that is not a plain identifier, is now refused instead of being sent to the bench. Scenario names made by `bench-run` and `bench-suite` now include the app, so two apps on one profile no longer share one.
- **A throttled image registry no longer reads as "not published" (#886).** When the registry's token endpoint answered 429, 408 or 400, the preview check treated the image as unpublished and stayed green. Now only a refusal (401, 403, 404) reads as denied; anything else fails the lookup.
- **The client pack can no longer ship an untracked or ignored file under a clean version (#1408).** `make e2e-pack` now refuses unless git lists every file it packs — the launchers and the lockfile included — and refuses too when git cannot answer, instead of skipping the check. The sign-in strip in the pack runner is also pinned by a test.

## 0.6.0 — 2026-11-15

### Upgrading
- **This release changes the database (migrations 0111 and 0113 to 0116), so there is no going back below it.** Once applied, an older control plane will not start. For Quasar's own database the way back is a restore of the dump the update takes first (`docs/upgrading.md`, "The one-way migration rule"); on your own database, back up first. Fleet ▸ Releases ▸ Update Quasar waits for live sessions to end before it replaces the control plane (or tick "Update now" to end them), and automatic updates never install a release that changes the database. No session changes transport on upgrade: every launch profile that was on WebRTC now follows the new Default transport, which is WebRTC.
- **The node agent now listens on UDP port 4433 on its host (`QUASAR_WT_PORT`; `0` turns the listener off).** Nothing connects to it until an admin turns WebTransport on for a launch profile. A firewall that blocks UDP 4433 between the browser and the host makes a WebTransport launch fall back to WebRTC after about 10 seconds. If the port cannot be opened, the agent logs it and streams over WebRTC only.
- **Compatibility tools need a new bind mount for the node agent.** An owned install gets it with the update (node-agent recipe revision 5). A Compose install needs this release's `deploy/docker-compose.yml`, which binds `QUASAR_COMPAT_TOOLS_ROOT` (default `/var/lib/quasar/compat-tools`). Without it the agent offers no compatibility tools and everything else works as before. Choosing a Proton build also needs the Steam image that carries the matching launch wrapper: in Library ▸ Images, Sync catalog, then update Steam.
- **Hot Loading's new stream-settings takeover needs both the control plane and the node agent from this release** (agent capability `adopt_restream_v1`). With an older agent, Hot Loading behaves as before.
- **It worked when** Fleet ▸ Releases shows this release everywhere and the run ends `succeeded`.

### Added
- **WebTransport: a second way to stream, experimental and off by default (#1024).** A browser can receive the stream over WebTransport (QUIC, straight to the host's node agent) instead of WebRTC. Video is decoded with WebCodecs and drawn with WebGPU. Game audio, the microphone, keyboard, mouse, gamepad and touch work as on WebRTC, and H.264, HEVC and AV1 are all carried. To turn it on, set a launch profile's Transport (Streaming ▸ Launch profiles ▸ Delivery) to **WebTransport (experimental)**, or set **Default transport** (beside Default profile) to WebTransport for every profile on **Use instance default**, which is what new and upgraded profiles get; out of the box it is WebRTC. A launch gets WebTransport only when its profile allows it, the host has a usable endpoint and the browser reports WebTransport, WebCodecs for the session's codec and Opus; otherwise it starts on WebRTC and the session records why (`transport_reason`). It works in Chrome and in Safari on iPhone. On a WebTransport profile, `?transport=webrtc` in the library URL keeps one launch on WebRTC. One client streams a session at a time, whichever transport it uses: the last to connect takes over (at most 6 takeovers per session in 60 s), and a reloaded tab picks its session back up from a keyframe. Fleet ▸ Hosts ▸ a host has a WebTransport card: mode, detected address, port, and the certificate's expiry and fingerprint. The agent's certificate is self-signed and short-lived, renews itself, and the browser is given its hash. To reach a host from the internet, forward UDP 4433 to it, then on the card enter the public URL (`https://<name>:<port>/wt`) and leave **Reached through** on **Port forward (the host's own certificate)**, the default for a new URL (by the API: `PATCH /v1/admin/hosts/{id}/webtransport` with `"certificate": "agent"`). A reverse proxy in front of WebTransport is not supported yet. `QUASAR_WT_PORT` and `QUASAR_WT_UNAUTH_PER_SOURCE` can be set on Compose and owned installs, and the remote-access and ports pages of the docs say what to forward and allow. The stats overlay shows the transport and the same figures as on WebRTC (bitrate, decode time, present cadence, freezes, capture-to-present, round trip). Hot Loading parks stay on WebRTC: a WebTransport launch starts Steam fresh, a WebTransport play does not park Steam when it ends, and the library does not warm Steam for a user whose launch would be WebTransport (#1214). (#1029, #1030, #1031, #1032, #1033, #1035, #1038, #1041, #1042, #1043, #1120, #1161, #1163, #1179, #1193, #1217, #1328, #1403, #1438)
- **A WebTransport session that cannot connect, or loses its stream, carries on over WebRTC by itself (#1036).** The browser gives a silent host 10 seconds, then switches; the launch screen says "Switching to WebRTC…". A stream that is lost (no video for 5 s on a visible tab, keyframes that stop getting through, a decoder that shows nothing, a dropped connection) is reconnected over WebTransport once first; if it is lost again before it has been healthy for 30 s, the session moves to WebRTC for good. A keyframe that stops getting through is waited for as long as the link's delay explains (5 s plus four round trips, at most 30 s), so a slow link is not taken for a dead one. On a link that reorders packets while the picture keeps breaking up, the session moves to WebRTC straight away, without the reconnect, and the fallback row says the path reorders (#1443, amendment 76). A browser that went offline waits up to a minute for the network before it gives up. Picture and sound carry on across the switch, and input capture comes back without a click when the browser allows it. The stats overlay's "WebTransport fallback" row names the cause with the browser's own error, and the session keeps it as `transport_fallback_reason` (`connect_timeout`, `connect_failed`, `auth_failed`, `unsupported_version`, `takeover_rate_limited`, `decoder_unsupported`, `decode_error`, `stream_lost`). A reload of a session that fell back goes straight to WebRTC. A browser whose capability check timed out is asked again within minutes, not left on WebRTC for a day. (#1036, #1250, #1254, #1297, #1300, #1370, #1403, #1426)
- **WebGPU draws the WebTransport picture, and reconstructs a stream smaller than the screen (#1349, #1377).** Fit, Fill, Stretch, Integer and Match cursor work as on WebRTC. When the stream is smaller than the area it is drawn in, the picture is upscaled with a bicubic filter and a sharpen bounded so it draws no halo, easing in from none at 1:1 to the full pass at 1.5× and above. **Sharpen an upscaled picture** in the session overlay's Display pane turns it on (off by default, saved per device). A change of stream size dissolves over 75 ms instead of popping, without adding latency. The pixel-exact 1:1 mode neither sharpens nor dissolves. A browser that cannot build the pass draws the plain way and logs once. The WebRTC `<video>` path is unchanged. Checked on synthetic pictures in a software renderer; its cost on a real GPU is not yet measured, which is why it is opt-in. (#1031, #1034, #1349, #1377)
- **Ultra-low latency (PyroWave), for the local network (#1048).** A codec that compresses each frame on its own on the GPU and is decoded in WebGPU, for a LAN with plenty of bandwidth and a short round trip. It is off by default. A launch profile's Delivery group has **Ultra-low latency (PyroWave)**: Off, Allow (players can pick it) or Prefer when possible (Auto picks it when the device's probe from the last 10 minutes shows a round trip of 5 ms or less and enough bandwidth), and a **Maximum bitrate** in Mb/s (blank sizes it by resolution). Players see it as the fifth entry in the Launch options Codec list, marked "Local network only", or disabled with the reason when the profile, the GPU or the device rules it out. It always runs over WebTransport, so the profile's transport must allow WebTransport, and it needs a browser with WebGPU and a GPU that passed its PyroWave check (readiness shows `media_probe_gpu<N>_pyrowave` when one fails; that check alone does not mark a host "Needs attention"). One PyroWave session per GPU by default. Each frame's size follows the link estimate and never exceeds the profile's target. When the link carries less than half the target for a second, the session switches to its standard codec for the rest of the session, gives the GPU's PyroWave slot back and tells the player why; a dark or still screen is not taken for a slow link. A fallback or a takeover by a WebRTC browser also switches it to the standard codec. On the Vulkan encode path it reads the compositor's frames on the GPU with no copy; other paths convert on the CPU. Lost pieces of a frame are concealed from the previous frame and counted in `packets_lost`. `?codec=pyrowave` in the library URL also picks it. (#1052–#1060, #1104, #1189, #1215, #1216, #1228, #1252, #1254, #1298, #1299, #1340)
- **A WebTransport stream adapts to a slow, lossy or bumpy link.** The agent estimates what the link carries from the browser's reports every 50 ms, the way WebRTC's congestion control does, and in `smooth` mode the bitrate follows that estimate report by report: down to it about 100 ms after the reports show the link short, back up by at most 2.5 % per report, never above it. A delay spike costs one cut of about 15 %, and a quiet scene is not taken for a slow link. On a link slower than the stream's lowest bitrate, the session steps its picture size down to the size the rate fits (down to 640x360) in one step within a few seconds, and comes back to full size about half a minute after the link recovers; a link swinging across a size completes at most one down-and-up cycle per 14 s. These size steps are on for a session started on WebTransport, and stay on if it falls back to WebRTC, unless the host sets `abr_ladder_resolution` itself (an env var, a host override, or a value saved on the admin settings screen; a host that never set it, or cleared it again, gets the steps, #1442) or has `abr_ladder_floor_follows_rung` off; `QUASAR_ABR_LADDER_RESOLUTION=0` or the host setting turns them off, and the agent logs each session's choice (`token="abr-ladder-effective"`). Lost video is asked for again (NACK), and when the browser reports 1 % loss or more the host adds forward error correction, 5 % to 25 % extra data from which a lost piece is rebuilt without a round trip; it goes away about ten seconds after the loss ends, and while it runs the stream can send up to about 15 % over its configured maximum. On a link that reorders packets the browser waits as long as reordered packets are measured to be late (at most 150 ms) before calling one lost. A short display cushion (at most three frame intervals or 50 ms, none on a clean link) absorbs link jitter; the stats overlay's playout buffer shows it. After a network drop of a second or two the video comes back within a fraction of a second of the path returning; an outage of about five seconds or more costs one reconnect. On the lab's NVIDIA host, outages of 1 and 2 s came back with no reconnect and a picture 90 to 140 ms after the path returned (#1432). (#1039, #1040, #1046, #1316, #1317, #1320, #1330, #1333, #1375, #1376, #1437)
- **WebTransport audio rides out a lossy or jittery link (#1346).** The host sends every audio packet twice, one packet apart, so a single lost packet is not heard; audio data roughly doubles (a few hundred kbit/s at most) and is not counted against the video bitrate. The audio buffer widens with the jitter the link shows, by 10 ms more each time it runs dry (at most 60 ms, given back slowly), and a change in the delay is closed by playing up to 2 % slow or fast instead of a gap or a skip. Sound and picture are played together. The host times the microphone through a jitter buffer sized by `QUASAR_MIC_JITTER_MS` (1 to 500 ms). The stats overlay's Detailed table shows the audio buffer against its target (`wt_audio_buffer_ms`, `wt_audio_target_ms`, `wt_audio_underruns`). Under a rate cap in the lab it still dropped out 86 to 154 times a minute (#1433). (#1033, #1346)
- **On-screen controls for touch devices (#1401).** On a phone or tablet with no Pointer Lock, a touch pad can sit over the picture while input is captured: left and right stick, A/B/X/Y, LB/RB, LT/RT (full press), d-pad, Start and Select, sent to the host as one standard gamepad. Several fingers work at once; releasing capture, turning the pad off or hiding the page (switching apps, locking the phone) leaves nothing held on the host. It hides while a real controller is connected, on either transport. **On-screen controls** in the session overlay's Input pane turns it on or off (off by default, saved per device). Touches on the picture between the controls still look, tap and scroll as before. The layout is a first pass using the overlay's existing look; a design pass is still owed.
- **Compatibility tools: choose the Proton each Windows Steam game runs on (#1063).** Library ▸ Compatibility sets the default tool for Windows games (Steam's default, the installed tools, then Valve's Proton builds), adds GE-Proton from a list (the recommended releases and the newest on github.com), shows the install on every host, and removes a tool no game uses after asking. A discovered Steam game's Runtime tab has a Compatibility tool select and a Force checkbox: a mapping applies only where the player chose nothing in Steam, and a forced one replaces their choice. Each host's detail page has a Compatibility tools card (installed, installing, removing or failed and why, and the disk each holds). Enabling a GE-Proton release installs it on every host, one install at a time per host (Fleet ▸ Jobs, Compatibility tools), with at most 8 GE tools enabled. The agent downloads from github.com only, checks the pinned SHA-512 and free disk (size + 4 GiB + a 10 GiB reserve), extracts it itself refusing every unsafe entry, and keeps it read-only under `QUASAR_COMPAT_TOOLS_ROOT`. Through the API an admin can also add any GE-Proton release by tag; it is pinned to the checksum file in that same release, which proves every host installs the same bytes but not that the release was untampered when it was added. Valve's builds need no install. A game mapped to a GE-Proton build is placed only on a host that has it: until one does, its launch answers `503 no_host_available` (`compat_tool_missing`) with a message naming the tool, and a swap into it from a session that started without the tool is refused the same way. A change to a mapping or the default reaches a Hot Loading user's next launch. A tool that a game or the default still uses cannot be disabled (`compat_tool_in_use`); `POST /v1/admin/compat-tools/{id}/force-remove` is the emergency removal and stops the sessions that mount it. Every change is audited, naming the tool. The routes are under `/v1/admin/compat-tools`. **Migrations 0113 and 0114.** (#1066–#1077, #1122, #1160, #1174, #1178, #1183, #1251)
- **Hot Loading now takes over the parked Steam when a launch asks for different stream settings (#1133, amendment 59).** A Steam launch on another profile than the parked session's (a 1080p launch over a 1440p park, a different bitrate or a lower frame rate) adopts the park and moves its stream to the new size, bitrate and frame rate, instead of waiting behind a "Waiting for a slot…" toast and starting Steam cold. Larger sizes or frame rates, a different microphone setting, or a codec the GPU cannot encode still restart Steam, and that answer now carries `reason: steam_restarting`. A codec or H.264-profile change rebuilds the encoder while Steam and the game keep running. Needs the control plane and the node agent from this release.
- **Video packets shrink mid-session when the client's path drops the full-size ones (#1134).** When the client loses packets near the size cap and not the smaller ones, as through a VPN that comes up mid-stream, the agent takes 100 bytes off its RTP packets (1200 to 1100 to 1000, never below 900, never back up) and sends a keyframe, so video comes back within a few seconds. A path that loses packets of every size is left alone. Each step logs `token="rtp-mtu-shrunk"`; `QUASAR_RTP_MTU_SHRINK=0` turns it off. WebRTC only.
- **Audio dropouts are counted on both transports (#1318).** The stats overlay shows them as "audio dropouts"; `audio_concealed_samples` and `audio_concealment_events` are running totals for the page view.

### Changed
- **The control plane judges a session's health against the floor of the picture size being streamed (#1375, amendment 75).** It ends a session whose bitrate has been held at or under its floor for 3 minutes ("at or below the ABR floor for over 3m"); it now uses the floor the agent reports for the current size, and a size step starts the 3-minute clock again, so a session that stepped down to a size the link carries is no longer ended. The message names the bitrate and the floor. An agent from an earlier release reports no floor and is judged as before.
- **The resolution ladder of a 16:9 session goes below 720p: 960x540 and 640x360 (#1397, amendment 70).** A link too slow for the 720p size now steps to a size it carries instead of staying at 720p. The two sizes are legal stream sizes for any 16:9 session launched at 720p or above, and a game's own resolution menu gains them as display modes. The lowest streamed height (`abr_ladder_res_min_height`) now defaults to 360 instead of 720; set it to 720 to keep the old floor. 16:10, 21:9 and 4:3 sessions are unchanged.
- **A reaped session's idle reason no longer names WebRTC (#1190).** `idle: WebRTC transport lost` and `idle: WebRTC transport never established` are now `idle: transport lost` and `idle: transport never established`.
- **The node agent image's Vulkan loader is now 1.4.345, built from source over Fedora's 1.4.341,** which closes the loader race in #267 for every caller (#1104).

### Fixed
- **A Steam launch that its shader download suspended is started again instead of leaving the user in Big Picture (#1314).** When another app's update took priority, Steam suspended the game's shader pre-cache download and then dropped the launch. The launch helper now sees that in Steam's logs and sends the launch again, at most twice, never over a dialog, a running game or a quit. Not yet proved on a real Steam run.
- **A Hot Loading launch onto a park whose Steam is still signing in now reaches the game (#1159).** Steam accepts `-applaunch` while it starts up and drops it. The launch helper now sends the launch again every 5 s (for at most 120 s) until Steam shows it took it, waits while Steam needs you to sign in, and stops on another launch, a quit or the end of the session.
- **Quick switch fixes.** Ending a session while a switch waits for the Steam game now ends it at once, and a stop sent earlier in the switch no longer starts the new app (#1249). A switch from a desktop into a Steam game keeps the switch screen up until the game's window is on screen, starts Steam parked so no Steam window appears, and works when the session started on a non-Steam app, where quitting the game now returns to the Quasar library (#1234, #1241, #1243). After a switch the session page shows the app the server is running (#1230).
- **A desktop that shares the user's Steam library now carries it when it is swapped into or auto-started by the console, not only when it is launched (#1006, amendment 60).** The one-Steam-at-a-time rules apply as for a launch: a live Steam game refuses the swap with `steam_game_running`, and a parked Hot Loading Steam steps aside first, so the swap may answer `409 home_in_use` for a moment. Swapping away from a sharing desktop releases the library once the swap completes, and a swap or auto-start that fails releases what it took.
- **A desktop that shares the Steam library can quick-switch back into a Steam game, or into another sharing app (#1232, amendment 62).** The swap was refused `409 home_in_use` naming the session itself. Another live sharing session still refuses it.
- **On a node agent too old for home cleanup, a quick switch into a desktop that shares the Steam library opens it without the library (#1253).** Such an agent cannot mark the library as in use, so a Steam launch could mount the same Steam data meanwhile. A quick switch into a Steam game also re-checks, as it is admitted, that no Steam session of the user started in between.
- **The app editor says which home path an app really gets (#1016).** For an app on a runtime preset, "Mount path inside container" notes the preset's path when the app has none of its own, and the Steam-library switch is no longer offered on a library-provider desktop app, where it was refused.
- **An owned host that is gone can be removed (#1237).** Remove host on a host that is not connected now offers Forget host, which drops its record, its GPUs and its finished sessions and touches nothing on the machine.
- **Video now plays over VPN, mobile and IPv6 tunnels with a 1280-byte MTU (#1131, #1168).** RTP packets were up to about 1430 bytes, so such a path dropped every full-size video packet: black video with sound. They are now at most 1200 bytes; `QUASAR_RTP_MTU` changes the limit (`900`-`1436`) and can now be set on an owned install with `reconfigure`.
- **A host with many network interfaces no longer floods each session with ICE candidates (#1199).** The agent now skips loopback, link-local addresses and container or VM interfaces (`docker*`, `veth*`, `virbr*`, `vnet*`, Docker's `br-<id>` bridges and similar) unless they carry the default route; `QUASAR_ICE_INTERFACES` chooses the interfaces instead.
- **A WebRTC session now posts `packets_lost`, `frames_dropped` and `freeze_count` as running totals (#1270).** The browser posted each second's count, so the congestion verdict compared the wrong quantity. Samples stored before this change stay per-second; the admin session cards now show the session's total.
- **A verdict, diagnostic bundle or trace read of an ended session now covers that session's own last five minutes (#1319).** With no window given, the read was measured back from now, so a session that ended more than five minutes ago answered `insufficient` with no samples.
- **No admin audit row is dropped for being too long any more (#1183, #1209).** A row over the 4096-byte bound is now written cut down and flagged `details_truncated` instead of being refused, so the operation always has a record of who did it; a NUL byte is replaced and flagged `details_sanitized`.
- **A display change sent with a differently-cased session id no longer loses the stream-size cache (#1100).**

### Security
- **The control plane's Content-Security-Policy lets the page connect to `https:` origins, so the browser can reach the agent's WebTransport endpoint (#1147).** An injected script gains no capability it lacked, because `ws:`/`wss:` already reached any host, and `script-src` is unchanged.
- **The control plane's outbound fetches now refuse every non-public address and ignore `HTTPS_PROXY` / `HTTP_PROXY` (#1107).** The address check also refuses carrier-grade NAT (`100.64.0.0/10`, as overlay VPNs use), NAT64 and DNS64 answers that map to a non-public IPv4 address, 6to4, Teredo, documentation, benchmarking and reserved ranges, and any IPv6 address outside `2000::/3`. Release detection and downloads, the edge registry reads, release-notification webhooks, the image registry and GitHub lookups, the image catalog, SteamGridDB, Steam store lookups and artwork downloads all share one rule and connect direct. **A release-notification webhook to a `100.x` or tailnet receiver is now refused, and a control plane that reaches the internet only through a proxy loses all of these features** (`docs/configuration.md`).
- **An agent can no longer put signaling into another host's session (#1116).** The control plane relays an agent's `signaling` frame to the browser only when the session is placed on the sending host, and drops (and logs, rate-limited) any other.
- **A session's rate limits and in-memory counters no longer reset when its id is spelled in another case (#1100).** They now key on the session's canonical id, so an owner can't multiply a limit by changing the case of the id in the URL.
- **Forget host now refuses the control plane's own machine on the server (#1288, amendment 69).** `DELETE /v1/hosts/{id}` on that host answers `409 host_not_removable`, as Remove host does, instead of relying on the console hiding the button.

### Known limitations
- **WebTransport cannot carry a link that reorders packets.** Chrome discards a packet that arrives after a later one has been acknowledged, so reordered packets are lost before the page sees them. In the lab, a spread of 5 to 10 ms keeps the session on WebTransport but costs picture size, because that loss lowers the bitrate (at 10 ms the picture stays at 640x360 for as long as the link reorders); from about 15 to 20 ms the picture breaks up and the session moves to WebRTC within a few seconds, though on one host a 20 ms spread stayed on WebTransport with freezes. WebRTC carries the same links without breaking up, though under 20 ms of spread it also drops to 640x360 until the link settles (#1330, #1446).
- **Below the lowest picture size's floor a stream cannot hold on.** At 640x360 the bitrate cannot go lower. On a link of about 1 Mbit/s the picture is soft, the sound choppy, and the session is ended after 3 minutes at the floor; on one lab host WebTransport was lost after about 17 s and the session moved to WebRTC, which starts again at its largest size and showed no picture for about a minute and a quarter before it stepped down. Under that size's floor (about 0.6 Mbit/s for 1080p60 H.264) neither transport holds (#1434, #1445).
- **WebTransport audio drops out several times more often under a rate cap that the video handles (#1433).**
- **The upscale and sharpen pass can make a high-refresh stream fall behind (#1449).** On one real client a 1080p stream at 120 fps fell behind with the pass on and recovered with it off, so it ships off by default.
- **WebTransport has no reverse-proxy path yet.** From the internet it needs a UDP port-forward to the host and the host card's public URL left on **Port forward** (see the WebTransport entry under Added).
- **A network outage of about five seconds or more costs a WebTransport session one reconnect,** and a second loss soon after moves it to WebRTC for the rest of the session.
- **Hot Loading does not park Steam for WebTransport sessions (#1214).**

### Internal
- **The protocol pin moves to amendments 54 to 75**, the 0.6 contracts: WebTransport (54, 61, 63, 65 to 68, 73, 74), PyroWave (55, 58, 64, 72), compatibility tools (56, 57, 71), Hot Loading and the shared Steam library (59, 60, 62), Forget host (69), the sub-720p sizes (70) and stream health judged at the current size (75). The generated web types follow. (#1006, #1026, #1035, #1046, #1050, #1059, #1066, #1067, #1133, #1252)
- **Decision records:** ADR 0010 (WebTransport is transport #2, media may connect to the agent), ADR 0011 (PyroWave is LAN-only, WebTransport-only, decoded in WebGPU), ADRs 0012 and 0013 (compatibility tools and the GE-Proton trust rules) and ADR 0014 (on WebTransport, resolution moves inside a fixed coded size, #1381), with their glossary terms. The glossary is now `GLOSSARY.md` (was `CONTEXT.md`), and pre-release doc corrections landed (#1255).
- **The node agent's encode chain ends at the encoded frame, with the RTP payloader and `webrtcbin` behind a transport trait (#1028),** the base for WebTransport.
- **PyroWave building blocks:** the platform image builds the PyroWave C API (#1052) and the agent's `pyrowaveenc` element and per-GPU codec probe (#1056); golden fixtures with reference decodes (#1053); the browser's WebGPU decoder, with a path for devices without `subgroups` (#1054, #1055), checked by `make test-webgpu` in CI; the control-plane image's web stage copies the fixture manifest its typecheck needs (#1105).
- **The end-to-end streaming test suite (#1271):** a run bundle format and validator (#1272), `make e2e-run` with the smoke, transport-fallback and input plans, fault and shaping hooks and a local web build (#1273, #1277, #1284, #1343), `make e2e-collect` for the host's half (#1274), `make e2e-review` (#1275), `make e2e-post` to quasar-bench (#1276, #1341), `make e2e-compare` (#1284) and `make e2e-pack` for a remote tester (#1280). Guide: `docs/testing-e2e-suite.md`.
- **CI:** a live WebTransport session job (session, input and fallback) beside the live WebRTC one (#1044); CI also runs on `integration/<version>` branches; the control image's `web-builder` stage is built on pull requests that touch `web/`, `testdata/` or `deploy/` (#1119); a nightly toolchain refresh after a `quasar-base` rebuild (#1092); the Rust jobs install packages offline from the CI cache when the Ubuntu mirrors do not answer.
- **Tests:** the own-machine guard on Forget host and Remove host is pinned through the real services (#1395); WebTransport certificate rotation is walked end to end, which found and fixed two rotation defects (#1042); a launch that goes full screen is pinned on WebTransport (#647); the resolution ladder on WebTransport is tested and `docs/configuration.md` describes it (#1320); a `taken_over` error during the signaling flush closes with 4410 (#1109). Flaky tests fixed: console-revocation reconnect (#1222), WebTransport cap and launch-helper flood (#1365, #1366), WebTransport takeover audio, refused-peer WebTransport (#1125), ten-rebuild Hot Loading (#1184), image-cleanup scan (#1098).
- **Dev tooling:** an interrupted `make verify` no longer leaves its fake servers running or holds the gate lock (#1390); `make verify` is green in a worktree without the operator-local skills (#1267, #1364); gate runs no longer leave Docker networks behind (#1266); release detection's failed-run note joins its two causes on one line (#1003); the docs site is on `js-yaml` 5 (#1009).
- **Session view: a per-platform remap table for controllers the browser does not map (#831).** It starts empty and gains an entry only from a real capture, so nothing changes yet.

## 0.5.2 — 2026-11-01

### Upgrading
- **Sign-in now needs HTTPS: if your reverse proxy talks to the control plane's HTTP port, name it in `QUASAR_TRUSTED_PROXIES` before you update, or nobody can sign in afterwards (#604).** The proxy must also send `X-Forwarded-Proto: https`: Caddy does by default, nginx needs `proxy_set_header X-Forwarded-Proto $scheme;`. On a Compose install set it in `deploy/.env`; on an owned install run `docker exec -it quasar-recovery quasar-recovery reconfigure --yes QUASAR_TRUSTED_PROXIES=<proxy address>`. A proxy pointed at the HTTPS port, or a browser that opens the HTTPS port directly, needs nothing. The bundled hardened Caddy overlay talks to the HTTP port, so it now requires the variable: `compose up` stops with an error naming it until it is set, and the stack you had keeps running (`docs/operations/hardened-deployment.md`). Your 0.5.1 control plane told you if this is you: it logged `credential-route-plaintext` or `forwarded-from-unlisted-peer`. Users already signed in keep working until their sign-in expires (24 h by default). `QUASAR_TLS=off` with no named proxy can no longer sign anyone in.
- **This release changes the database (migrations 0109 and 0110), so there is no going back below it.** Once applied, an older control plane will not start. For Quasar's own database the way back is a restore of the dump the update takes first (`docs/upgrading.md`, "The one-way migration rule"); on your own database, back up first. Fleet ▸ Releases ▸ Update Quasar waits for live sessions to end before it replaces the control plane (or tick "Update now" to end them), and automatic updates never install a release that changes the database.
- **Then update the desktop images.** In Library ▸ Images, Sync catalog, then update KDE desktop and XFCE desktop. Steam inside the new desktop images signs in without its 10 s network wait (#807); on the older images it still waits.
- **It worked when** you can sign in through your usual address, the control plane logs no `credential-route-plaintext` line, Fleet ▸ Releases shows this release everywhere and the run ends `succeeded`, and Library ▸ Images shows KDE desktop and XFCE desktop on 2026.10.31 with no update offered.

### Added
- **A KDE or XFCE desktop can open the user's own Steam library (#1001).** An admin turns on "Share the user's Steam library" for a desktop app (Runtime tab, Storage). Steam inside that desktop is then the user's real Steam: same account, games and saves, no second download. Turn it on only once every host runs this release. One Steam at a time: while the desktop is open the user's Steam games show as in use, a running Steam game must be closed before the desktop opens, and an idle Hot Loading Steam steps aside first. If the user's Steam library is on another host, the desktop opens without it and says so. Console auto-start and swaps never share. Migration 0110.
- **An owned install can turn HSTS on (#874).** Set `QUASAR_HSTS_MAX_AGE` (seconds) as a seed input, or on a running install with `docker exec -it quasar-recovery quasar-recovery reconfigure --yes QUASAR_HSTS_MAX_AGE=86400` on the first machine; it re-creates the control plane, and live sessions keep streaming. The control-plane image moves to recipe revision 4, which the recovery actor of this release renders. HSTS stays off unless you set it, and it pins the whole host name: read `docs/configuration.md` first. `restore` back to a release before this one starts its control plane without HSTS (the value stays recorded and applies again at the next update).

### Changed
- **Sign-in, registration and password change are refused over plain HTTP (#604).** They are served on the HTTPS listener, or through a proxy named in `QUASAR_TRUSTED_PROXIES` that sends `X-Forwarded-Proto: https`; anything else gets `403 forbidden` before the password is read, the form says why, and the control plane logs `credential-route-plaintext` (bounded per source). Other signed-in calls and the agent routes are unchanged. The local `make up` stack now serves HTTPS too: sign in on the `https://` address it prints.
- **The node agent image is now built with its CUDA feature (#927).** It was silently left out, so an NVIDIA host that falls back to NVENC (`QUASAR_ENCODER=nvenc`, or a codec with its Vulkan knob turned off) copied each frame through system memory. It now stays on the GPU. Vulkan is still the default and AMD and Intel hosts are unchanged. The image contract now fails a build that lacks the feature.

### Fixed
- **A desktop app linked to a runtime preset with a managed home now shows it on in the app editor (#1012).** The app's own flag stays off, but the launch always took the preset's managed home, so the desktop did run with one; the editor read the stored flag and hid "Share the user's Steam library" (#1001). The switch now shows on and fixed while the preset provides it. Nothing is stored or moved: existing apps keep their own setting.
- **Steam started inside the KDE or XFCE desktop no longer waits 10 s for network before it signs in (#807).** In a session container NetworkManager never marks the connection as the default route, and Steam waited out its fixed timeout on every start. The desktop images now start Steam without the system bus, so it skips the wait; the desktop itself keeps NetworkManager. Steam's own network indicator reads "no network", which is cosmetic. Needs the 2026.10.31 desktop images.
- **A rate-limited GitHub no longer stops the Preview or Edge channel from checking its own build (#892).** The release check lists the stable releases first; when that listing failed (a 403 once the unauthenticated quota ran out) the run ended there and the preview tag, which comes from the registry only, was never read. The failure is still reported as the check's last error, and the build is recorded anyway.
- **Switching the release check to daily now moves a check that has never run to the next daily window at once (#892).** A job with no finished run kept the date it was first given (the next Monday) until it ran once. The same re-dating covers the Steam scan interval when its setting changes, because the keeping is the jobs dispatcher's, not the release check's.
- **The launch detail note for a chain whose top codec your host or browser lacks now says it starts one step lower (#870).** It used to read "No host that can encode this quality is available" for a launch that steps down and works.
- **Console: Bluetooth LE keyboards, mice and pads now teach the monitor input (#971).** The monitor-input learning (#966) skipped them, because they appear under the same `virtual` branch of `/sys` as a streamed session's devices; only a streamed session's own devices are now ignored. Classic Bluetooth, USB and wired devices were never affected.
- **Console auto-start no longer launches when a shared monitor powers on to another machine's input (#966).** Auto-start used to wait for the monitor's power alone, so a monitor shared between this host and another machine started a console session nobody could see (it held the user's Steam home too). The agent now learns which monitor input is this host's: on the first input from a physical keyboard, mouse or controller during a console session (a streamed session's virtual devices do not count) it reads the monitor's power and input over DDC/CI, at most 3 attempts 8 s apart per connector, then stops until console mode is toggled or the agent restarts, and keeps the value per connector. From then on auto-start waits until the monitor shows that input, and a session left on another input with no local input ends after the same waits as one left on a switched-off monitor. `QUASAR_CONSOLE_INPUT_SOURCE` still wins when set. Until an input is learned, power alone decides as before. A shared keyboard or KVM that stays on this host while the monitor shows another machine can teach the wrong input; turn console mode off and on again, or set `QUASAR_CONSOLE_INPUT_SOURCE`. The host's `console_ddc` readiness check says when auto-start is waiting on the input; turn console mode off and on again to learn it afresh after re-cabling.
- **Console: a gamepad stick's noise on both sides of rest no longer keeps the host looking busy, and one key press while the monitor wakes slowly no longer ends the look for it (#811).** On a console desktop an abandoned session on a monitor left off is stopped once the host's input has been quiet; noise flipping across a stick's resting value counted as input every time, and a single key press with a panel that took over 10 s to wake stopped the checks until 10 minutes of quiet. The checks now go on every 5 minutes after such a press until the monitor reads on.
- **A Region and Input change saved after you press Play no longer reaches that launch (#891).** The values are read before the launch is accepted, so a save made while the app is still starting applies from your next launch, as the settings page says. A time zone of `Local`, `localtime`, `posixrules`, `posix/…` or `right/…` is now refused when you save it, as none is a time zone name; one already saved keeps working.
- **Fleet ▸ Hosts ▸ Settings: an administrator can release a recovery hold (#656).** A host whose configuration restart ended `uncertain` stayed draining for good, and its agent refused every session and every new restart until a database edit and a journal edit. The Idle apply panel now offers "Release recovery hold": the confirmation says the host's state is unverified, the request (`POST /v1/admin/hosts/{id}/idle-apply/{attempt_id}/release-recovery` with `acknowledge: "unverified"`) is audited and sent to the agent as `config_policy_release` once its journal is reconciled, and the agent writes the attempt as `released` before reporting it. Only that report lifts the hold, moves the group to `failed` so the configuration can be approved again, and returns the host to service. Until then the panel says what the release waits for (the agent's reconnect, an agent update, or its confirmation). Needs this release's node agent. Migration 0109.
- **Account ▸ Stream quality: the empty choice names what it launches when an admin default is set (#814).** It read "Recommended (…)" and saved as "Launches use the recommendation again" even though an admin's global default decides the launch; it now reads "Admin default (…)" and says so.
- **Match cursor keeps the cursor under the pointer when the stream size differs from the compositor size (#898).** The stream-size lever and an automatic resolution step shrink the stream below the compositor, and a lowered render resolution shrinks the compositor below the stream. The client now scales mouse movement by the compositor size, so the cursor no longer lags or runs ahead of the pointer. A stream at the compositor size changes nothing.
- **Match cursor keeps the cursor under the pointer after a page reload that follows a lowered render size (#972).** The page now remembers the render size the host last accepted for the session, for as long as the tab lives, instead of assuming the launch size until you change it again. It does not see a render size changed from another tab or device.
- **The session HUD keeps Interface size after a page reload (#995).** It read 1× after a reload even though the host still rendered at the scale you last set, and the next change started from the wrong base. The page now remembers the interface size the host last accepted for the session, for as long as the tab lives, the same way it does the render size (#972). It does not see a change made from another tab or device.
- **A failed connection with the input channel gone shows "Back to library" at once instead of half a second after Exit disappears (#812).** The session view held the recovery banner for 500 ms whatever its phase; a terminal failure now skips the wait.
- **Swapping to a Steam game when you have no Steam library yet no longer says the library lives on another host (#813).** The in-session swap now says the app's library isn't set up on this host, to exit and launch it from the library, and to start Steam once first if you haven't.
- **Clicking a section on the Account page no longer shifts the top bar and the section list up (#1013).** The page's hidden timezone status line sat outside the scrolling box, so the whole window was scrollable by a few dozen pixels and a section jump scrolled it too. The scrolling box now holds everything inside it, so only the page content moves.

### Security
- **A caller retrying agent registration back to back can no longer get a few attempts past the enrollment-failure limit (#984).** The control plane replied to a refused registration (a bad enrollment token, an unknown or wrong `node_secret`) before counting it, and reset the count after a successful registration only after replying, so a dial sent the moment a reply arrived could land before the count did. Both now happen before the reply: 10 refused attempts from one address (an IPv6 /64 counts as one address), then 429 for a minute. Agents that register normally see no change.

### Internal
- **Parked-session test: the release check waits for the stop command (#1010).** `TestAParkEndedBeforeAdoptionKeepsTheHoldOnTheHeldRuntime` read the stop sent for the held runtime as soon as the parked row turned `failed`, but the control plane sends it just after; the test now waits (up to 5 s) for it. It failed on CI runs under load. No product change.
- **CI jobs run on a pinned `ubuntu-26.04` runner instead of `ubuntu-latest` (#985).** The next hosted-image rollout is now a deliberate change; `ci.yml` says how to make it. The stale Ubuntu 24.04 and GStreamer 1.24 notes now say 26.04 and 1.28.2. No product change.
- CI follows the runner image's 2026-10-30 update (#982): the engine suite no longer records Podman's `restart` row as a known failure (the runner's Podman is now 5.7, which passes it, so the jobs failed on the pass), and the real-uinput test step hands cargo its homes explicitly, because the runner's sudo no longer honours `-E`.
- **Image cleanup test: the second attempt's journal checks no longer race the control plane (#960).** The test now answers every inventory scan as the agent does (a late inventory change that overlaps the attempt's own reconcile costs one more scan before the journal), and treats only a journal request naming the second attempt as stale (the first dispatch's own request for the first attempt can land late). It failed on most CI runs under load. No product change.
- **Region and Input: the agent's recorded values after an app swap are tested to be exactly the nine keys (#891).** No product change.
- **The image contract's `agent_binary.no_dt_needed` assertion now actually runs (#975).** It called `readelf`, which the agent image does not have, and a missing tool read as a pass; it lists the agent's libraries with `ldd` and fails when `ldd` cannot run. `libgstcuda` is no longer on the forbidden list, because a correct `--features cuda` build links it. No product change.
- **The compose overlay render test passes again and now runs in CI on changes under `deploy/` (#967).** Its console-overlay checks still asserted `SYS_ADMIN` and a DRM cgroup rule, which the console overlay stopped granting when the session moved into its own container (ADR 0009); they now assert the overlay grants neither, keeps the i2c rule and leaves the base evdev rule intact. The overlay was right and the test stale (not Compose v5). `deploy/overlays/README.md` described the old grant too. No product change.
- **`docs/configuration.md` no longer calls the image catalog ref admin-editable (#818).** No route sets `instance_settings.image_catalog_ref`; the default is `stable`. The row now says so and gives the one SQL statement that moves an install to another catalog ref. No product change.
- **Dependency batch for 0.5.2:** node-agent `tokio` 1.54.1, `rustls` 0.23.46, `webpki-roots` 1.0.11, `sha2` 0.11.1, `libc` 0.2.191; web `vite` 8.3.5, `vitest` and `@vitest/coverage-v8` 5.0.5, `jsdom` 30.1.3, `react` and `react-dom` 19.3.1; site `astro` 7.4.2 and `@astrojs/starlight` 0.42.7 (the site stays on `js-yaml` 4.3.2); control plane `golang.org/x/image` 0.47.0; CI `docker/login-action` 4.7.0 and `Swatinem/rust-cache` 2.9.3. `webpki-roots` 1.0.11 drops three eMudhra roots (emSign Root CA - C1, emSign ECC Root CA - C3 and emSign ECC Root CA - G3; emSign Root CA - G1 is still trusted), so a node agent download or release check whose certificate chain ends at one of them stops verifying; the hosts the agent fetches from (GitHub, NVIDIA) chain elsewhere, and a control-plane link with a pinned fingerprint uses no public roots. An agent enrolled without a pin verifies the control plane's certificate against these roots, so a control-plane certificate that chains to one of the three dropped roots stops that agent connecting. `tokio` 1.54.1 carries the multi-thread scheduler injection-queue, `Notify` wakeup-ordering and accepted-socket readiness changes; the agent uses none of the affected APIs.

## 0.5.1 — 2026-10-30

### Upgrading
- **This release changes the database (migrations 0107 and 0108), so there is no going back below it.** Once applied, an older control plane will not start. For Quasar's own database the way back is a restore of the dump the update takes first (`docs/upgrading.md`, "The one-way migration rule"); on your own database, back up first. Fleet ▸ Releases ▸ Update Quasar waits for live sessions to end before it replaces the control plane (or tick "Update now" to end them), and automatic updates never install a release that changes the database.
- **Then update the Steam and desktop images.** In Library ▸ Images, Sync catalog, then update Steam, KDE desktop and XFCE desktop. The new Steam image turns its idle screensaver off in a stream (#834), and the new desktop images start KDE and XFCE in the session's keyboard layout (#850); on the older images those two stay as they were.
- **It worked when Fleet ▸ Releases shows this release everywhere and the run ends `succeeded`,** and Library ▸ Images shows Steam, KDE desktop and XFCE desktop on their new versions.

### Added
- **Control plane: a Preview release channel, checked daily (#841).** `release_channel` accepts `preview`: every build of `develop`, read from the `quasar-release-manifest:preview` image in the platform registry (no GitHub call for it) and otherwise handled as an edge build. Release detection now takes its period from the channel: daily on Preview, weekly on every other channel, still inside the Jobs tab's window. An interval set by hand on the detection job is ignored from now on; `QUASAR_PLATFORM_RELEASE_DETECT_INTERVAL` still wins when set. The picker option and the Daily/Weekly choice come with #842. Migration 0107.
- **Fleet ▸ Releases: Daily or Weekly check, and Preview in the channel picker (#842).** A Daily / Weekly choice sits beside the channel and shows the period detection runs on, or says it follows the channel until you pick; "Follow the channel" undoes a pick. `release_check` joins the instance settings (`daily`, `weekly` or `null`; a channel switch never changes it). The picker gains Preview, Edge reads "Edge (test builds)", and a Preview release card shows its commit like an Edge one.
- **Fleet ▸ Releases: a Preview offer lists the commits you do not have yet (#843).** Each Preview build now carries one line per landing on `develop` since the last stable release (`#<number> <title>`, newest first, at most 500), and the Releases tab shows the ones newer than the installed build as a plain-text list of short commit and subject. The release view gains `new_commit_count`. A subject with a control, line-separator or bidi character is now refused by the control plane (#886).
- **Region and Input settings, server side (#888).** Each user's timezone, language, region format, keyboard layout and mouse, scroll and gamepad choices are stored on their account (`GET`/`PATCH /v1/me/region-input`), with nine install defaults on `/v1/admin/settings`. Every app now starts with `TZ`, `LANG`, `LC_*` and `XKB_DEFAULT_LAYOUT`/`_VARIANT` from the user's value, then the browser's, then the install default. Saving a changed region or keyboard value ends an idle Hot Loading Steam, and a parked Steam started with other values is never reused. The Account and Admin pages for them are listed below; language and region format come with #848, and the keyboard layout's Account control with #918. Migration 0108. After the agent is updated, the first launch that would reuse an idle Hot Loading Steam starts it fresh once, because that Steam was started before the agent recorded these values.
- **Account ▸ Region: set your timezone (#846).** A new Region section after Stream quality lists places to search by city, country or zone, with "Follow my browser" as the default, and saves each pick at once; a launch starts in it from your next one, and a pick closes your idle Hot Loading Steam. Admin ▸ Settings gains a Region defaults card with the install's default timezone, a grouped dropdown. Language and region format come with #848.
- **Admin ▸ Settings: Region and Input defaults (#894).** Two cards set what a user starts with until they pick their own: language, region format ("Same as language" by default), keyboard layout and variant, match cursor, sensitivity, raw mouse input, flip scroll and the Nintendo layout, beside the default timezone. Each saves as you change it, and a value the server refuses shows under its row. Nothing is locked: a user's own choice wins.
- **A session types in the user's keyboard layout (#849).** The session's compositor now builds its keymap from the app's `XKB_DEFAULT_LAYOUT` and `XKB_DEFAULT_VARIANT` instead of always US, so a `de` user gets `z` on the Y key and `ö` on the `;` key. A layout or variant the compositor cannot build falls back to US with a warning in the node agent's log; the session still starts. A swap keeps the session's layout, and Ctrl+Shift+Q still closes the focused window on a non-Latin layout. The compositor pin moves to `e650cf7f`.
- **Account ▸ Input: match the cursor to your window, and mouse sensitivity (#851).** Pick Auto (on for desktop apps, off for games), Always on or Off, and a sensitivity from 0.25× to 4×. When matching is on, mouse movement is scaled by the stream size over the size it is shown at, so the cursor stays under your pointer when the stream is bigger than your window; the fractional remainder is carried, and a window equal to the stream changes nothing. Applies from your next launch.
- **Account ▸ Input: raw mouse input (#852).** A switch, off by default, "Raw mouse input (no acceleration)". On, the session asks the browser for pointer lock with `unadjustedMovement`, so the cursor moves exactly as the mouse does with the system's acceleration off. Chrome and Edge only: other browsers show the switch disabled with "Not available in this browser". If a browser that looked able to refuses it at capture time, the session locks the mouse as it always did and says so once. The input wire is unchanged, and with the switch off the lock request is the same as before.
- **Account ▸ Input: flip scroll direction (#853).** A switch, off by default. On, the mouse wheel's direction is reversed in the browser before it is sent, on both axes, so a wheel that scrolls the wrong way for you scrolls the right way in a game or desktop. Touchscreen scrolling (the touch gesture layer) is unchanged; trackpad scrolling is a wheel and flips. The input wire is unchanged, and with the switch off the wheel values sent are the same as before.
- **Account ▸ Input: Nintendo gamepad layout (#854).** A switch, off by default, under a new Gamepad heading. On, the browser swaps button A with B and X with Y before the pad's state is sent, so on a Switch-style controller the button printed A acts as A in a game. It applies to pads the browser reports in the standard layout; other pads are sent as they always were. It applies from your next session, as the section says. The input wire is unchanged, and with the switch off the pad state sent is the same as before.
- **The KDE and XFCE desktops start in the session's keyboard layout (#850).** The desktop images write the session's layout and variant into the desktop's own keyboard settings at every launch, so a layout changed inside the desktop comes back to yours at the next one; an existing config is left untouched when no layout is sent. Ships with the quasar-images `stable` update that comes with this release.
- **Account ▸ Region: pick your timezone from a world map (#847).** A dot map beside the timezone list lights the places on the clock under your pointer; a click picks the nearest place, saves like a list pick and scrolls the list to it. The list stays the keyboard and screen-reader way in. The map is hidden on phones. Its data (Natural Earth land, tz database places, both public domain) is generated by `scripts/dev/gen-timezone-map.mjs` and committed, so nothing is fetched at runtime.
- **Account ▸ Input: keyboard layout and variant (#918).** The Input section opens with Layout and Variant, from the same lists as the install default. "Same as the install (<layout>)" is the first option and sends `keyboard: null`; picking a layout starts it on its basic variant, and a stored layout or variant the list lacks shows as itself. A change closes your idle Hot Loading Steam, and applies from your next launch.
- **Account ▸ Region: pick your language and region format (#848).** Two selects under the timezone list: Language ("Follow my browser" by default) and Region format ("Same as language" by default, with a live example of dates, numbers and time). Each saves at once; a launch starts with them from your next one, and a change closes your idle Hot Loading Steam. The `quasar-base` image no longer hard-sets `LC_ALL`, which had overridden them in every app container (quasar-images).

### Changed
- **The player app loads about 45 % less code before the library appears (#948).** The session view, game page, account area, command palette, sign-in, register and setup pages now load when needed, and the library fetches the game page and session view as you hover or focus a tile or Play. Opening a game or a session is as fast as before. Nothing looks different.
- **Classic layout is deprecated (#855).** Account ▸ Appearance now says the switch back to the previous player layout will be removed in a later release. Nothing is removed yet.

### Fixed
- A session stopped before its launch reached the host now ends `stopped` on a node agent without the home-cleanup ledger (an older agent, or one that logs `home-cleanup-ledger-unverified`) (#940). That agent reports nothing for a session it never received, so the session stayed `stopping`, holding its encode slot, VRAM and home, until the agent disconnected. The control plane now ends it when it abandons the launch.
- **Account ▸ Region: the world-map caption and the selected time zone's details are easier to read (#950).** The map's instruction line was too faint (4.3:1 in dark, 2.9:1 in light) and the selected row's country, zone and offset were 3.95:1 in light; each steps up one text level. Nothing else on the page changes.
- A toast's auto-dismiss timer no longer outlives the toast (#941). It started during render and was never cleared, so a toast closed early left a timer behind (two per toast in React StrictMode). No visible change.
- **Steam's idle screensaver is off when Steam runs from the Steam image (#834).** The Steam image sets it to Disabled before Steam starts, unless you chose a timeout yourself, so a long idle stream no longer ends on Steam's slideshow. Ships with the quasar-images `stable` update that comes with this release.
- **A keyboard layout that is not a real one no longer crashes the app on its first key (#902).** A value like `zz` passes the control plane's format check; the app's own compositor failed to build it and Steam exited seven seconds after the first key. The node agent now checks the layout and variant against its keyboard data before the app starts, and a pair that is not there becomes US for the app and the session's compositor alike, with one warning (`keyboard-layout-unavailable`) in the node agent's log.
- Pressing Play on a game tile launches it when the recommended quality only needs to step down from a codec the host lacks (for example AV1 on an AMD GPU), instead of opening the detail panel with "No host that can encode this quality is available" (#817).
- **Quitting a Steam game from inside the session no longer cuts the game's cloud save (#810).** The container used to be stopped as soon as the game's process was gone, which is before Steam uploads the save, so the next launch of the title could stop on "Cloud Out of Date". The session now ends the stream as before, then waits for Steam's exit sync to finish (up to 30 s) before the container goes. A game whose exit starts no sync within 5 s is not waited for, and the agent logs `session-end-no-cloud-sync`.
- **A session end that lands in the same instant a Steam game exits now waits for its cloud save (#872).** The helper handled the end's `quit` before its next poll, so it answered "no cloud sync" at once and the container could stop under the exit upload. A quit after an exit the helper had already reported now follows the upload even when `/proc` cannot be read, instead of stalling to the 30 s bound and logging a false `session-end-cloud-sync-unfinished`.
- **Switching away from a running Steam game to an app in another container no longer cuts the game's cloud save (#809).** The old container was stopped under Steam's exit upload, so the next launch of the title could stop on "Cloud Out of Date". The switch screen now waits while the game quits and Steam's exit sync finishes (up to 30 s) before the old container goes, and the agent logs the same `session-end-*` lines as a session end.
- **A stop that races a dispatch no longer logs and audits the session as failed (#924).** When a stop (a user's, or a parked Steam session superseded by a launch) took the row before its dispatch bound the managed home, the dispatch still wrote a `session.failed` audit row, a Warn and an Error log, and stamped "managed home dispatch binding failed" on the stopped row. It now returns without touching the row; the stop finishes as it would for a session that never started.
- **A labelled switch is announced by its text instead of as a bare "checkbox" (#943).** The shared switch nested one label inside another, so a screen reader lost the row text; the Account ▸ Input switches and the other labelled ones now carry it. Nothing moves on screen.
- **A stop that lands just before a launch reaches the host now ends the session `stopped` for every kind of launch (#955).** The home bind's stopped-or-ended check ran only for apps with a managed home, so for any other app, including console and certification launches, the assign still went out; on a node agent without the home-cleanup ledger the session then ended `failed` with a false `session.failed` audit. The check now runs first for every launch.

### Security
- **The add-a-host page says to keep the agent address on `wss://` (#823).** Agent enrollment over `ws://` sends the enrollment token and receives the node secret in cleartext, and the page said nothing about it. No code or behaviour change.
- **The control plane can send HSTS on its HTTPS listener, off by default (#820).** Set `QUASAR_HSTS_MAX_AGE` (seconds) on a Compose or source install to send `Strict-Transport-Security: max-age=<n>` there; the plain HTTP port never sends it, and it names no subdomains. It is off because HSTS pins the whole host name on every port: once your browser trusts the certificate, any other `http://` service on that name becomes unreachable for the max-age. Owned installs cannot set it yet (#874).
- **The control plane warns when a reverse proxy it does not trust talks to its plain HTTP port (#821).** A request carrying `X-Forwarded-*` from a peer outside `QUASAR_TRUSTED_PROXIES` logs `forwarded-from-unlisted-peer` with that peer's address, once per peer every 10 minutes. Nothing is refused. Name that proxy in `QUASAR_TRUSTED_PROXIES` before the release that refuses sign-in over plain HTTP (#604).

### Internal
- **The web build fails when the `/app` entry grows past a budget, and tests keep account deep links preloaded and free of the loading skeleton (#949).** The `/app` entry (entry chunk, its imports and CSS, gzipped) is 150,388 B today; the build stops at 154,900 B and says how to raise it on purpose. New tests check that an account deep link is preloaded by both index.html and App, and that `/app/account` then renders without the loading skeleton. No product change.
- **Small web helpers moved out of big modules so the player entry stops pulling those modules in (#947).** The pointer-lock, raw-mouse and touch probes, the settings-search place and label helpers, the playout override, the palette trigger labels and the microphone support check each live in a small module of their own. Imports only; no behaviour change. With the on-demand pages (#948) the capture, playout and microphone code now leaves the `/app` entry, which shrinks by about 6.4 KB gzip (4%).
- Every web test now ends a settings-search reveal it started, so the reveal's 4 s poll no longer outlives the test and fails `make test-web` with an unhandled `document is not defined` (#942). No product change.
- **The control-plane `session` tests run on their own runner (#928).** They were the slowest package and ran about twice as slow sharing a runner and a database with three others; `control-plane (build + vet + test)` now gathers two jobs, and `scripts/verify/go-test-parallel.sh` takes `GTP_ONLY` / `GTP_SKIP` to choose packages.
- **Pull request CI runs only the jobs a change touches, and the Go tests run in parallel (#919).** CI now runs on every push to `develop` (every job; these runs carry the checks `main` requires and save the caches) and on pull requests into `develop`, where `scripts/verify/ci-changed-areas.sh` skips the Go, web, Rust or site jobs a change cannot affect. The control-plane tests run four packages at a time, each against its own database (`scripts/verify/go-test-parallel.sh`), on a Postgres with fsync off, uncached (#883); test reads of `pg_stat_activity` / `pg_locks` are now scoped to their own database, and the script refuses one that is not. Go is pinned to an exact patch, pull requests restore the apt and Rust caches without saving them, vitest runs in two halves behind the `web` check, the engine suite is built once for its four modes, and the uinput step reuses the built tests. The agent live tests also run on a push to `develop`, which saves a cargo cache their pull request runs restore.
- **Contract: amendment 49 pinned (#845).** Per-user Region and Input settings; behaviour lands with #846–#854.
- **Contract: amendment 48 pinned (#840).** Adds the preview release channel, its commit list and the daily/weekly release check; behaviour lands with #839 and #841–#843.
- **Region and Input settings mock (#844).** `design_handoff_v3/screens/region-input-v3.html` shows the account page's new Region section (timezone list and world map, language, region format) and Input section (keyboard layout, mouse speed and sensitivity, raw input, scroll direction, Nintendo gamepad layout), plus the admin install-wide defaults. `DESIGN.md` gains the rules for its new controls.
- **CI no longer stalls on the GStreamer apt install (#864).** The node-agent and engine-suite jobs download packages with a 20 s idle timeout, 3 retries and a restart of any download that runs past 3 minutes, restore the `.deb` set from an `actions/cache` keyed on the package list and runner image, and carry `timeout-minutes` (30 and 20) where there was none.
- **The bench peer no longer ends a long hold on Steam's screensaver (#835).** A held peer longer than about 5 minutes ended on the static slideshow Steam draws after ~310 s without input; `scripts/harness/peer-driver.mjs` now taps Left Shift at decode and then every 250 s (`IDLE_NUDGE_EVERY_S`, `0` = off), so a soak passes or fails on stream health alone (#819).
- **The Images workflow no longer spends time on a toolchain it reuses (#865).** The `inputs` job reads the gst toolchain's digest (or says it must be built), the toolchain job does nothing when it is reused so `build-node-agent` starts seconds after it instead of waiting out a disk cleanup, and the node-agent runner cleanup runs only under 50 GB free instead of on every run.
- **Rebuilding the agent image of an unchanged tree reuses the cached compile (#866).** The agent's build time no longer goes into `cargo build`: the image sets it as the `QUASAR_BUILT_AT` ENV beside the `org.quasar.built.at` label, and the agent reads it at run time. The `built_at` it reports on `register` is the same value as before.
- **An Images run builds nothing when no image input changed (#867).** The `inputs` job diffs the tree against the branch's last successful run and asks `scripts/release/images-changed.sh` whether anything the control plane, node agent or recovery actor is built from changed. If not (docs, CI, tests, `protocol/`) the run skips every build, validation and promotion and says so in its summary; if so, every image is built for that commit, so a build is always one commit. A `v*` tag, a dispatch with `force`, and a run whose gst toolchain is not published yet (a pin, a patch or the base image moved) always build everything. A table test runs in `make verify`.
- **Every landing on `develop` publishes a preview build (#839).** A push to `develop` now runs the Images workflow (a newer push cancels an older run in flight). When an image input changed it builds and promotes every image for that commit, then publishes the preview manifest, the three digests and the floor with `version` null, as a one-layer OCI artifact at `ghcr.io/accreleus/quasar/quasar-release-manifest:preview`, moving the tag only after every image it names is validated and promoted and carries that commit, and only forward: a re-run of an older landing is refused. A landing diffs against the commit the preview names, so a landing that changes no image input publishes no new preview. `generate-platform-release-manifest.sh` and `validate-platform-release-manifest.sh` gain `--preview`; without it a null version or `commits` is still refused. Because the same run promotes as an edge build does, `o2-develop` (the edge channel's default branch) now moves on every landing that changes an image, not only on demand; edge dispatches of other branches and the `v*` release are unchanged, and a dispatch with `preview` ticked publishes to a test tag, `preview-<branch>`. The new package must be public; an org owner checks that once after the first push.
- **A control-plane test no longer reads a state its own dispatch moves past (#916).** `TestAdmittedLaunchSupersedesAParkedSessionTheReadMissed` expected the superseded parked row to still be `stopping`; the heartbeat's dispatch goroutine could refuse the bind after the supersede and end it `stopped` first. It now asserts the real invariant: stopping or stopped, with the supersede's reason kept. No product change.
- **Two tests name the catalog's default ref `stable` (#931).** `TestCatalogRefDefaultsStableWhenUnseeded` and the Images tab fixture still said `main`. No behaviour change.
- **A test pins that Account ▸ Region follows the browser's language before an install default that differs (#933).** The status sentence after a language pick now names the language from the same list as the select. No visible change.
- **The `agentws` policy-offer tests read offers off the socket instead of counting database claims (#925).** `collectOffers` timed out waiting for an offer pass when the startup pass had already claimed the offer, which showed under parallel load.
- **`agentws` tests no longer run alone, and `TestAClosingConnectionDoesNotReopenAHostAReconnectClaimed` waits for the first connection's capacity write (#925).** The test closed its first connection while that connection's capacity handshake could still be waiting on the row lock the reconnect had just taken, so no close was read and the 10 s wait for `markOffline` missed (about 7% of runs, with or without load). `scripts/verify/go-test-parallel.sh` loses its run-alone list and CI's `session` runner stops carrying `agentws`. No product change.

## 0.5.0 — 2026-10-25

### Upgrading
- **This release changes the database (migrations 0104, 0105 and 0106), so there is no going back below it.** Once applied, an older control plane will not start. For Quasar's own database the way back is a restore of the dump the update takes first (`docs/upgrading.md`, "The one-way migration rule"); on your own database, back up first. Fleet ▸ Releases ▸ Update Quasar waits for live sessions to end before it replaces the control plane (or tick "Update now" to end them), and automatic updates never install a release that changes the database.
- **Then update the Steam image.** In Library ▸ Images, Sync catalog, then **Update to `2026.10.23`** on Steam. Hot Loading for Steam Apps, the loader that stays up until the game is on screen, and quitting a game back to the library need it, and Steam signs in 10–20 s sooner with it; on the older image Steam tiles launch as before. Leave Hot Loading off until the image is updated.
- **If your Steam app uses a runtime preset you made yourself,** add `STEAM_STARTUP_FLAGS=-bigpicture` to it to keep Big Picture (#724).
- **If a reverse proxy talks to the control plane's HTTP port, name it in `QUASAR_TRUSTED_PROXIES`.** First-run setup is refused over plain HTTP from now on, and sign-in over plain HTTP logs `credential-route-plaintext`; the next release refuses it (#593, #604).
- **A custom image catalog with template builds:** `COPY` paths are now relative to the repository root (#615).
- **It worked when Fleet ▸ Releases shows this release everywhere and the run ends `succeeded`,** and Library ▸ Images shows Steam on `2026.10.23`.

### Added
- **A device whose takeover the host refuses now says why, instead of waiting on a stalled stream (#566).** When this browser cannot take the session over (it refused the stream, often because it cannot decode the session's video format) or the session has moved between devices too often in the last minute, the launch screen says so at once and offers a way back to the library without stopping the session. The host sends the reason as an optional `code` on its signaling `error` (protocol amendment 42); a client that does not know it is unaffected.
- **A console monitor shared with other machines (#782).** Set `QUASAR_CONSOLE_INPUT_SOURCE` on the node agent to the monitor input the host is cabled to (its DDC/CI `0x60` value, like `0x10`). Console auto-start then treats the monitor as off while it shows another input. Unset, the monitor's power alone decides, as before.
- **Firefox can send Escape to the game (#647).** Firefox keeps Escape for itself, so in a captured session **Ctrl+Alt+Shift+E** now sends Escape to the game. The release hint and the Input pane say so, and the Browser support page lists Firefox's limits.
- **Play goes straight into the game (#647).** Clicking Play puts the browser in full screen (left again when the session ends), and when the game appears input is captured without a second click, with a line in the session strip for about 5 seconds saying how to release it on this device. Where the browser refuses (for example Firefox or Safari, Esc pressed during the loading screen, or a session opened from elsewhere) the stream shows one "Click to play" button instead. Turn it off per device in Account ▸ Stream quality ▸ Launch in full screen and capture input.
- **Hot Loading for Steam Apps: Steam game tiles start without Steam's cold start (#759).** With Settings ▸ Library sources ▸ Hot Loading for Steam Apps on (off by default), opening the library keeps a hidden Steam running for you (`-silent`, for `steam_warm_idle_minutes`, 10 by default). A Steam game launch takes it over and swaps the game in, and quitting a game keeps Steam hot-loaded for the next one. Your launch always wins: a real launch elsewhere, or a host that runs short of room, stops the hidden Steam first. The hidden Steam is never shown in your session list, history or quota. It updates your games in the background. Turning the switch off stops every hidden Steam within a minute, and launches behave as before. Migration 0105 (`sessions.kind`, `parked_until`, `launch_progress`, `adopt_session_id`).
- **Account ▸ Streaming ▸ Steam dialogs (#759).** `Dismiss safe` lets the launch helper answer Steam's controller notice for you with one Return, only when it is the one thing on screen and Steam's own window has focus. Sign-in, Steam Guard, cloud conflicts, the EULA and anything unrecognised are always shown. The default is `Show`.
- **Quitting a Steam game from inside it ends the session and takes the browser back to the library (#726).** When the launch helper reports the game exited after it ran, the agent says `game exited` on the session row as soon as it starts stopping, and the session page goes to the library instead of showing the recovery banner; a swap that closes the game itself is not read as a quit. Every other stop is unchanged.
- **Steam launch detection core (#730).** A new GStreamer-free `quasar-launch-watch` crate in the node-agent workspace turns the `reaper SteamLaunch AppId=<id>` process tree, Steam's `console_log.txt` and a mapped-window list into launch-state, game-window and Steam-needs-user reports for the in-container launch helper.
- **The library and game pages show genres, credits, logos and your play history (#720).** Each title carries when it was added, and, with Settings ▸ Libraries ▸ App details lookup on, its genres, developer, publisher, release date and controller support from the Steam store. With a SteamGridDB key, titles also get a transparent logo and a small icon, and existing titles pick theirs up on a later artwork sweep. Your own play time, session count and last played come from a new `GET /v1/me/play-history`. The redesigned library uses them for its Genre menu and its Recently played, Most played and Recently added sorts.
- **The library is easier to move through (#714).** A library of 60 or more titles is split into letter sections with an A–Z index down the right edge. Search ranks results and forgives typos: the top bar shows the best matches under the box (Enter opens the first one's page) and Ctrl+K lists the games first. Account ▸ Appearance ▸ Classic layout brings back the previous library and search.
- **Steam game tiles report their launch state (#731).** For a Steam game tile the node agent hands the Steam container a small report-only launch helper and a per-session socket; `session_metrics.app_launch_state` and the `app.launch_state` trace event then follow the game through `starting`, `client_only`, `game_running` and `game_exited`. The socket is treated as hostile input (bounded lines and rate, one connection, strict parse) and nothing on it can end or change a session. The agent image ships the helper as a static binary; the Steam image starts it when it is mounted.
- **Account ▸ Appearance has a Classic layout switch (#714).** Off by default, so you get the redesigned pages; turning it on keeps the previous layout. It covers the library, the game page and the account pages. Once Classic layout is on, the switch is on Account ▸ Preferences ▸ Appearance. The choice is saved with your account, so it follows you to every device.
- **The new design gives the account area one scrolling page and one search in the top bar (#714).** Account settings sit on a single page with a link per section, sections edit in place, and devices are grouped as in use or not used in 90 days with a Revoke button named after each device. The Classic layout switch has its own Appearance section there. The search in the top bar also finds account settings, devices and (for admins, in the console) admin pages and settings; choosing one takes you to it, focused and highlighted. Turn on Classic layout (Account ▸ Appearance) to keep the tabbed account pages and the previous search.

### Changed
- **The contract's image wording matches what install, update, uninstall and discovery do (protocol amendment 45, #690).** Wording only.
- **A quick switch between two games from one Steam library swaps the game in place, with no new Steam (#759).** The switch screen stays up until the new game is on screen, holds the stream's sound while it is up, and shows Steam's shader progress when Steam reports some. Otherwise it shows a rotating retro-game line (`web/src/pages/app/getting-ready-phrases.txt`, one per line). The launch loader shows the same line.
- **The contracts describe Hot Loading (protocol amendment 39, #759).** Additive: `kind` and `adopt_session_id` on `session_assign`, `runtime_held` on `stopped`, `launch_progress`, `PUT /v1/me/steam-warm`, `steam_dialogs` on profile preferences and three instance settings. A refused Hot Loading claim, or a home still held by your own hot-loaded or released Steam, answers `503 capacity_exhausted` with `Retry-After: 2`, and a managed-home hold moves to a session only once the agent has adopted its runtime.
- **The browser plays a session's sound from the reveal, not before (#727).** Sound that arrives while the loader is up, such as Steam's startup sound before the game appears, is muted and unmutes when the loader turns see-through, with the picture. The native client and console mode are unchanged.
- **A Steam game tile keeps the loader up until the game is on screen (#727).** The stream is shown when the launch helper reports the game on screen or Steam needing you (a sign-in, a cloud conflict), or at most 90 s after Steam's first frame (`QUASAR_STEAM_REVEAL_CAP_SECS`; `0` turns the wait off). A swap during the wait shows the stream. Other apps, the plain Steam app, warm-ups and a Steam image without the launch helper show their first frame as before. The helper now sees Steam's sign-in screen from Steam's login log (under Big Picture it has no window of its own), no longer reports Steam as needing you for a routine wait it leaves within 2 s, and follows Steam's log through a rotation.
- **Steam's Big Picture flag now comes from the Steam runtime preset, not the Steam image (#724).** If your Steam app uses a runtime preset you made yourself, add `STEAM_STARTUP_FLAGS=-bigpicture` to it to keep Big Picture on the plain Steam app.
- **Opening a game now shows its own page, and Home has Favourites and Jump back in shelves (#714).** A tile, a featured-rail card, or a game chosen in the top-bar search or the Ctrl+K palette opens `/app/game/<id>`: the art, Play, what Play will ask for, the favourite heart, and the game's description below. Play there starts what the server would start for a tile's Play (the app's own setting, your default or the recommendation); where that setting cannot stream to this device and you may choose, Play starts the recommendation, as the detail band does. Change opens on what the server would start, or on the recommendation where that cannot stream here, and reads your settings again as it opens (its Play waits for that read): a different quality chosen there is sent as the detail band sends it, and nothing changed starts what Play starts. Where an admin has disabled profile overrides, or fixed the game's settings to one this device cannot use, Change is not offered and the page says which; a fixed setting that streams here keeps Change for the codec. If your stream settings do not load, the page says so with Retry, and Play lets the server choose. A game chosen in search or the palette arrives with focus on Play, so `P` plays it. Every library grid tile shows a resting favourite heart and its title, and `F` on a focused grid tile toggles the favourite; the shelf tiles have neither. Turn on Classic layout (Account ▸ Appearance) to keep the detail band: a game-page link then opens that game's band on Home.
- **The media host check now fails on a picture whose pixels were moved, not only on one whose colours were damaged (#289).** `media_probe_gpu<N>` used to encode a black field, on which a displaced block looks the same as the block it replaced. The compositor now has a test picture, a fixed grid of four colours shown only while no app is on screen, and the check compares its own decoded output with it. Nothing to configure: the check id, what it blocks and its wording are unchanged, and a session never shows the picture.
- **The compositor pin carries follow-ups to the #267 and #570 fixes (#575).** The gst-wayland-display fork pin moves `69438183` → `5910a1ac`. A test now fails on any Vulkan device table built the way that caused the #267 crash, the loader race test says whether it ran, and the EGL display handle kept for #570 is checked to be `Send` at compile time. Keeping the EGL display for the life of the agent was tried and dropped: on the NVIDIA lab host the next session found it terminated and failed to start.
- **The contracts now say what happens when the host cannot apply a client's answer or the client fails the fingerprint check, and what `sessions.device_id` is read for (protocol amendments 30 and 31).** `protocol/signaling.md` has a new section after "The answer's `a=fingerprint`" (#577): on the connection a session launched with, an answer the host cannot apply ends the session; on one that replaced it, the session keeps running and that client gets no media on that connection. A client that fails the fingerprint check is told nothing; the check is made again only on a new connection, and an answer must name `sha-1`, `sha-256` or `sha-512`. `protocol/schema.md` now says the control plane reads `sessions.device_id` at launch, to use the launching device's capability probe and decode history (#203); it used to call the column a read-only link. Wording only: no message, field, column or migration changes.
- **The contract now lets a device refuse H.264 (protocol amendment 35, #605).** `protocol/control-api.md` said every browser decodes H.264. It now says an H.264 rung is refused only when the device's fresh probe says `codecs.h264: false` (absent, stale or not a boolean still accepts it), that the session then moves onto another codec the device decodes, and that the H.264 floor still launches when nothing else is left. `GET /v1/me/profiles` reports such a rung as `codec_not_supported`. `protocol/schema.md` says what `codecs.h264` is. No message, field, reason code or migration changes.
- **The contract now says what installing and uninstalling an app image does (protocol amendment 36, #658).** `protocol/control-api.md` and `openapi.yaml` said an install pulls the image on every connected host and an uninstall removes it from every host that has it. A non-lazy install prepares the image only on the hosts an enabled app using it is placed on, and an uninstall drops the adoption and removes nothing from a host: the cached image stays until the host image cleanup removes it. Wording only; no message, field or status changes.
- **The vendored bench client is re-vendored to quasar-bench 1.10.0 (`bench.py` and `qbench`, from the same commit).** It was 1.7.0, so `bench post` warned that the server had a newer client. Only the vendored copy changes; the harness code that calls it is untouched.
- **The golden-home warm-up sets Steam's Big Picture flag itself (#724).** Steam's UI mode is moving out of the Steam image, so the warm-up no longer relies on the image's default; it starts Big Picture the same way as before.
- **The in-stream game switcher, the search icon and the game page's related tiles ask for the artwork size they draw (#734).** The switcher's covers were full size on every screen; they now download a 320 to 560 px copy by screen density, and the search icon and related tiles pick a size for their box and pixel density. Layout is unchanged.
- **The Steam launch detection code is tidier and its tests no longer sleep (#645).** Internal refactor with no change to what is detected: the launch helper's core reads Steam's console and sign-in logs through one tail (the sign-in log now shares the console log's 64 KiB line cap), takes the clock as an argument so the wait-for-user tests step time instead of sleeping 2.1 s seven times, and the agent's launch helper module exposes less. `CONTEXT.md` gains the launch helper, launch state, reveal, reveal cap and hold.

### Fixed
- **The console note no longer says a node agent is being replaced while it has only not yet heard from its recovery actor (#797).** For up to five minutes after an agent starts it reports console access as `applying` with no target, because it has not read the actor's console status; the host page read that as "Turning off console mode" with a replacement under way. It now shows "Waiting to hear from the recovery actor." followed on the same line by the agent's own sentence.
- **Ending a Steam game session while the game runs no longer cuts the game's cloud save (#742).** Any such end (the player's Stop, a closed tab, a revoke or an idle reap) stopped the container under Steam's exit upload, and the next launch of the title anywhere stopped on Steam's "Cloud Out of Date" dialog. The node agent now ends the client's picture, sound and input first, then quits the game the way a player would and waits, up to 30 s, for Steam to finish the sync before the container goes; the session reads `stopping` meanwhile. A game whose exit starts no sync within 5 s is not waited for. Past 30 s the agent tears down as before and logs `session-end-cloud-sync-unfinished`. Quitting the game from inside the session (#726, #753) does not wait for the sync yet (#810).
- **A game exit no longer flashes a "Recovering connection" banner before the library (#748).** The stream stalling a beat before the page learned the session was ending painted the banner for a few frames. The page now holds the banner half a second and never shows it once it knows the game has exited or the player pressed Stop; a real stall still shows it.
- **Steam signs in 10–20 s sooner (#741).** Inside a session container NetworkManager never marks the container's network as the default route, so Steam waited out its fixed network timeout (10 s, or 20 s for a hot-loaded Steam) before signing in. The Steam image (`2026.10.23`) no longer starts the system bus and NetworkManager, so Steam no longer waits for the network: from launch to signed in now takes about 6–9 s on the lab GPU hosts, down from 16–26 s. Big Picture's network icon now shows no network; Steam is online and works as before.
- **A launching app is no longer revealed on a black stream (#749).** The node agent reported `running` and, about 20 ms later, `app booting`; a browser poll landing between the two took the session for one with nothing left to wait for and dropped the loader. A launch that boots an app now reports `running` as `app booting` in one update (protocol amendment 46).
- **A console session left running on a switched-off monitor now stops (#782).** While a console desktop drives the display the agent did not read the monitor's power, so an auto-started session on a monitor in standby ran on, holding the GPU and the user's Steam. Once the console has had no keyboard, mouse or controller input for 10 minutes, the agent now reads the monitor's power every 5 minutes; a monitor that reads off stops the session 10 minutes later (`console_display_disconnected`), even with `QUASAR_CONSOLE_DISCONNECT_GRACE` unset (protocol amendment 47). A game with recent input never sees the read, and a monitor switched back on and used before the stop keeps the session. A console session that outlived a control-plane restart is now tracked too, so it is stopped the same way and no second one is launched beside it.
- **Two overlapping saves of display preferences can no longer lose a setting (#716).** `PATCH /v1/me/ui-preferences` read the stored preferences, merged in memory and wrote them back, so when two requests overlapped (two devices, or two quick toggles) the later write erased the other's change. The merge now runs in the database in one statement; what is merged and what is replaced is unchanged.
- **Play on a Steam game before Steam has ever been started now says what to do (#750).** The toast reads "Start Steam once first", stays up longer and offers an Open Steam button; it is shown once and never retried as a wait.
- **A stale `seed.json` after a recovery-actor update now heals (#561).** A hand-over whose `seed.json` write failed left the file on the previous actor image, and removing every actor container then brought that older actor back. The verified actor now writes the file again at every start. An older actor continuing an update step it cannot render is not fixed here (#794); `docs/upgrading.md` says what to do.
- **A node agent restarted while its recovery actor is dark now registers about 14 s after it starts, down from 27-30 s (#687).** The agent waited for the actor twice before dialling, 8 s for its install facts and 10 s for the console state, 18 s in all after a startup wait of the same kind. Each connection now spends one 5 s budget on the two reads together; the single startup read before the first connection waits its own 5 s. The host registers as an owned install whose actor does not answer, and reports the actor once it answers; an actor that answers slower than the budget makes the agent reconnect once, not repeatedly. Until the actor answers (for about the first 5 minutes after the agent starts, at most 6) the host takes no new sessions and console mode cannot be changed, so a replacement the agent cannot see is never placed onto; after that it is placeable as before. The log names the actor (`register-actor-dark`) instead of blaming the container runtime.
- **A second client's malformed answer can no longer end a session the first client is streaming (#591, #566).** An answer with no ICE ufrag or no DTLS fingerprint, sent after `restart_ice`, was applied to the transport the first client streams on and failed the session. The host now drops it without telling the client (protocol amendment 43). The log lines around an abandoned takeover also describe the session: no ERROR before the "takeover abandoned" warning, and the idle-reap lines say whether the session had streamed.
- **No HTTPS advice on a page that is already secure (#631).** In a browser with no Keyboard Lock (Safari), the Input pane and the browser console now say the browser keeps Esc and that Chrome or Edge can pass it to the game, instead of telling you to use HTTPS. Plain HTTP keeps the HTTPS advice.
- **A container engine that hangs no longer locks launches and image operations out of the node agent (#691, #574).** A call that never gets an answer now frees its slot after 3 s and keeps running under its own deadline, instead of holding it for up to 30 minutes. An image pull, build or removal refused for lack of a free slot asks again rather than ending `failed` (which the control plane counted as one of its 3 attempts), a launch's container steps wait up to 5 s for a slot instead of failing the session, and a ready image the engine lost is reported `absent` again if the first message is dropped.
- **A user's default profile no longer applies while user overrides are off (#721).** Play, and a launch with no profile of a game with no pinned profile, now start the global default (then the recommendation), as the control API says; the stored default is kept and applies again if an admin turns overrides back on. The game page follows the same rule.
- **An app can no longer be stored with zero encode slots (#784).** Migration 0106 sets `default_encode_slots` to 1 on any app that held 0 or less (apps created before the create path stopped zeroing omitted fields) and adds a CHECK that it stays above 0. Without it, on a console host a streamed session of such an app was mistaken for a console session by console self-heal.
- **A Firefox session now earns a client health class (#686).** Firefox reports `mediaTime` 0 on every WebRTC frame, and the present-cadence window dropped each one as a repeat of the last, so `present_n` was 0 and no class was posted. The window now tells Firefox frames apart by their RTP timestamp; Chrome's numbers are unchanged.
- **A launch whose saves are on an offline host now says so instead of waiting (#602, protocol amendment 40).** The refusal carries `error.reason: home_host_unavailable`; the browser skips the 20 s quiet retry and shows "Your saves are on an offline host", since only an admin can bring the host back.
- **A Firefox user who installs the OpenH264 plugin gets H.264 rungs back after one reload (#688).** The browser posted its device record once a day, so the library kept showing H.264 rungs as unplayable until the next post. It now posts again on page load when its H.264 verdict differs from the last one posted.
- **Stopping an auto-started console session now sticks (#782).** Console self-heal relaunched a stopped session within a millisecond, using the display report made while that session was on screen, when the agent does not read the monitor's power until the console has had no input for 10 minutes. It now waits for the agent's next report, so a stop with the monitor off holds. A session its user stops is not auto-started again until the monitor goes off and on. Before, a console session left running on a switched-off monitor held the user's Steam, and every Steam game in their library read "In use".
- **A node agent restart no longer starts console mode on a switched-off monitor (#782).** Until the control plane's settings arrived, the agent reported every plugged-in monitor as on.
- **The browser and session docs no longer contradict themselves about Firefox (#647).** Browser support and Requirements say Firefox works with its listed limits, and the session page lists the cases that show Click to play.
- **Quitting a Steam game returns the browser to the library at once (#753).** The page used to stay on the stream's last picture, often Steam's own window, for 2–4 s: the agent had already stopped the stream, but the page only found out when its 5 s status poll came round or its stall detector gave up on the silent stream, and that detector flashed the "Reconnecting" banner on the way out (#748). The agent now sends the signaling `bye` as soon as it marks the session `stopping` / `game exited`, and the page reads the session then. Steam's shutdown follows behind it, and its exit cloud upload is not waited for on this path (#810). A session that is already stopping is no longer marked failed when its browser's socket is too slow to take a signaling message.
- **Launching right after a game quit now waits for the previous session to close instead of being refused (#754).** While your last session is still stopping (Steam finishing its cloud upload), the new launch shows "Closing <game>…" and starts the moment it has finished, for up to 45 s; a stop that never finishes ends in a message saying so, and a session that is really running is refused as before.
- **A Steam game tile shows the stream when Steam stops on its controller notice (#755).** The launch helper took Steam's `ShowInterstitials` wait for routine and never reported it, so the loader stayed up until the 90 s cap (84 s on a measured launch) while Steam waited for you to answer. A wait that stands for more than 2 s now shows the stream so you can answer it. Steam's shader step is unchanged: the loader stays up for it, up to the cap. Nothing clicks a dialog for you.
- **A library scan no longer fails forever over a game name with bad bytes in it (#738).** A Steam manifest name containing a NUL byte made the scan's database write fail, which rolled the whole scan back and failed every later scan the same way, so the library never updated. The reported text is cleaned at the scan report's edge — the same repair the app-details store texts get — and a name left empty still falls back to the app ID. A scan's own failure message is cleaned too, and cut to its length cap without splitting a character.
- **An app's first artwork resolve can no longer overwrite an admin's artwork choice made while it was running (#739).** The first resolve of an app used to save with an unguarded upsert, so a pick or upload that landed while it was fetching from the provider was silently replaced. The resolve now writes only when no artwork row exists, stands aside when someone else wrote one in the meantime, and no longer touches the app's image links in that case.
- **Sized artwork copies (`?w=`) now come out upright for photos stored sideways (EXIF orientation) and keep the original's colours (an RGB colour profile travels with the copy), so tiles match the detail band (#713).** A control-plane kill mid-write no longer leaves a `.tmp-*` file in the artwork cache forever: the art sweep removes ones older than ten minutes (#713). When cached images cannot be checked, the art sweep logs one warning per pass instead of one per app (#734).
- **Artwork thumbnails no longer download full-size covers (#707).** `GET /v1/artwork/{asset}` takes an optional `?w=` (96, 320, 480 or 560; protocol amendment 37) and serves a copy scaled to cover a 2:3 frame that wide, made on first request and cached beside the original. The original is served instead when no copy would be smaller in bytes, and, briefly cached, when a copy cannot be made. The admin Apps table and the search results ask for 96; library tiles, Home shelf tiles, rail cards and the game page's related games pick a width by their size and the device pixel ratio, in both layouts. A full scroll of 1,466 covers drops from about 925 MB to about 8 MB in the admin table and about 61 MB (1×) to 156 MB (3×) in the library. Hero and detail art is unchanged.
- **Ctrl/Cmd/Alt+P and a held P on a focused library tile or featured-rail card no longer launch the game, and a launch starts once however fast Play is pressed (#714).** Ctrl/Cmd+P opens the browser's print dialog again. This holds with Classic layout on too.
- **Opening a featured-rail card for an app the kind filter hides now shows its detail band (#708).** The card reset the filter to All, but a second effect that closes the band on any filter change ran in the same render and closed the band that had just opened. The band now closes only when the filter, search or view changes after it opened. The rail art also no longer logs React's `fetchpriority` warning in development.
- **The setup wizard no longer shows an image as ready when its build failed on some hosts (#705).** The Libraries step summarised a provider's image from the catalog flags alone, which never see a per-host failure, so a partly failed install read "Ready". It now uses the same per-host rollup as Library ▸ Images and shows "Failed on N hosts" beside the chip, even while another host is still building. The step keeps checking after a failure, so a build the control plane retries successfully turns Ready on its own.
- **Repeated controls in lists now say which item they act on (#706).** Each device's trust switch, each session's Resume and End on Account ▸ Sessions, and each grant's Revoke on an app's Access tab shared one accessible name per row, so a screen reader heard the same name several times in a row. The visible label is unchanged and each name now starts with it and adds the item's name ("Resume Portal 2", "Revoke alice"). `Switch` now honours an `aria-label` given beside a visible label.
- **The player library no longer mounts every tile (#700).** Home and Library rendered all of a large library's tiles at once: with 1,500 titles, 13,741 DOM nodes and 1,473 images after load. The grid now mounts only the rows near the viewport (about 860 nodes at load) and keeps spacers for the rest, so the page height is unchanged. Scrolling, arrow-key and Tab navigation, and the open detail band (including one opened from a featured-rail card) work as before. The browser's find-in-page and a screen reader's browse mode now see only the titles mounted at that moment.
- **An image whose build failed on some hosts no longer reads "up to date" (#693).** Library ▸ Images and the image page's Rollout card summarised the image from the catalog flags alone, so a build that failed on 3 of 4 hosts still said "up to date". Both now say "Failed on 3 of 4 hosts" in the danger tone, counting only hosts still in the fleet (and just "Failed on 3 hosts" until the fleet has loaded), and the image page shows no version on a host where the build failed.
- **The Home detail band is readable over light artwork, and on a phone its Play button is no longer hidden under the tab bar (#692).** The band mixed its backdrop toward white over light art (GRIS, Counter-Strike) while its text stays light; it now always darkens toward black, and the band's danger ink (the fatal-codec note, the pressed heart) no longer turns dark red in the light theme. Opening the band on a phone scrolled it flush with the screen bottom, behind the tab bar; it now stops clear of the tab bar (home-indicator gutter included) and the 64 px top bar.
- **The admin Apps table no longer downloads every app's artwork on load (#702).** Each row's 26 px cover loaded eagerly, so with 1,500 apps the page requested about 890 MB of full-size art before anything was scrolled. Covers now load as their rows come into view (about 38 MB at load).
- **Each device's Revoke button on Account ▸ Devices now says which device it revokes (#698).** Screen readers announced every card's button as just "Revoke"; it is now "Revoke <device name>". The visible label is unchanged.
- **A warning or info line under a table row now shows in its colour (#695).** A table's grey caption style out-ranked the tone class, so a library image that is behind read "running 1.20.0" in grey, and the Storage tab's "Host deleted" never showed amber. The tone now wins inside a table.
- **A Firefox session now sends its stats (#610).** Firefox reports no RTP header extensions for the receiver, and the page read that list without checking, so every stats poll failed and the session sent no samples. Its health stayed `healthy` and no decode history was recorded. The page now treats a missing list as "no extension", and Firefox sends samples and updates its stats overlay. A window Firefox cannot measure (no freeze count and too few presented frames) reports no health class, and the control plane ends the client-health run on it, so it cannot add up to a pass.
- **Seven more request bodies are now size-limited (#655, follow-up to #622).** The signed-in user's UI-preferences edit, the app placement update, and the fleet apply, host apply, revert, developer apply and remove-host requests read at most 1 MiB; a larger body is refused with a 400 instead of being read in full.
- **A running agent no longer reports an image ready after it was removed from the engine by hand (#675).** An ensure for an image the agent holds as ready now inspects the tag once; if the engine no longer has it, the agent pulls it again instead of waiting for a restart to notice.
- **A compositor that runs out of memory while taking the handle on its picture now fails the launch instead of streaming an unchecked handle (#680).** Since #617 the compositor reads each new handle back where the driver allows it, and takes one without read-back where the driver refuses that. Any failure used to count as a refusal; now running out of memory fails the launch, as it did before #617, and only a refusal falls back.
- **An NVIDIA session no longer streams every second frame black after a driver fault at its start (#617).** In about one NVIDIA session in 25 the GPU driver failed to map the compositor's second handle on its picture while reporting success; that handle read as black, so half the frames were black for the whole session and nothing reported it. The compositor now takes one handle wherever its frames are converted one at a time (every Vulkan-encode session, and every NVIDIA session), reads each new handle back where the driver allows it, and takes a new one if it reads empty (`vulkan-import-reads-nothing` in the node agent's log; `vulkan-import-checked` logs every check). If three in a row read empty the session fails at launch instead of streaming a broken picture.
- **Opening a different session in the session view starts it clean (#560).** The session page kept the previous session's state when only the id in the URL changed (a launch-refused toast's "Go to session", or browser back/forward), so the next session got no launch loader and could show the earlier session's takeover or access-removed banner. The page now remounts per session id.
- **Artwork fetching is bounded.** A search thumbnail that redirects off the provider's hosts is refused, at most four artwork fetches run at once, an image over 16 megapixels (or with an unreadable header) is refused before it is stored, and a failed fetch logs the host and cause instead of the full URL (#623).
- **An image record the agent can no longer use no longer blocks the image (#608, #609).** A build interrupted before an engine-socket change (Docker to Podman, rootful to rootless) left a record that failed every later build, launch preparation and removal of that tag with "outcome unknown", and an empty or truncated record file left by an agent killed while writing it failed every pull or build of its image. The next operation on the image, or the startup sweep for an empty or truncated file, now retires such a record (logged as `image-build-intent-retired` or `image-record-unreadable-retired`) and carries on. A removal recorded against another socket is still refused.
- **The developer-apply registry reader now caps what it reads from a registry (#628).** The reader for registries an operator names in `QUASAR_PLATFORM_INSECURE_REGISTRIES` used a plain HTTP client with no body limit, so a hostile or broken test registry could stream an unbounded token or error body into memory (30 s at most). It now stops at 1 MiB, as the production resolver does.
- **The audit feed records only real changes to a user, and a long agent-reported reason no longer drops the console-access-restored record.** A user PATCH carrying a role, quota or disabled value the account already had left a `user.role_changed`, `user.quota_changed` or `user.enabled`/`user.disabled` row; now it leaves none. The `reason` and `request_id` on `console.access.restored` are cut to 200 bytes, so an over-long one no longer fails the audit insert while the reset still happens (#624).
- **A launch no longer fails because the node agent's engine slots are all busy for an instant (#574).** The agent runs at most four engine operations at once and refused a launch's image preparation outright when all four were taken, failing the session with `image preparation failed`. The launch now asks again for up to 5 seconds, and ends at once if it is stopped; each refusal it retries is logged as `launch-image-busy`. What held the other slots is still unknown.
- **A catalog app built from a template now gets the repository root as its build context (#615).** The control plane sent the Dockerfile's own folder, while the catalog repository writes every Dockerfile for the root (`COPY images/quasar-benchapp/...`), so those builds failed with "file not found in build context". `quasar-probe` and `unigine-bench` build from a catalog template (the image catalog's `unigine-bench` now builds without `RUN --mount`, from a published, digest-pinned base). `benchapp` was removed from the catalog, because its payload image comes from a private repository that no host can pull. A custom catalog must know four things: `COPY` paths are now relative to the repository root; only the `.dockerignore` at the root applies; a symlink or hardlink anywhere in the catalog repository now fails its template builds; and template builds need the control plane and the node agent both on this build, so a host whose agent is still older fails them at extraction until its update step runs.
- **Safari is now recommended 120 fps like Chrome and Firefox (#632).** Safari holds `requestAnimationFrame` near 60 Hz even on a 120 Hz Mac, so the device record said the screen was 60 Hz and the launch picker warned "Your screen refreshes slower than this frame rate" on every 90 and 120 fps option. A rate near 60 measured in Safari (and the other iOS browsers, which are Safari underneath) is now left out, and the control plane treats a Safari screen with no rate as able to show high-refresh options (protocol amendment 34), so Safari gets the same 120 fps recommendation as Chrome and Firefox when the connection allows it. A Safari screen that really is 60 Hz is offered it too, and by default recommended it. Each browser sends its probe again on its first page load after the update, so a signed-in Safari picks this up without signing in again. Chrome and Firefox on a computer are unchanged.
- **A node agent replaced by an update now counts as a restart (#586).** After a fleet update the Hosts page kept the agent's old restart count and "connected since" date, because a recreate takes under 15 seconds and was read as a network blip. A reconnect that reports a different agent version or commit than the host last had is now a restart whatever the gap. A restart on the same build inside 15 seconds, such as a hand-restarted container, is still read as a blip. No wire or schema change.
- **An app image whose build was interrupted is built again (#505).** Replacing the node agent while it built a catalog image left that build's record behind, and every later build of the image failed at once with "image operation outcome unknown", which hid the build's real result. The next build now checks the engine: a build that finished is used, anything else is built again, and a build that then fails shows its own error. A build that ran out of time is settled the same way.
- **The host now says so when a client fails the DTLS fingerprint check (#577).** A client whose answer does not name the certificate it presents in DTLS is sent video and sound, and nothing it sends is accepted: no input, no microphone. The node agent's log used to look healthy. It now has one warning for each of the session's two connections (video and sound), `token="transport-peer-fingerprint-mismatch"`, with the session id. The session is not ended and nothing changes for browsers, which always pass; this is for clients that write their own answer (`protocol/signaling.md`, "The answer's `a=fingerprint`").
- **Restore and uninstall messages name commands that work (#589).** The restore's "already created" refusal prints an `uninstall --purge` that runs in its own container, spelled for the engine (its CLI, the socket the install recorded, `--security-opt label=disable`), instead of a `docker exec` the product refuses; `status` on an install held for a restore says it is waiting for one and shows the restore command, not a restart that does nothing; `restore` tells the operator to read `status` if the recovery actor goes away; the Podman copy-out hint and the other `docker` hints in `uninstall` use `podman`; the API's refusal message for a launch whose home is claimed by an offline or gone host says so. The moving guide says what each `status` outcome means.
- **Fleet ▸ Releases counts a host already on the newest release as done (#587).** The Targets card's Node agents read "0/2" with a warning bar when every host was up to date, because it counted only the hosts still eligible to update. It now counts the up-to-date hosts (2/2, success bar), and a host ineligible for another reason is not counted. Up-to-date hosts are no longer listed under the count.
- **A job whose interval is longer than run retention no longer reruns at once (#559).** Pruning kept no terminal run once it was older than the retention window, and a scheduled run is already that old when it finishes, so the schedule lost its anchor and the next run was dated now. The newest terminal run of each job and target is now kept whatever its age.
- **A Firefox without its OpenH264 plugin now reports that it cannot decode H.264, and a launch it refuses says so (#565).** Such a Firefox lists H.264 as supported and then refuses the video, so its device record was wrong and the launch failed with a generic message. On Firefox the device record now carries the browser's own answer to an H.264 offer (a local test, a few milliseconds, once per page), and a launch the browser refuses reads "This browser cannot play the stream", with the plugin to turn on in Firefox. The library does not block play on this, on purpose. Chrome and Safari are unchanged.
- **A browser that cannot decode H.264 can play a launch profile through another codec it decodes (#605).** The library disabled Play on every profile and said "Without H.264 this device cannot play any stream" when the browser's codec list had no H.264 (such as Firefox 142 without its OpenH264 plugin), even on a profile with an AV1 or HEVC rung it plays. Auto now plays a profile whose first available rung this browser decodes. A profile that lists H.264 first keeps that message on Auto, and its AV1 or HEVC option can be picked in Adjust.
- **A session that ends no longer logs an audio fault (#588).** Every streamed session logged `audio pipeline error from … pulsesrc …: Disconnected: Connection terminated` as it ended, because its sound server is stopped while the host is still capturing from it. A session that is ending no longer reports that. The same line on a session that is still running means what it says: that session lost its sound server.
- **A takeover no longer stalls the session when its sound server stops answering (#613).** When another browser took a session over, the node agent stopped the old audio capture and started the new one on the session's own thread, and each waits on the sound server: a frozen one held the session for 30 s or more, during which it could not be stopped, swapped or reaped. Both now run beside the session, which waits at most 2 s; past that the new browser gets video and no sound.
- **A launch from a browser that cannot decode H.264 now uses another codec it decodes (#605).** A Firefox without its OpenH264 plugin says it cannot decode H.264 (#565), but the control plane ignored that: Auto on a profile that lists H.264 first launched H.264, and the stream failed with "cannot play the stream". The launch now skips H.264 for that device and takes the profile's AV1 or HEVC option when the device decodes it and a host can encode it; with nothing else it still launches H.264, as before. The launch picker marks H.264 options as not supported on that device. A plugin installed later is seen when the browser next sends its device record (at sign-in, or after a day).

### Security
- **Sign-in, registration and password change now log a warning when they are served over plain HTTP (#604); the next release refuses them.** `POST /v1/auth/login`, `POST /v1/auth/register` and `POST /v1/me/password` still work exactly as before, but a request that is neither on the HTTPS listener nor forwarded with `X-Forwarded-Proto: https` by a proxy named in `QUASAR_TRUSTED_PROXIES` logs `credential-route-plaintext` with the route and source address (about 10 a minute per source; never the email or the body). With `QUASAR_TLS=off` and no `QUASAR_TRUSTED_PROXIES`, boot logs one warning that the next release will refuse sign-in. If a proxy reaches the control plane's HTTP port, name it in `QUASAR_TRUSTED_PROXIES` (or point it at the HTTPS port) before upgrading.
- **A host's own report of success no longer closes its update (#619).** It used to, so a faulty or compromised agent could show its own update as done in the console and in a fleet run. A host update now succeeds when the new agent registers on the requested commit, as the contract says. The host's report still decides the cases a register cannot prove, and only when it echoes the requested digests: a request that moves only the recovery actor, a developer apply of the commit the host already ran, and a revert to a build no known release names. After a control-plane restart the control plane no longer knows which commit a host ran before an open developer apply, so that apply waits for a register of its commit; if the host already ran that commit, its next register closes the apply as succeeded whatever the outcome. No wire or schema change.
- **A host whose agent has disconnected is no longer offered sessions (#626).** Cancelling a waiting idle apply set the host back online from a connection check made before the cancel took effect, so an agent that disconnected in between left its host online and launches could be placed on it. The cancel now reads the recorded disconnect, and placement skips any host with one whatever its status says. No wire or schema change.
- **A host whose agent has disconnected no longer comes back online when its last hold is released, and a restart-scope attempt keeps its hold on the live report path (#656).** An uncordon, a platform run's release or restore, an idle-apply expiry or completion, a settings edit, a hardware report and the reconnect journal each set a draining host online from a connection check made earlier, or with none, so the Hosts page could show a disconnected host as online; the app placement view's ready column and the launch codec menu counted it too. They now read the recorded disconnect and set such a host offline. An `uncertain` attempt reported live keeps the host restricted even when its hold was lost, an unfinished attempt rebuilt from the reconnect journal gets its hold back, and a live report can no longer restart an attempt the journal closed as never started. No wire or schema change.
- **The debug listener now refuses requests a browser could send (#625).** The loopback profiling listener (`QUASAR_PPROF_ADDR`) armed mutex and block profiling and served pprof to any request that reached it, so a control plane in the host network namespace could be driven by a web page open on that machine (a cross-site POST, an `<img>` or navigation GET that starts a profile, or DNS rebinding). It now answers `403` to any request with an `Origin` or `Sec-Fetch-Site` header, or a `Host` that is not `127.0.0.1`, `[::1]` or `localhost` (the IPv4-mapped `[::ffff:127.0.0.1]` is refused too). `wget`, `curl` and `go tool pprof` from a shell on the host send none of these, so the recipes in `docs/configuration.md` work unchanged. A browser too old to send `Sec-Fetch-Site` or `Origin` (Chrome before 76, Firefox before 90, Safari before 16.4) is not stopped. No wire, schema or setting change.
- **An enrollment token can no longer replace a connected host's secret after a control-plane restart (#596).** Enrolling onto a host whose agent is connected is refused. After a control-plane restart, until a host's agent had reconnected, a token made for that host's name was accepted and locked the running agent out. That was every host after a restart, not only drained ones. A host now counts as connected until its disconnect is recorded. The second of two simultaneous first enrollments of one name is refused too. A host that never comes back after a restart keeps its name: re-add it under another name, or forget it first with the admin API (`DELETE /v1/hosts/{id}`), which deletes its history and tombstones its homes. The console cannot forget such a host yet (#634). `restore --dump` now sets drained hosts offline as well (a drain in a dump older than schema 88 is not carried over). No wire or schema change; the contract's definition of a live host is protocol amendment 32.
- **The first-run setup claim and the dev-only agent-session route are no longer served over plain HTTP (#593, #594).** A request carrying `X-Forwarded-Proto: https` passed the HTTP-to-HTTPS redirect from any sender, and with `QUASAR_HTTP_REDIRECT=off` or `QUASAR_TLS=off` nothing stopped it at all, so the setup token, the new admin's password or the dev key could cross the network unencrypted. Both routes now answer only on the HTTPS port, or through a reverse proxy listed in `QUASAR_TRUSTED_PROXIES` that forwards `X-Forwarded-Proto: https`; anything else is refused before the secret is compared, with a message that says what to do; a secret sent that way crossed the network in clear, so restart the control plane to rotate it. **If your proxy talks to the control plane's HTTP port, list it in `QUASAR_TRUSTED_PROXIES` before first-run setup** (the hardened Caddy overlay included), or claim on the HTTPS port. With `QUASAR_TLS=off` and no listed proxy, create the admin with `BOOTSTRAP_ADMIN_*`; the boot log says so. An install that already has an admin is not affected. The dev route also answers a caller inside the container, and a dev stack whose HTTP port is published on `127.0.0.1` only can set `QUASAR_DEV_AGENT_INSECURE_HTTP=1` (the local `make up` stack does). The contract's rule is protocol amendment 33.
- **A socket that connects to the agent endpoint and sends nothing now gives up its slot after 11 s instead of 15 s, and the agent no longer waits on its recovery actor while it connects (#627).** The control plane admits at most 256 agent sockets that have not registered yet, so with enough addresses a client could keep that pool full and refuse real agents. On an owned install the agent used to wait up to 10 s for its recovery actor's status before it sent `register`; it now asks in the background. 11 s still covers an older agent that waits. The window drops to 5 s once every supported agent has this change.
- **Seven admin request bodies are now size-limited (#622).** The user update, the console configuration update, the idle-apply approval, the host policy edit and retry, and the host settings edit and restart read at most 1 MiB, and a console `input_devices` list is capped at 256 entries of 256 bytes each. A larger body is refused with a 400 instead of being read in full.
- **A node agent's old secret can no longer reconnect after the host is re-enrolled (#618).** A reconnect whose secret was checked just before a re-enrollment replaced it was still accepted, and its connection took over from the newly enrolled agent. The reconnect is now written only while the host still holds the secret it was checked against; otherwise it is refused as a wrong secret (`auth_failed`). And a connection that closes while its host reconnects no longer marks the host offline after the reconnect, so a re-enrollment cannot replace the secret under the reconnecting agent. No wire or schema change.
- **The DX soak and bench tools no longer put an admin bearer on an ssh command line (#603).** A remote soak, and the bench runner's and suite's remote API calls, sent the token inside the remote command, where `ps` shows it on both ends. The token now goes over stdin (the soak's first line; a `curl -K -` config for the calls), so it is in no argument.
- **Patched dependencies for the node agent (`zerovec`) and the docs site (`js-yaml`, `devalue`, `undici`, `fast-uri`, `source-map-js`, `zod`, and `form-data` pinned to 4.0.6 by an `overrides` entry) (#629).** Lockfile and pin changes only; no code or behaviour change.
- **A host's journal report after a reconnect can no longer reopen admission it should keep closed (#620).** An `applied` attempt now releases its idle-apply hold only when the host's active snapshot shows that same verified configuration, a finished attempt can no longer be moved back to an unfinished phase, a journal that reports one attempt twice with different phases is not applied (both quarantine the host instead), and an `uncertain` attempt gets its recovery hold even when the control plane had lost it. Only an inconsistent agent journal or a restored database reaches these paths.

### Internal
- **`REVIEW.md` says how changes are reviewed.** It covers when one or two reviewers are needed, a budget of at most 3 review rounds (then a design directive to the writer), and what every reviewer checks: root cause, reversion proof, invariant over call sites, the other side's real message order, contract sentences, size, bench evidence and public hygiene. `AGENTS.md` points to it.
- **The contributor build image is half the size: 4,487 MB, down from 8,978 MB (#198).** Its toolchain stage installs a named list of packages instead of everything Fedora's GStreamer needs to build (`dnf builddep` brought GIS data, soundfonts, Qt and static LLVM), and no longer keeps the unpacked crate sources and the GStreamer clone in its layers. What it builds is unchanged: the same 427 registered GStreamer features, the same files under `/opt/gst` and the same libraries linked by each of them. The dev image no longer happens to contain PipeWire; nothing in the repo used it there.
- **Patch-chain notes left after the GStreamer 1.28.8 bump (#578).** The AV1 encoder patch's header says where it sits in the apply order, the fork-bump policy names hosts by role, and the image contract now refuses an agent image built on a GStreamer older than 1.28.6, which the agent's WebRTC code needs.
- **The bench guide says why NVIDIA encode time jumps between runs.** On an RTX 5090, a light stream's `encode_ms` windows sit near 2.9 ms (P5) or 6.7 ms (P8), so two runs of the same build can differ by about 2×. That mix explains a gap inside the band when both plateaus are unchanged. A moved plateau, or an `encode_ms_max` above the slow band, still blocks a landing (`docs/testing-bench-mode.md`).
- **The RH-07 acceptance map records the last hardware runs and the accepted gaps (#502).** A dump restored into a fresh rootless install and a restore interrupted at three points pass on the AMD test host. A machine reboot on that host is recorded as an accepted gap: the test hosts are containers, so both AMD Docker reboot rows were container restarts, and the earlier rootful row is corrected to say so. The lab-VM rows, a live GPU fault and a Podman bench re-run are accepted gaps too. The run's one product finding is #589.
- **The agent socket's pre-auth limit now counts an IPv6 client by its /64 (#674).** The cap of 10 unauthenticated sockets per client and the failed-register limit were keyed on the full address, so one IPv6 subscriber, who holds a whole /64, had a fresh budget for every address in it. They are now keyed on the /64; IPv4 is still per address. Other limiters (sign-in, setup claim, signaling) are unchanged. No wire, schema or setting change.
- **The host-settings idle-control web test no longer fails at random in CI (#765).** It asserted the legacy idle row in the same tick as the remedy text, but the row renders one render later; it now waits for it.
- **Dependency bumps: `actions/setup-node` 7.1.0 (CI and Pages), `hyper` 1.12.0 and `hyper-util` 0.1.21, `serde_json` 1.0.154 and `rcgen` 0.14.10 (node agent test certificate), `golang.org/x/crypto` 0.58.0 with `x/sync` 0.24.0, `x/sys` 0.49 and `x/text` 0.43 (control plane), the `vite` group with `@vitejs/plugin-react` 6.1.2, and `jsdom` (web), `astro` 7.3.8 and `@astrojs/starlight` 0.42.6 (docs site).** Lockfile and manifest changes only, plus the one `rcgen` 0.14 rename in a test helper; no behaviour change.

## 0.4.2 — 2026-10-13

### Upgrading
- **This release changes the database (five migrations, 0099–0103), so there is no going back below it.** Once applied, an older control plane will not start, and a failed update is not put back automatically. For Quasar's own database the way back is a restore of the dump the update takes first (`docs/upgrading.md`, "The one-way migration rule"). Quasar never dumps your own database, and a source install has no dump: back up first. On your own database the update asks you to confirm your backup; a source install is not updated from the console and is asked nothing.
- **Update from the console, by hand.** Fleet ▸ Releases ▸ Update Quasar waits for live sessions to end on their own before it replaces the control plane. To end them instead, tick "Update now — ends every live session on N hosts"; if sessions are still up when the wait runs out, the update fails with `timeout`. Automatic updates never install a release that changes the database. On a source install, redeploy the new ref.
- **Nothing to migrate yourself.** The migrations add a session stop reason, a library "missing since" mark and a pending provider-access table, drop the retired console settings from stored console configs, and give existing apps the direct-display setting their installed image declares.
- **On every SELinux host, run `prepare-host.sh` again after the update** (with `--console` on a console host), or streamed Steam sessions stay silent. If you set `QUASAR_PULSE_IMAGE`, it must name an image from this release or later.
- **If console mode is on, check its default app.** A console session starts only a default app that declares `direct_display`, and it is no longer streamed; turning console mode off and on does not bring the old path back. The Steam app, and any app that runs a catalog image through that image's own preset, gains the setting by itself: at this update if the installed image is already the version that declares it (Steam and KDE desktop `2026.10.06`), otherwise when you update that image. An app on your own preset or its own image needs `"direct_display": true` in its `runtime_spec`, added through the API (`PATCH /v1/apps/{id}`, sending the whole `runtime_spec`); the console has no control for it. XFCE desktop declares none, so it cannot be the console's default app.
- **If the console does not launch after the update, sync the catalog and update the default app's image.** In Library ▸ Images, Sync catalog, then **Update to `<version>`** on the image (a pinned image offers none: unpin it first). This also covers a catalog that is ahead of the installed image.
- **On an owned install with console mode on, turn console mode off and on once after the update,** so the sound and udev checks stop reading `unknown`.
- **It worked when Fleet ▸ Releases shows this release everywhere and the run ends `succeeded`.** On a console host, the Local console page also shows no error under **Default app**.

### Added
- **A direct-display console session now passes hidraw nodes, not just evdev, so Steam Input identifies a controller correctly (#462).** The agent grants every `/dev/hidrawN` node present at launch (or, with an `input_devices` allowlist, just the allowlisted events' hidraw siblings, resolved through sysfs) plus a device-cgroup rule for hidraw's major, so a plugged controller shows up in Steam Big Picture as itself instead of falling back to an evdev GUID match. The hidraw devices are listed from sysfs and passed by their host paths, so an owned install, whose agent sees neither the host's `/dev/hidraw*` nor `/host/dev`, is covered too. A controller plugged in for the first time mid-session still isn't identified correctly until the next session start — the container gets no new `/dev/hidrawN` node without a udev client of its own — but keeps working over evdev in the meantime.
- **A console session's desktop now drives the monitor itself (#458).** For an app that declares `runtime_spec.direct_display`, the node agent launches the app container with the console GPU's card node, the sound device, the input devices (plugged in later too) and the host's udev, and the desktop takes the display on its own DRM backend: no compositor, pipeline or second display server in between. The session is running once it is displaying, and reports the monitor's mode.

### Changed
- **A node agent crash now leaves a report in its log, which is how the #267 launch crash was located (#267).** The report names the faulting thread and carries the address, stack and mapping data needed to find the code; a session's threads have names of their own, and each launch logs the stage it has reached. It placed the rare crash about a second into a launch in the Vulkan loader, on the compositor's thread. The agent also loads its encoder's GStreamer plugin when it starts, which removes one of the Vulkan instance creations that could trigger that crash at the first session. The preload does not prevent the crash by itself; the crash is fixed in this release (see Fixed).
- **The troubleshooting page now lists the X/Y swap on a gamepad page inside a session (#348).** A gamepad tester opened in Firefox inside the streamed desktop shows X and Y swapped; games and Steam are correct. It is an accepted limit, so the page says so and that there is nothing to change.
- **A streamed session's sound now runs on PipeWire instead of a PulseAudio daemon (#392).** Each session's audio sidecar is PipeWire with its PulseAudio protocol and WirePlumber, so games see the same socket, the same `quasar_output` and `quasar_mic_src` devices and the same 48 kHz stereo format as before; nothing to configure. `QUASAR_PULSE_IMAGE`, if you set it, must name an image from this release or later: an older image has no PipeWire and its sessions are silent.
- **Streamed session sound no longer clicks when the host is busy (#392).** Outside a VM, the shortest audio cycle a game or the agent can ask for is now 10.7 ms instead of 5.3 ms (a VM keeps its 21.3 ms floor), trading a few milliseconds of audio latency for no dropouts under load.
- **The compositor pin drops the retired console additions (#461).** The gst-wayland-display fork pin moves `3dce9d16` → `abb58285`: the `output-modes`, `follow-client-size` and `display-dmabuf` properties, the `wlr-output-management` global and the `quasar-mode-request` bus message are removed from the compositor. The agent stopped using them in #461, so streamed sessions behave the same; the RGB dmabuf ring that feeds the VA zero-copy path stays.
- **Console mode works the same on a rootless engine (#460).** A rootless engine is never asked for a device-cgroup rule it cannot apply: input plugged in later opens through the host's ACL, and `prepare-host.sh --console` now grants every input device, not only keyboards, mice and controllers. The agent opens display cards read-only. The console readiness checks are now `console_card`, `console_input`, `console_sound`, `console_terminal`, `console_udev` and `console_ddc`, each naming the missing grant and the fix (replacing `console_display` and `console_audio`); `console_ddc` skips on a host not prepared for monitor control. `console_udev` reads `unknown` on a console host until its console mode is turned off and on once after this upgrade, which is when the recovery actor tells the agent whether the host has udev data.
- **The node agent reaches every console concern through one place (#454).** The terminal hold, the local-only session and a streamed session's console fan-out moved out of the session runner's streaming path into one module, so the direct-display engine can replace it and the retirement can delete it in one place. No behaviour change.
- **The console page keeps only the settings direct display still uses (#455).** Console
  config is now `enabled`, the output pick, input devices, auto-start on display, default app
  and default user. Physical mode, the streaming switches (dual output), local audio output,
  grab local input, auto-connect controller, compositor and fullscreen are gone: the desktop
  owns its mode, sound and input, and a console session is never streamed. An upgrade drops
  the retired keys from stored configs (migration 0099) and never blocks on them. The
  default-app list offers only apps whose `runtime_spec` declares `direct_display: true`; a
  default app without it shows a readiness failure on the console page and is not launched.
  Contract: protocol amendment 19.
- **Dependencies updated** (eleven patch and minor bumps: the node agent's tokio, tokio-rustls, http, bytes and libc; the web client's vite, jsdom and Node types; the docs site's astro, sharp and starlight-openapi).
- **The node agent image builds GStreamer 1.28.8 (was 1.28.4), and with it libnice 0.1.24 (was 0.1.23).** This brings the upstream fixes in the parts Quasar streams through: RTP and RTCP handling survives malformed control packets and limits how many sources one session tracks; the DTLS handshake copes with a long certificate subject; the Vulkan encoders synchronise their reference pictures before each frame; the VA encoders size their output buffer for the bitrate and recover from a corrupt or overflowing one; and libnice fixes crashes in ICE. One vendored patch is gone: the part of it that worked is upstream now, and the rest never took effect.
- **The host now holds a client to the `a=fingerprint` in its answer.** With GStreamer 1.28.8 the node agent checks the certificate a client presents in the DTLS handshake against the fingerprint its answer stated. A client whose fingerprint does not match its certificate still gets video, and the host takes nothing from it: no input, no microphone, no feedback. Browsers are unaffected, since each states its own certificate. A native or custom client must state the fingerprint of the certificate it really presents, written as browsers write it (`sha-256`, then upper-case hex pairs joined by colons).
- **The signaling contract now states that rule (protocol amendment 29).** `protocol/signaling.md` has a new section, "The answer's `a=fingerprint`": which fingerprint line the host reads, the form it must take, and what a client that fails gets. Browsers already answer this way, so nothing changes on the wire. The host does not yet report a failed check (#577).

### Removed
- **The old console path is gone: a console session runs only direct (#461).** Console mode
  needs a default app whose `runtime_spec` declares `direct_display`. Gone with the path that
  drew the console through a display server of the agent's: `QUASAR_LOCAL_DISPLAY`, the
  `QUASAR_EXPERIMENTAL_LOCAL_DMABUF` display ring (still accepted as an agent variable, and
  ignored), dual output (a `dual_output` assignment is refused), the agent's console audio
  routing (the desktop plays its own audio; `prepare-host.sh --console-audio-user` is accepted
  and does nothing), and in-app monitor-mode picking (#445, shipped in 0.4.1: the agent no
  longer forwards a mode the app picks; a direct desktop sets its own modes). At node-agent
  recipe revision 4 the agent's own console grants are exactly the console terminal, read
  access to the display cards, the i2c nodes (DDC), logind's seat and session state files, and
  two host facts (udev data and sound): no `SYS_ADMIN` and no sound device, and the Compose
  console overlay likewise. The console desktop's container holds the screen, the input and
  the sound device. After upgrading, turn a console host's console mode off and on once so the
  agent learns whether the host has a sound device (`console_sound` reads `unknown` until
  then). The agent image drops weston, seatd and the `kmssink`/`alsasink` elements.
- **The contract no longer lists a `manifest_invalid` fault for the Releases view (#157).** It
  was specified and no control plane ever raised it. A release whose manifest is missing or
  invalid is still left out of the list, and the release detection job's run summary (Jobs
  tab) still counts it. Nothing the control plane or the console does changes (protocol
  amendment 26).

### Fixed
- **An app that existed before the update gains `direct_display` by itself, so console mode keeps launching after an update from 0.4.1 (#580).** A console session starts only a default app that declares `direct_display`, and nothing gave the key to an app made before its image's manifest declared it: the console did not start and the Local console page offered no app. The Steam app, and any app that runs a catalog image through that image's own preset, now takes the key from the manifest: at this update when the installed image is already the version that declares it, otherwise when that image is updated. An app pointed at another preset or at its own image is left alone, and so is one that sets `direct_display` itself, `false` included.
- **The node agent no longer crashes now and then while starting a session (#267).** It was rare, about two launches in a hundred in testing, and it ended every session on that host until the agent restarted itself. Present since at least 0.3.0. The cause was a Vulkan loader fault that the compositor's start-up could run into; the compositor now avoids the call that reached it.
- **An NVIDIA host no longer logs an EGL error each time a session ends (#570).** The agent log carried one `eglDestroyContext: EGL_NOT_INITIALIZED` error line per session, with no other effect; the compositor now releases its display after the session's GPU device.
- **A takeover or a revoked access that lands while the stream is being revealed is now readable for the whole handoff (#533).** The launch screen keeps its notice card up on its own ground instead of hiding it and flashing the reveal wipe, and the card fades out as the banner fades in.
- **The Libraries scan interval now sets how often discovery scans run (#536).** Lowering Settings ▸ Libraries ▸ Scan interval (or `QUASAR_LIBRARY_SCAN_INTERVAL`) used to change only how old a home's last scan had to be; the `library.discovery` job kept its own six-hour period, so a 15 minute interval still scanned every six hours. The job now runs on the interval in force: an edit takes effect within the dispatcher's 10 s tick, in both directions, with no restart and no burst when it is raised. The Jobs tab shows that interval for this job as locked (by the setting, or by the environment variable when that is set) and refuses a different one with `422` when it is below 60, otherwise `409`; the reported value sent back unchanged is accepted and not stored. A period previously saved on this job in the Jobs tab is ignored; the Libraries interval is the period. A scheduled pass also no longer skips a home just because the agent reported its last scan after the pass that queued it, which had made every other pass a no-op.
- **A takeover or a revoked access that lands while the stream is being revealed now shows its banner up to 220 ms sooner (#533).** The banner appears when the launch screen goes inert and starts to fade, not when it is removed. Leaving the screen's revoked-access card no longer asks the server to stop a session it has already stopped.
- **A launch that deadlocks with a library scan report no longer fails with a server error (#553).** A launch could deadlock with a scan report that removes a game, on the host and the game's entitlement, and a launch that lost returned a 500. It is now retried, and refused cleanly if its game is gone.
- **The session page's frame callbacks keep their steady cadence again (#544).** A session-page change (#529) removed an always-running animation from the idle page, and the bench read about 50% more jitter between frame callbacks and 13% fewer of them, with no frame lost. The animated mark is back on the idle page; the overlay's text stays out of it. Smoothness on a real display was not measured.
- **A console update on Podman no longer fails at the control-plane step with the published images (#543).** Podman keeps no health check from a published image, so the new control plane read `health=none` and the step failed `unhealthy` after 300 s although it was serving. The recovery actor now gives the control plane its health check itself (control-plane recipe revision 3), on every engine, and it probes every 10 s instead of 30 s. Takes effect from the first update to a release that carries it; the health gate is unchanged. A restore back to 0.4.1 or earlier on Podman still ends `unhealthy` although it worked: `docs/upgrading.md` says how to check it.
- **An engine operation that had finished could still make the very next one be refused as busy (#295).** The agent's engine client released an operation's admission slot just after handing back its result, so a caller that started its next operation straight away, on a client at its in-flight limit, could be told `Busy`. Teardown retried it, so the visible effect was a flaky node-agent test (`saturated_application_admission_leaves_no_intent_so_abandon_releases_the_retry`) in CI; the slot is now released first.
- **An NVIDIA host whose containers are not given `/dev/nvidia-modeset` and cannot start Vulkan now fails readiness (#449).** The application GPU probe also tries to bring up a Vulkan device in the same container shape a session uses; when none comes up and the container has no `/dev/nvidia-modeset`, the check fails with the `nvidia-modprobe -m` and CDI regeneration fix, so launches stop failing one by one. Other Vulkan faults are shown but do not block launches. The install guide covers it, including Unraid's boot-time spec.
- **A host with no NVIDIA GPU no longer blames the NVIDIA driver volume for a missing Vulkan codec (#308).** An AMD or Intel host whose GPU cannot encode a default-enabled codec (AV1 on VCN 3.x, say) used to log "expected on first boot: the NVIDIA driver volume is still provisioning" at every start. It now says the codec has no Vulkan encoder on that host and is not advertised (`vulkan-codec-plan-no-vulkan-encoder`), or, when a vendor encoder serves the codec instead because the Vulkan element is missing, warns of that (`vulkan-codec-plan-vendor-fallback`). NVIDIA hosts keep their messages.
- **A failed library scan now says why in the logs (#534).** The node agent logs one WARN per failed scan (`library-scan-failed`) and the control plane's "scan reported failure" line is now WARN, both with the failure class (`walk timed out`, `path unreadable (PermissionDenied)`, `manifest not valid UTF-8`, and so on). The logs carry no path, file name or appid, because those name a user's games; the file the scan could not read is named in the scan row and the admin library status, unchanged.
- **A host tool that prints more than a pipe buffer no longer times out with its output lost (#195).** The agent's `nvidia-smi`, `vulkaninfo --summary` and EGL self-test child processes are now read while they run, so a long listing finishes instead of blocking until it is killed; output past 1 MiB is dropped.
- **An app that exits before its first frame is no longer reported as a network problem (#449).** The page's own "Could not reach the stream" guess now always yields to what the control plane says about the session, in either order of arrival, so you see "The app exited before producing any video" and the app's log instead. A stream that is truly unreachable while the session is still running keeps the network message.
- **Opening a running session in a second browser now moves the stream there (#535).** The page that took the session over sat on its loader with no video, the first page kept playing behind its "moved to another tab" notice, and the session ended when that first page was closed. The host answered the second browser with the first one's connection, which no other browser can use: the WebRTC library ignores the request to restart it. The host now recognises an answer from a different browser, gives it a connection of its own and closes the first one's, keeping the encoder (its bitrate goes back to the launch value, and so do the frame rate and size if adaptation had lowered them; a size you pinned stays); the second browser is sent one more offer for that. A page that reconnects with its own connections keeps them. The web client now handles two offers that arrive together one at a time. A session changes hands at most six times a minute. Reloading the page that is streaming still ends the session, as it did before.
- **A game a library scan could not see for a moment is no longer taken away (#521).** A successful scan can still miss an installed game, typically because its library sat on a mount that was briefly away. One such scan removed the game from the user's library and ended a running session of it. A missed game is now only marked, and is removed on the second scheduled scan after the one that missed it, about two intervals later, if that scan also misses it; a scan that sees it again clears the mark. The cost: an uninstalled game leaves on the second scheduled scan after the first one that missed it, about two intervals later, instead of at the first, and "Scan now" pressed sooner than one interval does not speed that up. A library that stays out of the scan's reach across both scans is still read as uninstalled (schema amendment 25, migration 0102).
- **A session that is over for its page no longer draws the HUD, and an idle session no longer carries the quick-switch overlay's text (#529).** Under the "Your access to this app was removed" banner (and the other verdicts the page cannot recover from) the HUD pill, the touch "Session menu" button and the HUD shortcut are gone, so the banner's button is the only action and no app swap can start; a session that may still be streaming keeps all of them. Under a takeover or access-removed verdict nothing else is drawn either: the decoder and stream-health banners (whose Stop would end a session another tab owns) and swap toasts give way to the verdict. The swap overlay's "Starting…" now exists in the page only while a swap is in flight or fading out, instead of sitting hidden in every session's text.
- **A session that ends while you stay on its page no longer leaves the microphone on or keyboard capture engaged (#524).** When the page reaches a verdict it cannot recover from (host lost, access removed, the session moved to another tab, a failed launch, or recovery stopped with the input channel gone), it releases the microphone and input capture, so the browser's recording indicator goes off and Tab and Enter reach the banner's button. A microphone permission prompt, a microphone attach or a Pointer Lock grant still in flight at that moment cannot undo the release while the capture is alive. A session that may still be streaming (signalling gave up while the input channel is open) keeps both.
- **A session taken over by another tab now says so, and a takeover after a failed connection stops the reconnect (#527).** Before, a takeover while you were streaming left a black page with no notice, and one that arrived after the page had already given up on the media path still let it mint a replacement connection and displace the tab that had just taken the session. A takeover now always reaches the page, once, discards the reconnect, replaces the "could not reach the stream" verdict (so the microphone and input capture are released), and shows as the top banner with a "Back to library" button (on the launch screen the same button no longer stops the other tab's session). A Pointer Lock request granted after input capture was torn down is now handed straight back instead of leaving the cursor locked until Escape, tearing down an older capture no longer takes the lock a newer one holds, and ending the session releases a lock inherited from an older capture.
- **A session ended because its owner lost access now says so (#516).** When an app's access was removed mid-stream, the session view showed "Connection recovery stopped" over a black frame. The session read now carries a `stop_reason` (`entitlement_revoked`, control-api amendment 24, migration 0101), and the session view shows "Your access to this app was removed" with a way back to the library, during launch as well as while streaming. Opening that session again later (a bookmark, a reload) returns to the library with the same notice instead of "Launch it again from your library".
- **Hosts no longer stay draining after a second control-plane process touches the database (#515).** Running the control-plane binary with an argument inside its own container (`quasar-control --version`) ignored the argument and started a second control plane: it held every host for journal reconciliation, then exited, and the hosts stayed `draining` until their agents reconnected. The binary now answers `--version`, refuses any other argument, and takes its HTTP and HTTPS addresses before it writes anything, so a second process on either address stops first. A control plane that finds such a hold on a host whose agent is still connected now asks that agent for its journal again at the agent's next heartbeat, and releases the hold once that journal is confirmed.
- **A stop the node agent never received is now sent again (#503).** If the stop command was lost (a full send queue, a dropped frame), the control plane showed the session as stopping while the stream kept running. It now re-sends the stop when the agent's heartbeat still lists a session that went stopping more than 10 seconds ago, or at once after a control-plane restart. A session stopped before it started, which the agent never lists, gets the same re-send, so it no longer holds its encode slot and home. This covers every kind of stop, not only a revoke.
- **An unreadable or missing Steam library no longer empties the library (#512).** A permission or I/O error reading a Steam library the scan was asked to read (the library directory, a folder on the way to it, or a manifest) now fails the scan, and the control plane keeps a user's observations and provider entitlements when a scan reports no games at all while it already holds some, instead of revoking games that are still installed. Removing a game is still picked up; the last game of a library is only dropped once a scan sees another.
- **An unreadable folder met while searching the home for Steam libraries no longer hides one (#514).** The search skipped a folder it could not read, so with two libraries found that way a locked-down parent of one made the scan report only the other as a success, and the control plane dropped the hidden library's games and entitlements (ending a running session of one within the sweep interval). The same went for a search that ran out of its time budget on a slow disk. A permission or I/O error on such a folder, or the search timing out, now fails the scan and the control plane keeps what it has. A folder that vanishes mid-scan, the search depth limit and symlinks are still skipped quietly. A scan that stops at the per-scan manifest cap (512 games) is no longer taken as proof that the games it left out are gone: the control plane adds what it lists and prunes or revokes nothing for being absent from it, so a library larger than the cap keeps its entitlements.
- **A Steam manifest the scan cannot read no longer reads as an uninstalled game (#521).** An `appmanifest_*.acf` that exists but cannot become an entry (damaged, incomplete or empty, not UTF-8, no appid key, or over `max_manifest_bytes`) now fails the scan with an error naming the file and the reason, so the control plane keeps the user's observations and provider entitlements instead of revoking them (and, with a revoke sweep, stopping a running session of that game). A manifest whose appid is invalid (after trimming surrounding whitespace, as the control plane does) is still dropped, since it can never have been ingested; symlinks, files that are not manifests, duplicates and the `max_entries` cap are skipped quietly too. A library moved beyond the discovery depth or behind a symlink, or a mount briefly away while another library is still visible, can still shorten a report; that is tracked in #521.
- **The node agent no longer sends a non-semver recovery_actor_version on edge builds (#507).** The recovery actor on an edge (develop) build reports its version as `dev`. The agent now filters it: only semver versions reach the wire, matching the control plane's contract rule that non-matching values are treated as absent. The local readiness fact remains unchanged (an operator still sees the raw `dev` value), so the edge-build fact is visible when needed.
- **A hand-installed Fedora stack's Steam sessions were silent (#478).** `prepare-host.sh`
  loads the `quasar-nested-audio` SELinux module on every SELinux host (#476), but the
  quick start's manual host steps never emitted it (only the NVIDIA device rule), and a
  machine installed by hand never runs host preparation, so the nested-sandbox type could
  not reach its session's PulseAudio sidecar. The steps now emit the same one-line module
  on every SELinux path, NVIDIA or not; the rule's scope is documented in Device rules
  ("SELinux and session sound").
- **A streamed Steam session on an SELinux host now has sound (#476).** The app runs as the nested-sandbox type (`container_engine_t`), which the policy did not allow to connect to its session's PulseAudio sidecar (`container_t`): the policy's connect rule covers only two containers of the same type, so the stream was silent. `prepare-host.sh` now loads a `quasar-nested-audio` SELinux module granting one permission between the two types and nothing else: a nested-sandbox process may connect to a `container_t` unix socket it can reach by path, which is only its own session's pulse directory because that is all the agent mounts into the app (an app given another session's socket directory could reach that session's audio). **On an SELinux host, run `prepare-host.sh` again** (it is safe to repeat); a host that has not has no sound in those sessions until it does.
- **A console relaunch after an agent reconnect no longer stalls the agent's connection (#477).** A reverse proxy in front of the control plane can close the agent's WebSocket (Caddy sends close 1001 to both ends on every config reload; `stream_close_delay` delays that close rather than preventing it). The agent retries after a one-second backoff, and a console launch still starting fails as `host_lost`, as before. The relaunch then hit that launch's managed-home hold and waited 10 s for the agent's cleanup proof. That proof arrives on the same connection, and nothing on it was read during the wait, so every attempt ran out and logged "managed home location requires repair", and the next reconnect's registration queued behind it. Console auto-start no longer waits: it logs that the previous session still holds the home, and the proof itself triggers the relaunch. Turning console mode off or unplugging the display no longer waits on that connection for the stop's acknowledgement. A heartbeat from a replaced socket is now ignored instead of being logged as "idle approval no longer matches reviewed policy"; it never involved an approval.
- **Docs site: corrected stale install, telemetry, latency, ABR, scan-interval, port, enrollment and codec statements and documented the homes GC, key rotation, image catalog, console grace and proxy knobs.** The site now matches `docs/configuration.md` on every
  default it names, and the environment reference carries the agent-side homes sweep and
  the control-plane knobs it had omitted.
- **A rootless console on an SELinux host had no keyboard, mouse or sound (#460).** The
  console session runs as `container_engine_t`, and the policy denied it the input nodes,
  the sound nodes and the udev database, so the desktop started with no input at all.
  `prepare-host.sh --console` now loads a small `quasar-console-devices` SELinux module
  that allows exactly those (and the `hidraw` nodes Steam Input reads); SELinux stays
  enforcing (including the inotify watch PipeWire puts on `/dev/snd`, without which the desktop
  found no sound card). Run host preparation again with `--console` on an SELinux console host.
- **A rootless console desktop had no sound (#460).** The console plan passed `--device /dev/snd`, which rootless Podman realizes as a bind over an empty regular file per node, so `readdir` listed every sound node as a regular file and PipeWire's ALSA monitor counted "0 PCM device(s)" and ignored the card, leaving only a Dummy Output. The console container now gets `/dev/snd` as a read-only directory bind, like `/dev/input`, plus the device-cgroup rule `c 116:* rwm` (a USB sound card plugged in later opens on rootful engines; a rootless engine drops the rule as it does the input one).
- **A Steam library tile can no longer be set as the console's default app (#453).** The
  console page's default-app list and the `console_default_app` readiness check treated a
  game tile as direct-capable through its parent launcher, so it was offered alongside real
  desktops and launchers. Both now also require kind `desktop` or `launcher` with no parent
  app; a saved game or tile fails readiness naming the app's kind instead of launching it.
- **A streamed session on a host with console mode on is reaped for a lost transport again
  (#461).** Every session on such a host was exempt from the idle reaper, an exemption meant
  for the retired dual output; a streamed session whose browser is gone now ends like any
  other.
- **A game on the console no longer hitches every 10 seconds (#458).** The agent read the monitor's power state over DDC every 10 s while a console session ran, and each read is over a second of i2c traffic on the display link. While a desktop owns the display the read is skipped; it still gates auto-start when nothing is on the screen.
- **A console session survives the monitor being switched off (#458).** A monitor that drops its DisplayPort link on power-off looked like an unplug and the desktop was restarted, closing its apps. A disconnected connector no longer stops the session; the desktop handles the display's return. A host that wants an unplug to end the session sets `QUASAR_CONSOLE_DISCONNECT_GRACE` on the control plane. The admin session list and the session page show what a running session is doing: "displaying 3840×2160 @ 240 Hz" (or "not displaying: …") for a console session, "app presented" for a stream.
- **A host no longer loses memory and GPU memory with every session a browser streamed (#564).** Each one left a GPU device open in the node agent until the agent restarted: about 33 MB of memory and 19 MiB of GPU memory per session on an NVIDIA host, less on AMD. Present since 0.4.0.

### Security
- **Losing access to an app now ends the sessions already running it (#503).** Removing an entitlement, or setting a library provider to "Only me" or "Nobody", used to take effect at the next launch: a session that was already running kept running and its owner could reconnect to it. Now a session whose owner is no longer entitled to its app is stopped: before the request returns when an admin removes the access, and within about 30 seconds otherwise (a library sync that drops an uninstalled game, a swap into an app revoked mid-swap). That includes sessions on a provider's discovered games. A session whose swap has not finished after two minutes, or was in flight when the control plane restarted, is ended, because the app it runs can no longer be known. A stopped session cannot be reconnected to, even with a token minted earlier. A user still covered by another grant keeps their session. The activity log records how many sessions an admin's change stopped (contract amendment 23).
- **An agent can no longer grow the control plane's memory with made-up restart-scope attempts, an endless policy journal or oversized reports (#504, part of #484).** A restart-scope `config_policy_state` is now checked against the durable attempt it names before anything is cached, so a report for an unknown attempt, for a real one under the wrong grant, or for a real id in another spelling (upper case, braces, no hyphens) is ignored and logged instead of held for the life of the connection. A policy journal inventory is capped at 16,384 entries (64 full pages), and an entry whose attempt id is not spelled as it was issued is refused; either closes the connection and leaves admission blocked, as a malformed inventory does. For each attempt the control plane now keeps a digest and the grant identity rather than the report's error and evidence, so one connection can pin about 64 MiB at most (what its inventory can carry), however many reports it sends. No contract change.
- **Restricting a library provider now also hides the games discovery found for it (#497, part of #484).** Each discovered game kept its own entitlement, so after an admin set Steam to "Only me" or "Nobody", or revoked a user from it, users still saw and launched the games already in their library. A discovered game now needs access to its provider app as well: it disappears from the library and is refused at launch, and comes back when access is restored. Deleting a provider's only app while library discovery is on is now refused (`409 provider_enabled`, turn discovery off first), because the next sync would have recreated it open to everyone. Contract: protocol amendment 22.
- **The control plane now accepts next-session policy state only for an attempt it issued on that agent connection, and a console change that meets a full agent send queue now forces a reconnect instead of being dropped (#498, part of #484).** Before, an agent could report state for any made-up attempt id, and each one in an in-progress phase was held for the life of the connection; such a report is now ignored and logged with its id. A console revocation sent while the agent's 32-slot queue was full was lost until the agent next reconnected; now the control plane closes that connection, and the reconnect delivers the current console config. No contract change.
- **An admin can no longer take over another user's live session (#496, part of #484).** `POST /v1/sessions/{id}/signaling-token` let any admin mint a token for someone else's session and attach to its stream, input included. It now mints only for the caller's own session and answers `404` otherwise, as `control-api.md` already said. Admins can still read and stop any session.
- **"Only me" or "Nobody yet" for a library provider now holds even when the provider app is created after the setup wizard has moved on (#490, part of #484).** The wizard's choice used to be retried for about nine seconds and then lost, which left the provider app visible and launchable for every user. Now the control plane keeps the choice (`202`) and grants it when the app is created, including one an admin creates or marks as the provider app by hand, and the wizard says it will apply once installed. With no choice made, a provider app is still for everyone. A provider now has one provider app: creating or marking a second one is refused (`409`), and so is un-marking the only one while library discovery is on (`409 provider_enabled`, turn discovery off first). Contract: protocol amendment 21, migration 0100.
- **A policy-inventory entry whose `scope` disagrees with its group's now blocks reconciliation instead of reading as terminal history (#488).** A `failed` entry for a known group with the wrong scope was left out of the journal view, so a never-started cancelled attempt for that group could be marked unstarted and its idle-apply hold dropped. Only the authenticated agent can send it; the entry now marks the inventory unknown and blocked, as a mismatched restart-scope entry already did. So does an entry that reports an attempt id the database holds under a different group or scope. No contract change.
- **Revoking a device now reliably ends its live sessions (#489).** The stop no longer runs on the request's context, so a client that disconnects mid-`DELETE` cannot leave the device's sessions streaming. The revoke transaction also locks the device row, so a session launched from that device at the same moment fails instead of committing between the session lookup and the delete and escaping the stop.
- **Re-enrolling an existing host now needs an enrollment token bound to its node name (#487, #491).** A token minted without a name still adds new hosts, but it can no longer take over a host whose agent is offline: before, anyone holding such a token (up to 100 uses, 30 days) could register under an offline host's name, take its identity and lock the real agent out. Re-adding a known machine: fill in its name in Admin → Fleet → Add host, or forget the host first. Contract: protocol amendment 20.
- **The first-admin bootstrap no longer hands admin to whoever registered the configured email first (#485).** When no admin exists and an account with `BOOTSTRAP_ADMIN_EMAIL` is already registered, the promotion now sets that account's password to `BOOTSTRAP_ADMIN_PASSWORD` and revokes its tokens, so only the operator's credential reaches the new admin. Before, the account kept its own password and sessions.
- **The node agent refuses a session id that is not a single path component before it names the session's audio socket directory, and the recovery actor refuses a dump record whose `name` is not its own file's (#481).** Both values build file paths. The control plane only sends UUIDs, and the dumps directory is owner-only, so neither is known to be reachable today; this closes them anyway, like the udev export already did.
- **A streamed game can no longer take the screen from a console session on a rootful Docker or Podman host (#464).** A streamed app now gets each render node and each card node mknod-only: the GPU still enumerates (radv and gamescope need the card node to exist) but the card never opens, so a console session started later still gets DRM master (measured on Docker 29.8.1 and Podman 5.8.4). NVIDIA hosts (the container toolkit grants the card read-write whatever is asked) and rootless engines (no device cgroup) cannot enforce this and keep today's grant: there the console holds the display by starting first. `console_card` now says which case the host is in, and the runtime journals and logs `token=app-card-nodes-openable` wherever a streamed app's card opens. A host with no NVIDIA GPU whose agent lists no DRM node now refuses a streamed GPU launch, naming why, instead of granting the whole `/dev/dri`. The per-engine table is in `docs/configuration.md`, "Streamed sessions beside a console".

### Internal
- **CI now runs the node agent's live WebRTC tests (#571).** Pull requests that touch `node-agent/`, `deploy/Dockerfile.vulkan`, `deploy/patches/`, `deploy/pins.env`, `deploy/toolchain-hash.sh`, `.github/workflows/agent-live.yml` or `.github/workflows/images.yml`, and a nightly run on `develop`, run the Rust suite in the published toolchain image, where the takeover tests and the #564 leak test run instead of skipping; there, a test that cannot run fails the job. No behaviour change.
- **A test now guards the lock order #271 said was inverted (#271).** A launch's placement recheck and a host's capacity report both lock the host row before its GPU rows, so that pair cannot deadlock each other. It covers that pair only: a launch can still deadlock with a library scan report (#553). No behaviour change.
- **The RH-07 acceptance map records the AMD rootless runs of 2026-10-11 and their fixes (#502).** A console update passes on rootless Docker, and on rootless Podman with the branch build that carries the #543 fix. The bench check that found less even frame callbacks reads clean since #544. Stories 2 and 15 are met again.
- **The RH-07 acceptance map is closed out.** It now records the direct-display console proofs on rootful Docker and rootless Podman, the fixes for every defect it listed as open, and the accepted gaps that remain; those runs are tracked in #502. The compositor pin's live exercise is recorded as done.
- **The failed-scan log test from #534 no longer fails now and then in CI (#534).** It checked that the whole log line did not contain the appid `730`, but the line also carries random scan and host ids and a timestamp, which contain those digits about one run in 75. It now checks every attribute of the record for the appid except the timestamp and the two random ids, and the whole line for letters-only markers that cannot occur in an id or a timestamp. A test-only change; the logs are unchanged.
- **The node agent's runtime helper tests no longer run close to the file-descriptor limit (#295).** Each `engine.client()` in the suite built its own tokio runtime (a thread, an epoll descriptor and eventfds), 378 of them per run, so the suite failed at `ulimit -n 256`; the tests now run their clients on one shared runtime and peak open descriptors halve. The runtime crate gains a `RuntimeClient::with_handle` for this, built only for tests (the `test-support` feature); the agent behaves as before.
- **`make test-db` no longer leaks a Postgres volume per run, and a killed run can no longer leave its Postgres running; the first test package can no longer hit Postgres's one-time init server (#205, #270).** The ephemeral Postgres's anonymous data volume (the official `postgres` image declares a `VOLUME` for the data directory) now goes with the container on every removal, and the next run removes a container or network that carries this tool's owner label only when that label names a dead owner in this pid namespace — one sentence: no pid namespace apart from this one, and no pid that has a process, ever loses resources. So a run killed hard (SIGKILL, which bypasses the exit trap) is cleaned up with its volume by its successor, while a live run — concurrent in one worktree, in another, or inside another pid namespace's container, or imitating another's name shape — is never touched; the same `-v` removal of the data volume and the same TCP readiness gate (`pg_isready -h 127.0.0.1`, which only the final server answers; the image's temporary init server listens on the Unix socket only) now also cover `make validate`, the apitest harness, and the devtools verify stack's healthcheck. Leftovers from before the owner label existed, and an orphan whose pid number some other process now occupies, are not swept automatically (`make reset` remains the manual sweeper for those). The readiness wait stays bounded and still reports a clear failure if Postgres never comes up.
- **The recovery actor's start-check tests no longer fail now and then in CI (#523).** The tests read the start's log lines through a per-test `tracing` subscriber, which can lose a line when parallel tests register the same log callsite as it appears; one process-wide subscriber, installed before any test logs, keeps them. A test-only change: the actor logs the same lines as before.
- **The agent-socket tests pass on a fresh database (#510).** Three typed-agent tests in `internal/agentws` failed whenever the test database had never held a control-plane boot row; the test fixture now seeds the row that the control plane writes before it admits any agent. Test-only, no product change.
- **The pull-deadline test flaked under a full parallel `cargo test --workspace` on a loaded
  machine (#463).** It raced a fixed server-side sleep against the client's own deadline and
  asserted a fixed wall-clock bound; the fixture now blocks on an explicit release signal
  instead of a timed sleep, and the elapsed-time assertion is gone. A few sibling timing tests
  in `images::tests` shared the same too-tight bound on a non-blocking call and got a generous
  one.
- **The API contract test harness pins `golang.org/x/net` v0.55.0 (#480).** It was on v0.50.0, which carries six published vulnerabilities (one critical). The harness is contributor tooling, not part of any image, and its use of the module is indirect.

## 0.4.1 — 2026-10-04

### Added
- **Seed-managed installs can set the node agent's own settings (#448).** Set them on the seed,
  such as `QUASAR_APP_MOUNT_ALLOW` for host folders apps may bind, or change them later with
  `quasar-recovery reconfigure`, which re-creates only the node agent. Settings the install
  manages are refused. See "Agent variables" in `docs/configuration.md`.
- **The console mode page says more about a black picture in a virtual machine (#414).**
  With an NVIDIA GPU passed through, the virtual machine's own boot screen is black too, so
  the cause is the card's hand-off rather than Quasar; the page says so and what to use instead.
- **The Podman page explains a console unreachable from the network (#416).** When Docker
  runs on the same host, it can drop rootful Podman's forwarded traffic, so Quasar answers
  only on the host itself. The page and the troubleshooting guide give Docker's one-line
  fix and how to check it.
- **A readiness check says whether Quasar came back after a reboot (#412).** On Podman and
  rootless Docker, `engine_restart_on_boot` passes once a reboot shows the engine started
  Quasar again, fails if the node agent only came back much later, and names the host
  preparation that fixes it. Before the first reboot it reads `unknown`.

### Fixed
- **A KDE console session's resolution pick no longer snaps back (#447).** The compositor's
  follow-the-window fallback stays quiet while the desktop speaks wlr-output-management, so a
  stale frame at the old size during the switch is not read as a request to go back.
- **Docker install commands separate the recovery image from `seed`.** Both the
  first-machine and GPU-host examples now include the missing space so Docker runs
  the seed command instead of trying to pull a `quasar-recoveryseed` image.
- **In console mode, the desktop's display settings list the monitor's real modes, and
  picking one changes the monitor (#445).** The compositor now advertises every resolution
  and refresh rate the connected display supports and takes a choice through the standard
  output-management protocol; the node agent moves the monitor and the picture to that mode
  with the app still running, and the session reports the mode it runs at. Works with the
  XFCE desktop image; KDE and Steam follow in a later release.
- **`make test-engines-build` no longer leaves `.diagnostics` owned by root (#442).** The
  suite binary and its directories now belong to whoever ran it, so a later `make verify`
  passes. `bench_run.sh` now says when it cannot write its output directory, and how to fix it.
- **A host's Settings page fits a phone screen (#444).** Its two columns now stack instead of
  squeezing the settings to a sliver beside the host card.
- **A stale file at `/dev/i2c-N` no longer stops console mode turning on (#443).** On a
  rootless engine the recovery actor now skips, and logs, an i2c entry that is not a device,
  so console mode turns on and only monitor control goes without that bus. The `console_ddc`
  check says how to clear it.
- **Console audio survives a reboot, and host preparation can restart PipeWire on Fedora
  CoreOS (#433).** The desktop user's PipeWire now starts with their session, so the
  console-audio socket is back after a reboot. Host preparation restarts it through
  `runuser`, which also works on uCore.
- **The host readiness card files the engine and console mode checks in their own groups (#437).**
  The engine checks now sit under Container runtime, and console mode's display, audio and
  monitor control under a new Console mode group, instead of under Other.
- **The Console page's input-device table stays inside its card (#436).** A long device path
  is shortened with an ellipsis, and hovering it shows the whole path. On a phone the page's
  two columns now stack instead of squeezing the settings to a sliver.
- **A web test of the trace viewer no longer fails at random (#427).** It hovered the chart
  before the chart had loaded; it now waits for it.
- **The image-reference test runs again, in `make verify` (#415).** It checked the whole image
  contract against a stand-in Docker that knew only the older checks, so it had been failing
  unnoticed; it now checks only which image reference is pulled and inspected.
- **A local console starts at the monitor's own resolution and refresh rate (#422).** With no
  mode configured and streaming off, the console app now opens at the mode the display runs (for
  example 3840×2160 at 60 Hz) instead of 1920×1080 at 60. A streamed console keeps the app's
  defaults unless you pick a mode, and "Preferred" can be chosen again after picking another mode.
- **Console mode grabs a keyboard, mouse or controller plugged in during a session (#421).**
  With **Input devices** on auto, a device that arrives mid-session is now taken within
  about a second, and one that is unplugged is released. Before, only the devices present
  when the session started were grabbed. A device listed by path is taken when it appears.
- **Rootful Podman brings the node agent back after a reboot with no extra host step (#439).**
  A reboot empties `/run`, and Podman would not start the agent without its runtime
  directory. The recovery actor now has the engine make it at every start, then starts the
  agent. The quick start and **Add host** no longer ask for a `tmpfiles.d` line.
- **Read-only mounts stay read-only on Podman, all the way down (#410).** Podman made only
  the top of a read-only mount read-only, so a disk mounted inside it stayed writable. Quasar
  now asks Podman for a mount without the submounts and checks it. On Podman, a disk mounted
  inside a read-only catalog mount is therefore not shown in the app.
- **Podman older than 5.1 is refused up front (#424).** Podman before 5.1 can't change a
  container's restart policy, so updates failed on it. The quick start and **Add host** now
  stop before pulling anything and name the version, and the host's `runtime_engine` check
  reads it as unsupported. Ubuntu 24.04 ships Podman 4.9.
- **Podman no longer starts a session with a missing bind source (#426).** Podman makes a
  missing bind source on the host instead of refusing the container. Quasar now checks the
  source first and refuses the launch, as Docker does, and nothing is created.
- **Relaunching an app straight after stopping it no longer asks for an operator (#434).**
  While the previous session is still shutting down, the launch now says so and names that
  session, so trying again in a moment works. If it has only just stopped, the launch waits
  briefly for its cleanup instead of reporting that the home needs operator review.
- **Steam starts on an NVIDIA host without CDI (#413).** On a rootful Docker that passes the
  GPU with `--gpus`, Steam no longer exits at its GPU check with "Vulkan loader failed".
- **Console audio through Host PipeWire works straight after host preparation (#433).**
  `prepare-host.sh --console-audio-user USER` now restarts USER's pipewire-pulse when it
  writes the drop-in and USER is logged in, and otherwise prints the restart command. The
  `console_audio` check now says when the console-audio socket is missing, and why.
- **Missing cover art is fetched again (#441).** If the artwork cache is lost, for example
  when a database is restored into a fresh install, the artwork job now fetches the missing
  images again from the reference it already has. An admin's chosen art stays locked. An
  uploaded image can't be fetched again, so the log asks for it to be uploaded once more.
- **A changed homes root takes effect (#418).** After `quasar-recovery reconfigure
  QUASAR_HOME_ROOT=...`, the host switches to the new root and sessions start again. Existing
  homes follow to the same path under the new root, so move their files there first or players
  start with fresh homes.
- **A stopped Quasar service stays stopped on Podman (#425).** Podman restarted a
  crash-looping service, such as a failed control plane, after Quasar had stopped it. Quasar
  now disables a service's restart before stopping it and checks that every stop holds.

## 0.4.0 — 2026-10-02

Quasar 0.4.0 makes a first deployment much simpler. You paste the quick start's stack
into Docker, Dockge, Arcane or Unraid, or run its command, and one seed container
installs Quasar and keeps it running. From then on, updates are applied from the
console, and one that fails its checks is rolled back automatically.

Underneath, this is a major rearchitecture of how Quasar runs. Quasar no longer drives
the Docker CLI or Compose: the control plane and node agent talk to the container engine
through its API, and each machine's recovery actor owns its services. That is what lets
one release run on Docker or Podman, rootful or rootless, with a least-privilege agent.

### Upgrading
- **v0.3.0 and earlier are not updated in place.** Install fresh with the quick start, then restore your old database dump into it (see Upgrading in the docs). From 0.4.0 on, updates are applied from the console.

### Added
- **Owned installs.** One seed container installs Quasar and keeps it running. Updates are applied from Fleet ▸ Releases, and an update that fails its checks is rolled back automatically (#358–#366).
- **Docker and Podman, rootful and rootless (RH-07).** Rootful Docker and Unraid are supported. Rootless Docker and rootful or rootless Podman are experimental on any Linux (#390–#408).
- **Least-privilege node agent.** NVIDIA GPUs are passed by CDI, input uses the host's own device nodes (no `mknod`), and the device rules ship as plain files you can read (#399, #401, #402).
- **Console mode on owned installs.** Play on a monitor attached to the host, including on rootless engines with PipeWire audio (#395, #407).
- **Add host in one line,** or as a seed stack for Dockge or Arcane (#359).
- **Host readiness.** Probe-based checks say what is missing and how to fix it, and a failing check blocks only the launches it affects (#253–#264).
- **Per-GPU codecs.** Each GPU advertises the H.264, HEVC and AV1 it has proven, and Auto picks the GPU with the best codec (#300–#306).
- **App placement and managed images.** You choose where apps may run, Auto picks the hardware, Steam templates are prepared ahead of time, and image cleanup is explicit (#334–#346).
- **Stable and edge documentation,** with a version switcher.

### Changed
- **New owned installs follow the stable release channel** (#409).
- **The quick start names `:latest` image tags,** and the seed pins them to exact digests on the first install (#440).
- **Installing never asks you to download and run a script as root.** The docs are organised by platform and are about 40% shorter.
- **The node agent talks to the container engine through its API** and no longer needs a `docker` or `podman` executable (#239).
- **Dependencies updated;** Go 1.26.

### Fixed
- **Stream audio no longer turns robotic after about 40 minutes,** and game audio is no longer resampled twice (#351).
- **Steam no longer swaps the X and Y buttons,** an unrecognised controller is no longer scrambled silently, and mouse-wheel scrolling is no longer inverted (#348, #350).
- **On rootless Docker, the gamepad reaches the game** (#428).
- **An update interrupted by a reboot no longer leaves a host down** (#438), and an interrupted image pull can be retried (#429).
- **The first session on a new NVIDIA host no longer crashes the node agent** (#388).
- **AMD hosts get a clean picture on the default Vulkan encoder** (#272, #281).
- **Many smaller fixes** to readiness, reconnects, removing and re-adding hosts, Steam preparation and artwork (#255–#292, #378–#389).

### Security
- **Session input stays inside the session.** The compositor takes the session's virtual keyboard and mouse exclusively, so the host no longer also receives a player's keys, and the virtual keyboard no longer offers keys the host acts on (power, sleep, SysRq).
- **A console session owns its own virtual terminal,** so keys typed in it never reach the host's login prompt (#407).

### Known limitations
- **Podman (experimental):**
  - Podman 4.9 (Ubuntu 24.04) can't change a restart policy in place (#424).
  - A crash-looping service can restart after an explicit stop (#425).
  - A missing bind source is created rather than refused (#426).
  - Rootful Podman needs one `tmpfiles.d` line so `/run/quasar-agent` exists at boot (#439).
- **NVIDIA without CDI:** the rootful `--gpus` fallback can't run Steam's Vulkan on a CUDA-only host. Use CDI (#413).
- **Rootless Docker:** home files are owned by a subordinate UID on the host. This is harmless, and readiness notes it.

## 0.3.0 — 2026-09-13

### Added
- **Updating is checked before it starts, put back when it fails, and honest about what it
  skipped** (#185: #186–#190, closes #184; migration 0083; protocol amendment 9). Every target on
  Fleet ▸ Releases now carries a **preflight**: is the updater reachable (with the three-way
  "socket volume not mounted / updater not running / updater not answering" diagnosis), does it
  see the stack directory, was the container started with the same compose files the updater will
  recreate it with, do the release's images resolve at the registry, and — for a host — is the
  agent's health port answered by that agent. A failing check makes the target `preflight_blocked`
  with the fix named on the card; the fleet Update is refused while the control plane is blocked,
  and a blocked host is skipped and named. A host's checks are its own readiness checks (Hosts
  tab ▸ Updates). When a host's new agent container fails its health wait, the **updater restores
  the previous digest itself**, the result carries the failed container's last log lines, and the
  history shows an automatic revert beside the failed apply (ADR 0004); the restored agent adopts
  the apply that replaced it and relays its final state, found on the live gate. A run that skipped a host
  that was behind ends **`succeeded_partial`**, the banner says which host and why, and **Retry
  skipped hosts** starts a plain fleet apply linked to the first run.
- **Quasar can install its own updates** (#122, migration 0081). Settings ▸ Platform updates
  ▸ "Install updates automatically", off by default. When it is on, a detected release is
  applied without a click — the control plane first, then every eligible host, through
  exactly the fleet run the Update button starts. **A release that changes the database is
  never installed this way**: that is the one case where the control-plane step still empties
  the instance first, so it waits for a person. Everything else rides through with sessions
  still streaming (#128/#153), which is what makes this safe to leave on. There is no second
  schedule to configure — an automatic update happens when release detection next runs, so
  that job's own schedule is the window. An automatic run is **never forced**: "Update now"
  is an operator agreeing to end live sessions, and there is no operator. A failed automatic
  run stops that **release**, not the feature — a newer one is still installed, and applying
  the failed one by hand clears the block, so one flaky host cannot end automatic updates for
  an instance. What a pass did, or why it did nothing, is in the detection job's run summary,
  and a run started this way is marked in Fleet ▸ Releases. Contract: `quasar-protocol`
  amendment 8.

- A **beta release channel** (#121). Admin ▸ Fleet ▸ Releases now offers a third
  channel between stable and edge: beta lists the same tagged releases stable
  does **and the prereleases among them**, so a release candidate can be applied
  from the console through exactly the path a stable release takes. Beta stores
  no releases of its own — a prerelease was already detected and cached, stable
  simply hides it — so switching to or from it re-detects nothing and writes
  nothing (migration 0079 widens one `CHECK`). Two rules come with it. Ordering
  on beta is **SemVer precedence**, not publication order, because an rc cut from
  `develop` and a patch cut from `main` arrive out of version order
  (`0.2.0-rc.2` < `0.2.0` < `0.2.1-rc.1`; `0.3.0-rc.9` < `0.3.0-rc.10`). And
  **leaving beta never rolls an instance back**: a release whose version orders
  below an installed prerelease at the same schema version is not offered on any
  channel, so an instance on `0.3.0-rc.1` that switches to stable waits, showing
  `no_release`, until `0.3.0` ships. Contract: `control-api.md` §Platform-release
  beta channel (amendment 3). Operator guide: `docs/upgrading.md` "Release
  channels".
- Quasar can now tell you a release is available without you looking at the
  console (#123, migration 0080). **Fleet ▸ Releases ▸ Notifications** takes a
  webhook URL and POSTs one message when the detector finds a release this
  instance could move to; the body carries `text` and `content` alongside the
  structured fields, so a Slack, Discord or ntfy incoming webhook renders it
  with no adapter in between. A **Send test** button exercises the URL before
  you switch it on, and records nothing, so it can never use up the one
  notification a real release gets. An optional signing secret
  (**Secrets → Release notification signing secret**, or
  `QUASAR_PLATFORM_RELEASE_WEBHOOK_SECRET`) adds an HMAC-SHA256 signature over
  a timestamped body for a receiver you wrote yourself; Slack, Discord and ntfy
  authenticate by URL and need none. The same release is never announced twice,
  a fresh install announces at most the one release it could take rather than
  its whole back catalogue, and a refused webhook is a line in the detection
  job's run summary — it never fails detection or holds back the banner.
  Delivery is `https` only, follows no redirect and refuses any host resolving
  to a loopback, private or link-local address, so it cannot become a probe of
  your own network; a LAN receiver therefore needs a public https endpoint in
  front of it. `docs/upgrading.md` "Release notifications".
- Platform releases can be signed, and the updater can verify the signature
  (#120). A release may now publish a second asset,
  `platform-release-manifest.json.sig`: a detached ed25519 signature over the
  release manifest's exact bytes, which covers every component image through the
  digests the manifest already names. Hosts check it as a second gate beside the
  registry-namespace allowlist, fetching the manifest and signature themselves so
  a signature can never be supplied by the same party as the digests, and
  refusing an apply whose signed manifest does not name the digests being asked
  for. **Both halves are off by default and nothing changes for an existing
  install**: publishing signs only once the `QUASAR_RELEASE_SIGNING_KEY` secret
  exists, and hosts verify only once `QUASAR_UPDATER_SIGNATURE_MODE` is set to
  `verify` or `require`. `verify` refuses a bad signature but accepts an unsigned
  release, so a fleet can be configured before the first signed release exists;
  `require` closes it. Several trusted keys at once make a key rotation a period
  rather than a flag day. Operator procedure, including the CI secret to create
  and how to rotate: `docs/upgrading.md` "Signing platform releases"; knobs in
  `docs/configuration.md`; decision record in `docs/adr/0003-release-signatures.md`.

### Changed
- A fleet update no longer empties the whole instance before it updates the control
  plane (#153). That drain existed because a control-plane restart used to end every
  session; #128 removed that, so a release carrying no database migration now takes the
  control-plane step with sessions still streaming through it, and only each host's own
  sessions end as that host is updated. A release that **does** carry a migration still
  drains the fleet first — the held session's row is read back by a binary that has just
  migrated the database under it, and no migration was ever written to survive that. The
  confirmation says which of the two you are about to do — and it reads a `migrates` flag
  the server now serves, rather than working it out itself — and the fleet is still cordoned
  for the whole run either way. "Update now" on a migrating release now **stops** the
  instance's sessions and waits for them to be gone, instead of skipping a wait that since
  #128 nothing else would have satisfied. Even a non-migrating step gives a launch already
  in flight a moment to land, because that is the one session a restart still loses. "Update now" on a migrating release now **stops** the
  instance's sessions and waits for them to be gone, instead of skipping a wait that since
  #128 nothing else would have satisfied. Even a non-migrating step gives a launch already
  in flight a moment to land, because that is the one session a restart still loses.
  Contract: `quasar-protocol` amendment 6.
- **The audit log names the things it is talking about** (#172). Every row served by
  `GET /v1/admin/activity` now carries a `names` map — id to display name — covering both
  the row's target and the identifiers inside `details`, so a `session.launched` entry that
  used to read `session 85d0b6a9` over `{"app_id": "8b1116c8-…", "host_id": "4daeaa27-…"}`
  now says *Steam* and *gpu-test*. The ids are unchanged and still shown in full in the
  expanded readout and the CSV: an id is what you paste into a query, a name is what tells
  you what you are looking at, and the log now carries both. Resolved at read time, like
  `actor_username`, so a rename shows the current name; where the entity has been deleted
  the name the emitter stamped at write time is served instead, which is what lets a
  `user.deleted` or `app.delete` row still say *whose* account or *which* app. Deleting a
  user now records the username for exactly that reason. On the page: the Target column
  shows the name, the Detail column shows the mock's `key=value` summary
  (`app=Steam host=gpu-test`) instead of a repeat of the action, the expanded pane opens
  with a plain-English sentence, and the action labels behind it were rebuilt from the
  actions the server actually emits — nine of the old ones named actions that no longer
  exist. CSV export gains a `target_name` column beside `target_id`.
  Contract: `quasar-protocol` "Audit-log names" amendment (additive, no migration).

### Fixed
- **A `429` from the control plane no longer reads as a second, unrelated fault** (#199). When an
  agent's saved node secret belongs to a control plane that has never seen it, a run of refused
  registers trips the enrollment-failure limiter and the WebSocket upgrade is refused — and the
  agent logged that as a bare `agent connection failed: ... HTTP error: 429 Too Many Requests`,
  with nothing tying it to the refusals above it. It now explains the 429 as the consequence it
  is, under its own `cp-connect-rate-limited` token: ten refused registers with no minute's gap
  between them trip it, it lifts a minute after the last refusal, the agent is admitted again on
  its own backoff, and the fault to act on is whatever the refusals reported. The line also names
  the other thing that answers 429 — more than ten handshakes in flight from one address, which a
  fleet behind one NAT can do on a simultaneous reconnect, and where there will be no refusals
  above it at all. A rate-limited upgrade is also no longer counted as a
  registration failure once the agent is already reporting unhealthy, so the 429 cannot overwrite
  the real reason in `/health`. The limiter itself is unchanged: an unknown `node_name` answers
  `host_not_found` where a known one answers `auth_failed`, so exempting it would make `/agent/ws`
  a free node-name enumeration oracle.
- **Restarting the control plane mid-update no longer fails the update, and a long verdict no
  longer strands one** (#202). An apply waiting for its host's agent to come back read a
  shutdown as the host never coming back: the attempt was written `timeout`, which is terminal,
  so the next boot could not resume it — and in the unattended lane a failed release is
  suppressed, so two restarts in a row quietly blocked automatic updates until an admin applied
  by hand. The wait now happens before the request id is minted, so a shutdown leaves the
  attempt where the next boot's adoption picks it up — provided the control plane is back
  inside the apply's own 15-minute deadline; a longer outage still expires it, as it does any
  waiting attempt. Separately, an attempt's `output` column refuses an oversized value, a
  half-a-character one, or one carrying a NUL, rather than truncating it — so a verdict whose
  8 KiB tail began mid-character, or whose last log lines held binary, could not be written at
  all and the attempt hung to its 15-minute deadline; every writer now bounds the output, and
  the four places that spell the 8192 out are pinned to the migration by a test. A failed **revert** also stops borrowing an
  apply's wording: the updater does restore, but the build it puts back is the one the revert
  was leaving, and no automatic revert is recorded in the history.
- **A fleet update that only moves hosts no longer risks leaving one out of scheduling**
  (#200). The instance-wide cordon a fleet run takes belongs to its control-plane step, so a
  run whose control plane was already on the release took none and recorded nothing — while
  the host step it drove still cordoned the host it was about to recreate, leaving the
  restore to the run that held no record of it. The returning agent's registration masked
  it: a host whose update was refused **before** any recreate (`updater_absent`, a busy
  updater, a rejected image namespace) has no agent going away and no registration coming
  back, and stayed `draining` with nothing that knew to lift it. Such a run now records and
  takes the cordon for each host as it reaches it — one host, not the fleet — so the run's
  own finish lifts it, and a control plane that dies mid-run leaves a requirement the next
  start finds and settles.
- **Re-enrolling a machine that was enrolled to another control plane now works on the
  first try** (#199). The node secret minted by the earlier control plane lives in the
  agent's `quasar-agent-data` volume, which survives a re-run of the installer, and the
  agent presented that secret in preference to the enrollment token the operator had just
  pasted. The new control plane had never seen the node, so it answered `host_not_found`
  forever — with a message ("use enrollment_token to enroll first") naming the very thing
  the operator had already done — and ten rejects inside a minute then added a `429` that
  read like a second, unrelated fault. Two changes: the agent, refused with
  `host_not_found` while holding a saved secret, registers **again with the configured
  enrollment token** (once per reject, so a control plane that is merely mid-restore still
  gets the saved secret offered on the attempt after); and the refusal now names the
  credential it refused rather than the remedy the operator had already applied — with no
  token configured the agent names the stale secret's path and how to reset it instead of
  looping silently. The `429` needs no separate fix: a working re-enrollment now costs one
  reject rather than ten. The enrollment-failure budget deliberately still counts this
  refusal, because an unknown `node_name` answers `host_not_found` where a known one
  answers `auth_failed`, and an uncounted miss would make `/agent/ws` a free node-name
  enumeration oracle. `deploy/enroll-host.sh` gains `--reset-identity` /
  `QUASAR_RESET_IDENTITY=1` (clear the saved identity and enroll from scratch) and
  `QUASAR_PROJECT` (the compose project name, which namespaces the identity volume and so
  selects which saved identity an install uses), says when an identity volume is already
  present rather than silently reusing it, and its `--help` now states that
  `--pinnedpubkey` needs `-k` on a self-signed control plane — alone it fails with
  `self-signed certificate (18)` before the pin is ever checked.
- **A re-enrollment now saves the certificate pin of the control plane it actually joined**
  (#199). The pin file beside the node secret was only ever overwritten for an operator-driven
  `CONTROL_PLANE_FINGERPRINT` rotation, so a host that re-enrolled onto a *second* control
  plane kept the *first* one's fingerprint: it connected only while the enrollment string was
  still in its environment, and was stranded the moment that was removed — which is what the
  docs tell operators to do once enrolled. A register that mints a node secret now refreshes
  the pin, because it replaces the identity the old pin belonged to and the new pin has just
  verified a real handshake. A reconnect still never re-learns a pin, and neither path follows
  a symlink at the pin path.
- **A failed update no longer promises a rollback nobody tried — or denies one that ran**
  (#201). The failed-attempt panel on Fleet ▸ Releases carried one fixed line, *"the host is
  still running whatever it had; nothing was rolled back for it automatically"*, written before
  the updater restored anything itself. Since ADR 0004 that is false for every failure past the
  health wait, and a timed-out host is running neither build reliably. The line is now derived
  from the failure: a rejected or un-pulled release says the host is untouched, a container that
  did not come up says the updater puts the previous build back itself, a timeout or an updater
  that stopped answering says what is running there can only be read on the host — and a reason
  this build does not recognise says nothing at all.
- **An update whose host never came back now says where the verdict is** (#201). When a host's
  new agent fails its health wait *and* the updater's automatic restore fails too — one squatted
  health port does both — no agent is left to relay the updater's result, so the attempt could
  only expire on its deadline and the console reported `timeout` with an empty output for a
  double failure the updater had already diagnosed on the host. A timed-out host attempt whose
  agent is not connected now records what that shape means and the exact command to read the
  updater's own verdict there, request id included. It distinguishes three cases, because the
  attempt row does: one that expired before the release was ever sent says so rather than pointing
  at a result that cannot exist; one that was acked and then went silent says the control plane
  cannot tell whether the updater received it, gives the read anyway, and explains that a 404
  there means it never did; and one that got further names the double failure as the likeliest —
  not the only — reading. `docs/upgrading.md` carries the same recipe.
- **A busy Docker host no longer makes the agent report its own container runtime as
  unresponsive** (#194). Every container-runtime command the agent runs had its output
  read only after the child exited, so a command printing more than one pipe buffer's
  worth of output blocked in `write(2)`, never exited, and was killed at the 30 s deadline
  with "container runtime unresponsive" — blaming a daemon that was answering that same
  command in hundredths of a second. The buffer is 8 KiB rather than 64 KiB on a host whose
  root uid has exhausted its pipe-page quota, which dozens of running containers will do,
  and a bare `docker image inspect`'s JSON clears 8 KiB: an external reporter's agent burnt
  30 s on every reconnect failing to reconcile one catalog image, and before #191 that cost
  it its registration. Both pipes are now drained while the command runs — the capture cap
  discards the excess instead of stalling the writer — and the deadline stays hard even when
  a process that inherited the pipe outlives the command it came from.
- **A reconnecting agent no longer replays every updater result it has ever seen** (#193).
  On each reconnect the node agent re-emitted a `release_state` for every result file in
  the updater's results directory, including the control plane's own steps (written to
  the same directory, never applied by the agent), and the control plane answered each of
  those with a "names another host's attempt" warning — five per reconnect on a stack
  with a few fleet runs behind it, drowning the warning that check exists to give. The
  replay stays, narrowed to this agent's own results that are still live or finished
  within the last two hours; a non-terminal result is always replayed, and a result whose
  age cannot be read is kept rather than dropped. Nothing is deleted.
- **An agent on a host whose Docker daemon answers slowly can register again** (#191). The
  agent opened its WebSocket to the control plane first and only then ran the two
  container-runtime probes `register` needs (the image reconcile and the install-mode probe,
  each `docker inspect` bounded at 30 s). The control plane gives a fresh connection 15 s to
  send `register`, so on such a host it closed the socket before `register` was written, the
  agent logged "connection reset without closing handshake", reconnected, repeated the same
  probes, and never came back. Found live by an external reporter straight after a successful
  control-plane update; the host showed as down with the agent container running. The probes
  now run before the socket is opened, the agent warns (`register-prep-slow`) when they took
  more than 10 s, and the control plane's log names the handshake timeout in words instead of
  a bare `i/o timeout`. The cost: the probes now run on every dial attempt, including while
  the control plane is down, so a reconnect loop on a slow-runtime host is slower than
  before rather than impossible.

- `docs/upgrading.md` "Adding it to an existing install" no longer leaves the control plane
  without the updater's socket. Step 3 brought up only the updater; the compose file also
  mounts its socket volume into the control plane and the node agent, and a container
  created before the volume existed keeps running without the mount, so the console said
  the updater was not installed for the control plane while the agent reported it present.
  The step now recreates all three. The same page gains a "before applying" check for the
  agent's health port: since #152 an updated agent refuses to start when `127.0.0.1:9091`
  is already taken on the host, which an older agent tolerated, so a release apply is the
  first place that shows.
- **`redeploy.sh` no longer reports a deploy healthy on evidence it never saw (#177).**
  Host readiness and the codec plan were initialised to `ok` the moment the node-agent
  log came back non-empty, *before* anything looked for a verdict — so a log carrying no
  readiness verdict at all summarised as a confident `result=OK`, and so did a log with
  no agent logs to read. Worse, the verdict the agent emits mid-provision (`no failures;
  N check(s) are being remediated automatically and are not usable yet`) was missing from
  the classifier entirely, which is the commonest first-boot redeploy there is. Absence
  of evidence is now its own state: the summary reports `readiness=unverified` /
  `codecs=unverified` and downgrades the result to `WARN`, the mid-provision verdict is
  classified and reported as `PROVISIONING`, and only the agent's own all-clear earns an
  `ok`. The verdict is polled for on the same bounded 30s budget the registration check
  already uses, over a deeper log tail, so a verdict that simply had not landed yet is
  not mistaken for one that never will.
- **A fleet run that cannot put the fleet back into scheduling now leaves a recovery
  requirement the next start acts on (#176, migration 0084).** The terminal state is
  written before the cordons are lifted, and `ActiveRun` selects only non-terminal runs —
  so an uncordon that failed, or a process that died in that window, left hosts
  `draining` with a single ERROR line as the entire record and nothing that would ever
  look again. Whether a run's scheduling changes were proven undone is now recorded
  (`platform_apply_runs.cordons_restored_at`, not served), and the control plane sweeps
  the unfinished ones once at start: bounded, idempotent, and still putting an admin's
  own cordon back rather than lifting it. A failure that persists stays outstanding for
  the next start instead of being swallowed.
- **A migrating fleet update can no longer run its migration on a session count it
  never read (#175).** `FleetNonTerminalSessions` answers a failed read with
  `(0, error)`, and the wait before the control-plane step was written against the
  count, so a database error at the wrong moment read exactly like "the fleet has
  drained". Three places could take it: the first count returned `true` outright
  ("the count is advisory"), the recount after a forced drain assigned the zero
  before the error was looked at, and the drain poll did the same and then re-tested
  its own loop condition against it. Past that wait the database is migrated, and
  every migration in this repo was authored assuming no session was live. An
  unreadable count is now held distinct from zero, only a read that *succeeded* and
  said zero lets the step proceed, and a store that never answers ends the attempt
  as `timeout` within the existing deadline rather than as a migration over live
  sessions. A transient failure still costs a healthy run nothing.
- **The install page's compose template is no longer stale.** `deploy/docker-compose.yml`
  gained the release-webhook, agent health-address and updater signature knobs without
  `npm run compose:sync` being re-run, so the quick-start page handed operators a compose
  file missing knobs the running stack expects — and the `site` CI job failed on every
  pull request against `develop`, which is what surfaced it.
- **`make up` no longer crash-loops a fresh local stack.** The local dev overlay defaulted
  `BOOTSTRAP_ADMIN_PASSWORD` to `local-dev-admin` against username `admin`, and the
  password policy refuses a password containing its own username, so the control plane
  died at boot on every new worktree. Contributor-facing only; no released image was
  affected.
- **A desktop app created in the admin console now launches** (#171, migration 0082).
  Every app made in the console against a managed desktop preset (KDE, XFCE) failed in
  seconds with `app_exited_early`; the app container's own log said
  `software Vulkan renderer detected`. The image's launch requirements -- `gpu`,
  `no_new_privileges`, `systempaths_unconfined` -- live on the image catalog entry and
  reached an app row only when the library provider created the app; the managed preset
  deliberately carries none of them, and the console's editor wrote `gpu: false` for
  every new app while believing the flag inert. It is not: the agent passes the GPU into
  the container only when it is true. The control plane now stamps the managed image's
  declared values onto the app on every create or edit that touches its spec or preset,
  and migration 0082 applies the same rule to existing rows. Hand-made presets,
  preset-less apps and provider-created apps (whose values the provider copied at install)
  store exactly what they are sent, as before. The `deploy/README.md` paragraph telling
  operators to copy the three values by hand is gone.
- A `session.failed` audit entry now names its `app_id` (#171). The row carried the host,
  the failure code and the state detail but not the app, so a failed launch could not be
  matched to its app from the audit feed; `session.launched` already carried it. Additive.
  Contract: `quasar-protocol` "session.failed app_id" amendment (additive, no migration).
  The audit page's name resolution already covers `details.app_id`, so the row shows the
  app's name beside it.

- A fleet update no longer fails because a host was offline (#169, #170). Found by a
  real update on hardware: a live 0.2.3 -> 0.2.5 fleet apply failed at its first host
  and stopped, leaving the rest of the fleet unattempted -- against the sequencer's own
  rule that an ineligible host is skipped, not failed. The cause is that `hosts.status`
  is never corrected across a control-plane restart: the row is marked offline only from
  the agent connection's own goroutine, so a control plane that exits never marks
  anything, and the stale sweep only visits hosts with active sessions. Since every fleet
  run restarts the control plane, "the row says online but no agent is there" is the
  normal shape of a run rather than an edge case. Eligibility now reads whether the agent
  is actually connected, not just the stored status, so such a host is skipped with
  `host_offline` and the run continues. A separate defect fixed alongside it (#170): the
  cordon restore treated every not-online host as one this run had cordoned, so a host
  that was already offline before the run could be un-cordoned by it.

- The bench harness no longer reports a healthy stream as black. The peer's luma probe
  judges a 160x90 canvas with thresholds calibrated on full-frame content, and
  `Quasar Bench: Ball` is a 20px-radius ball — about 0.06% of a 1080p frame — so a
  perfectly good Ball stream read `mean=3.5 sd=0.00 "first content never"`, which is
  indistinguishable from a black picture. Because Ball is the default bench app on more
  than one host, the same false reading appeared on both the AMD/VA and the 5090/Vulkan
  paths and looked like a confirmed cross-platform rendering defect; it is what left
  #128's live gate recording rendering as unproven. Documented in
  `docs/testing-bench-mode.md`, with the probe's own calibration comment corrected: judge
  rendering from a full-frame app (Snow, Colour Ripple), and never from Ball.



- **Intel hosts can register a Vulkan encoder at all** (#126). Mesa's Intel Vulkan
  driver hides the whole Vulkan Video extension family behind an opt-in instance
  debug flag. Unset, the device does not advertise `VK_KHR_video_queue`, every other
  video extension depends on that one, and GStreamer therefore registered no vulkan
  video element while `vulkansink` still appeared — so the host looked like a working
  GPU whose encoder supported nothing, which is exactly what the `encoder_codecs`
  readiness check reported. The image now bakes in `ANV_DEBUG=video-encode` (inert on
  AMD and NVIDIA, since no other driver reads it), so a `docker exec … gst-inspect-1.0`
  agrees with the running agent instead of contradicting it, and the agent reconciles
  that variable against the new `QUASAR_INTEL_VULKAN_VIDEO` knob at startup.
  **This only changes anything on a host whose encoder is `vulkan`.** Intel's vendor
  default is still VA, so an Intel operator wanting the Vulkan path has to set
  `QUASAR_ENCODER=vulkan` as well, and will also want `QUASAR_VULKAN_AV1=0`: ANV has
  no AV1 encode, so leaving that knob on makes every boot log a
  `vulkan-codec-plan-degraded` warning pointing at the image contract, which is the
  wrong place to look on an Intel host. Which Intel parts actually expose a usable
  encode queue is not established: the pinned Mesa gates the encode extensions on the
  flag and on the driver's codec build, not on a generation, and nobody on the project
  has the hardware. Gen12 integrated graphics is the expected target; DG2/Arc is
  untested. Mesa ships this off by default and does not treat the path as validated,
  which is what this release is asking Intel users to try.

- **Intel hosts now ship a VA driver** (#126). `mesa-va-drivers` is gallium only
  (radeonsi/nouveau/virtio/d3d12), so libva had nothing to load on an Intel GPU:
  `vaInitialize` failed, `vah264lpenc` never registered, and the agent's startup
  codec probe reported an empty set — on the path that is the *documented default*
  for Intel. The images now carry `intel-media-driver` (iHD, Gen9+) from RPM Fusion
  nonfree, plus `libva-utils` so `vainfo` is available inside the agent container.
  Fedora's in-distro build was measured and rejected: both packages are MIT and BSD,
  Fedora's source RPM is named `intel-media-driver-free`, and its build is 11.6 MB
  with a quarter of the AVC/HEVC encode symbol references. That is the same patent
  split already accepted for AMD via `mesa-va-drivers-freeworld`, on identically
  licensed code.

- A node agent no longer reports another agent's health as its own (#152). The stack
  uses host networking, so two agents on one machine share `QUASAR_HEALTH_ADDR`; the
  loser of that bind kept running while its container `HEALTHCHECK` — and any operator
  probing by hand — was answered by the winner. In the field this reported a perfectly
  healthy agent as unhealthy for sixteen hours, with a different process's failure
  reason attached, and the log was the only thing that disagreed. The agent now refuses
  to start if it cannot bind the address, `/health` identifies the answering agent by
  `node` and `pid`, the image's `HEALTHCHECK` follows the configured address instead of
  hardcoding the default, and the multi-agent overlay gives each extra agent its own.
- An expired session now signs you out and returns you to the sign-in form, saying
  so, instead of leaving your library on screen behind a red banner whose "Try
  again" could not work (#154). The SPA handled a rejected token in exactly one
  place — the check it makes when a page first loads — so a token that expired
  while a tab sat open, or one an admin revoked, surfaced as an ordinary "could not
  load" error over data that was already on screen. A 401 on any authenticated
  request now ends the session everywhere: local credentials are cleared, so a
  reload cannot resurrect them, and the signed-in page is unmounted rather than
  left rendering what the dead token had fetched.

- Sessions now survive a control-plane restart (#128), confirmed on a live 73 s
  outage with a real browser peer: decode continued at 60 fps with no dropped samples
  and the session stayed `running` (`docs/reports/2026-09-08-128-session-survival-gate/`). The browser treated any
  signalling-socket close as a session failure and answered it by minting new
  coordinates and rebuilding its transport — which destroyed the peer connection
  that was still carrying the stream, so a session that had survived the outage
  was killed by its own recovery. Signalling health and media health are now
  tracked separately: while media is still flowing the client re-attaches
  signalling **in place**, keeping the peer connections, the input channel and
  telemetry untouched. Only a dead media path rebuilds the transport. A refused
  token (4401), an ended session (4404) and a takeover (4410) stay terminal.
- Encoder certification no longer caps a session with a measurement taken under a
  different GPU driver. A certification records `encode_ms` for one silicon + driver +
  encode-stack combination, but nothing on the wire carried that combination, so an old
  performance cap stayed applicable for its full week after a driver change. Agents now
  report a per-GPU driver identity (NVIDIA kernel-module version, else the Vulkan
  driver properties, which cover RADV/AMDVLK/ANV), the control plane stamps it onto each
  certification row, and the launch path skips rows carrying a different one. A host
  that reports no identity, and every certification measured before this shipped, stay
  applicable exactly as before — dropping those caps would start sessions at rungs the
  host may not sustain (#144, migration 0078).
- The agent-side and control-plane-side groundwork for the above (#128). The agent now
  holds its sessions for a bounded grace window instead of stopping them when its
  websocket drops, and the control plane reconciles against the agent's own
  `heartbeat.running_sessions` on reconnect rather than assuming none survived,
  with a stale-host sweep as the backstop. Both were confirmed on a live 72 s
  outage. **This is not yet end to end**: the browser still re-seats its
  signalling coordinates after the outage, which tears down the peer connection
  that was still carrying media, so the session ends anyway. The user-visible fix
  lands when that is resolved. Knobs `QUASAR_SESSION_GRACE_SECS` on the control
  plane (120 s) and the agent (90 s). Also closes a pre-existing hole where a host
  that never came back after a control-plane restart kept its sessions
  non-terminal and its status online forever, still attracting placements.
- Encoder certification no longer caps a session using a measurement taken under
  a different encoder. The certification table is keyed on the encoder, but the
  batch read the launch path uses did not filter on it and the ranking compared
  only rung, bitrate and age — so a row measured under NVENC could cap a Vulkan
  session on the same rung, in either direction. `vulkanh265enc` and
  `nvcudah265enc` are different silicon paths and their encode times do not
  transfer. A host that has not reported an encoder still uses every row, since
  dropping the cap outright would launch at a rung the host may not sustain.
  Driver identity is a separate follow-up (#144).

## 0.2.5 — 2026-09-07

### Fixed
- `deploy/redeploy.sh`'s header no longer claims that running sessions survive a
  control-plane-only deploy. They do not, and have not: recreating the control
  plane ends every session on the host (#128). Drain first if the sessions
  matter; the fleet self-update run already does.
- Pull-request CI now builds and tests `site/`, which generates the quick-start
  compose file, `.env` and install script. Those tests ran only in the manually
  dispatched docs workflow, so a regression in the operator-facing installer
  could reach `main` without anything failing.
- `make test-db` now works on a host with no Go toolchain outside a container,
  which is every fleet host. It selects a containerised runner when `go` is
  absent (or when `TESTDB_CONTAINERISED=1` forces it), reaching the ephemeral
  Postgres by container name on a private network instead of the published
  loopback port. The target previously refused to run at all with
  `FAIL go — not on PATH`, so the one gate that proves a DB-touching
  control-plane change was unavailable exactly where changes get validated (#125).
- Publishing a home template no longer deletes the version it supersedes while
  readers may still be inside it. The symlink swap was already atomic, but the
  previous versioned directory was reclaimed immediately after it, so a reader
  mid-path-resolution could see the template as absent and an in-flight clone
  could have its source removed underneath it. The superseded version is now
  spared for one publish generation and reclaimed by the next publish, which
  keeps `.versions/` bounded at two per image. Reclamation is decided by
  reachability rather than by name, so an image id that is a prefix of another
  cannot collect its neighbour's versions (#150).
- The quick-start installer writes the stack to an absolute path derived from the
  base path you give it, instead of a `deploy/` directory beside wherever the
  script was run. On Unraid the root shell starts on a ramdisk, so the previous
  behavior lost `docker-compose.yml` and the only copy of `POSTGRES_PASSWORD`,
  `QUASAR_SECRET_KEY` and the enrollment token at the next reboot, silently: the
  containers restart from Docker's own state and look healthy until the next
  compose command or upgrade. `QUASAR_STACK_DIR` records that absolute path, so
  the updater keeps resolving it, and the stack directory is created `0700`.

  The installer also now refuses to run on a host that already has a stack
  deployed from somewhere else. Compose takes its project name from the stack
  directory's name, which is `deploy` in both the old and new layouts, so
  starting a second stack would have recreated the existing one's containers
  with freshly generated credentials against its existing database volume --
  which keeps the original password. Installing gained a "Moving an existing
  stack" recipe for the case where the old directory still exists, and a by-hand
  recovery recipe for the case where a reboot already took it (#148).
- Intel GPUs are no longer dropped from a host's capacity inventory. Capacity
  detection required a dedicated-VRAM reading that only AMD and NVIDIA expose, so
  every Intel host reported zero GPUs, logged `gpu-capacity-unavailable`, and was
  unschedulable while reporting "no GPU detected". Intel now reads i915
  `lmem_total_bytes`, then per-tile `physical_vram_size_bytes`, and otherwise
  budgets an explicit share of host RAM for an iGPU whose memory is shared.
  Live free-VRAM stays unknown for Intel, which the admission veto already
  abstains on (#126, PR #133).

## 0.2.4 — 2026-09-06

### Added

- Steam preparation is enabled by default for supported Steam images, with a
  separate switch under Library → Sources → Steam. Image details distinguish
  preparation progress, host opt-outs and measured reflink/copy behavior. Turning
  preparation off preserves existing homes, templates and running sessions (#145).

### Fixed
- Release publication waits for the updater image to be validated and promoted,
  so its installation instructions cannot advertise a missing updater tag.
- Agent startup cleanup only removes its own session and audio containers;
  separate agents on the same Docker daemon preserve each other's sessions (#146).
- First-run setup saves the browser origin while respecting explicit deployment
  policy, and reports signaling failures separately from media connectivity (#131).
- NVIDIA provisioning retry messages preserve the original failure instead of
  recursively nesting backoff messages (#129).
- An advanced NVIDIA driver host-path override verifies the actual shared
  directory before app launch and reports wrong paths through readiness (#130).
- Tagged agent images report their release version consistently with the control
  plane; source builds report a development identity (#135).
- Older same-schema edge builds are no longer offered or accepted as updates,
  including forced apply requests (#136).

- RTX 5090 hosts running NVIDIA 595.99.02 exclude the known-corrupt Vulkan AV1
  path and its unsafe NVENC AV1 fallback. Host readiness and setup explain the
  restriction; the profile picker reflects reported host codecs and automatic
  negotiation can select eligible HEVC/H.264 instead.
- First-install Compose now includes the selected GPU wiring from repository
  definitions, preserves generated credentials on reruns, and uses verified
  image pins. Copied environment files carry blank credentials and instructions.
- Control-plane state ownership preparation, NVIDIA provisioning recovery,
  refreshed readiness and validated sibling mounts reduce delayed app-launch
  failures. App shared memory remains 1 GiB by default.
- Unraid deployments tolerate absent securityfs, including additional-host
  enrollment, and the updater no longer mistakes Btrfs subvolume IDs for Docker
  container IDs.

## 0.2.3 — 2026-09-06

### Fixed
- **A fleet update no longer re-cordons each host moments after it finishes (#140,
  second half).** The per-host apply inside a fleet run found the host already draining
  — the run's own cordon — took it for an admin's, and restored it a few milliseconds
  after the run had lifted it, so 0.2.2 still ended with the host `draining`. An apply
  that belongs to a fleet run now leaves the restore to the run. Found on the 0.2.2 gate.

## 0.2.2 — 2026-09-06

### Fixed
- **A fleet update from v0.2.0 no longer leaves every host `draining` when it
  finishes (#140).** The v0.2.0 control plane cordoned the fleet with nothing to record
  it in; when the new control plane picked the run up it found every host draining, took
  that for the operator's intent, and "restored" the cordons at the end — the run said
  `succeeded` with zero hosts in scheduling. A run adopted with no cordon record now
  treats every cordon as its own and lifts them all; a run adopted with a record
  re-cordons the hosts it owns (the old code only claimed to). An agent's re-register
  also no longer lifts a cordon: `draining` stays `draining` until an admin or the run
  uncordons it, so a cordon survives the control plane's own restart. Found on the
  first real `v0.2.0` → `v0.2.1` update.

## 0.2.1 — 2026-09-05

### Fixed
- **A fleet update no longer fails on the first host right after the control plane
  updates itself (#117).** When the new control plane came back and picked the run up,
  it moved to the first host before the agents had reconnected, recorded the miss as
  `updater_unreachable` and failed the run. An apply now waits for the host's agent to
  be connected (up to 60 s) before sending, a re-adopted run pauses briefly before its
  first host, and an unreachable agent is reported as `timeout`. Found on the first real
  fleet update, `v0.2.0-rc.2` → `v0.2.0`.
- **A failed fleet run no longer leaves hosts cordoned (#117).** The hosts' pre-run
  cordon state was held in memory and lost across the control plane's own restart. It is
  now recorded on the run (migration 0076, `platform_apply_runs.cordoned_hosts`) and
  restored on every terminal path; a host still draining afterwards is logged as an
  error.
- **The Releases tab's Targets rail says "Up to date" for a current control plane (#104)**
  instead of "Not ready".

## 0.2.0 — 2026-09-05

### Security

- **A copy-pasted `make` line could run a second command (#550).** The Makefile
  interpolated caller-settable variables straight into recipe lines — `$(ARGS)` for
  about a dozen targets, plus `SID`, `DIR`, `RUN`, `NAME`, `URL`, `ROUTES`, `KEY`,
  `BEFORE`, `AFTER`, `OUT`, `HOST` and `MAKEFILE_LIST` (make-maintained, but a
  command-line assignment beats make's own). Make expands those into the recipe's command
  *text*, which `/bin/bash` then parses, so `make bench-run ARGS='--secs 5; whoami'` ran
  `whoami` at the make layer, before any script existed to validate it. The
  double-quoted ones were no safer: a `"` closes the quotes and a backtick is live
  inside them. It only escalates a shell the runner already has, but the realistic
  vector is a `make` line copied from a README, an issue comment or an agent transcript.

  No caller-settable variable reaches a recipe line any more. The knobs travel by
  environment — which no shell re-parses — and the receiving script turns them back
  into arguments with `dx_env_argv` (`scripts/dx/common.sh`), which splits on
  whitespace only (bash word splitting evaluates nothing) and then shape-checks each
  token, because several of these scripts forward a parsed value into a remote command
  where a metacharacter would be code again. `DX`, `CP` and `WEB` are `override`, so a
  command-line assignment cannot turn a repo constant into a command either. Every
  documented invocation still works unchanged.

- **A catalog image manifest could hand a tenant container host root.** `mounts` from an
  image manifest reached `docker run -v` verbatim: the control plane rejected only an
  exact `/var/run/docker.sock`, `/run/docker.sock` or `/`, and the node agent checked
  nothing at all, so `/var/run:/hostrun`, `/var/lib/docker:/hostdocker` or
  `/proc/1/root:/host` all installed cleanly and gave the app the host daemon. The image
  catalog is fetched unsigned from a mutable remote branch, so the manifest is not
  operator-authored input.

  The node agent now vets every wire-supplied mount before anything is spawned
  (`session/mount_policy.rs`), on the same "the wire is untrusted" footing as the
  container-network check: default-deny, with the managed-home root allowed read-write and
  everything else named by the operator in the new `QUASAR_APP_MOUNT_ALLOW` (read-only
  unless the entry ends `:rw`). A deny list beats the allowlist — `/`, `/proc`, `/sys`,
  `/dev`, `/etc`, `/root`, `/run`, `/var/run`, `/var/lib/docker` and the other runtime
  state dirs, any directory holding a container-runtime socket, and any `..` — so an
  operator typo cannot reopen the hole. The control plane applies the same deny list at
  image install **and** at admin preset writes, which previously had no mount check at all
  (`internal/mountpolicy`). Every shipped catalog image mounts nothing but its managed
  home, so the default library is unaffected; a deployment that relied on a manifest or
  preset binding another host path must now list it in `QUASAR_APP_MOUNT_ALLOW`.

- **`QUASAR_APP_PRIVILEGE_OPTOUT=deny`** lets a host ignore a manifest's
  `no_new_privileges: false` and `systempaths_unconfined: true`. It defaults to `allow`
  because the shipped Steam and KDE images need both; set it when running a catalog you do
  not author.

### Added

- **Quasar updates itself from the admin console (#104; #105–#119).** A *platform
  release* is a matched control-plane + node-agent image set from one commit. Every
  component now stamps its build identity (semver, source commit, build time; the control
  plane also its highest embedded migration) and the agent reports it on `register`
  together with its install mode (registry or source) and whether an **updater** sits on
  its stack (#107). The control plane detects releases on a weekly job (Monday 02:00 UTC,
  editable, run-now) — the **stable** channel reads GitHub Releases and their
  `platform-release-manifest.json`, the **edge** channel resolves the digest behind a
  branch tag (default `develop`) and reads the build identity off the image labels, each
  following exactly one validated redirect through the shared outbound client
  (`release-assets.githubusercontent.com` for a GitHub Release asset, GHCR's blob host
  for an edge image config) (#110, #111) — and the admin console gains a Fleet ▸ Releases
  tab plus a top banner: installed vs available, cumulative sanitised release notes,
  channel + edge-branch settings, and a per-host eligibility table whose ineligible rows
  carry the exact manual recipe (#112). The release-detection knobs
  (`QUASAR_PLATFORM_RELEASE_REPO/_API/_ASSET_HOSTS/_TOKEN/_DETECT_INTERVAL`,
  `QUASAR_PLATFORM_REGISTRY`, `QUASAR_IMAGE_REGISTRY_HOSTS`) travel from `deploy/.env`
  to the control plane on a registry install, and the public site's stack template
  matches (#110). Applying is a per-host **updater** sidecar (`quasar-updater`, in every
  compose stack and in `enroll-host.sh`'s generated stack) that only accepts digests
  under an allowlisted registry namespace (`QUASAR_UPDATER_ALLOWED_NAMESPACES`, default
  the org's), rewrites the two image lines in `.env` (keeping `.env.prev`), pulls, and
  recreates (#115). From the console an admin applies to one host — the host is
  cordoned, the apply waits for zero sessions (or `force` ends them), the new agent's
  `register` is the success evidence — or presses **Update Quasar** to move the control
  plane first (it recreates itself through its own updater and picks the run back up on
  boot) and then every eligible host in sequence, stopping at the first failure.
  **Update Quasar** is disabled, with the reason in its tooltip, when the control plane
  is not eligible, instead of answering a `409` after the click; a source-built control
  plane is never offered a registry image, and both control-plane images run as uid 1000
  so a volume created by either is usable by the other (`redeploy.sh` fixes the TLS
  volume's ownership once) (#117, #115). An open admin tab gets a dismissible "Quasar was
  updated — reload" toast that appears only when the served bundle actually differs from
  the loaded one (#116, #117). A failed apply is left as it is with the previous digests
  recorded, and an agent can be **reverted** to them from the console; the control plane
  never is (ADR 0002: control plane first, never below the database's migration) (#118).
  `make release VERSION=x.y.z` cuts a release from the changelog and pushes the tag that
  publishes it (#109). Contract: quasar-protocol amendments 1 and 2 (register identity
  fields, `/v1/admin/platform/*`, `release_apply`/`release_state`, migrations 0074 and
  0075). **Existing installs must add the updater once** — see `docs/upgrading.md` "The
  updater". Glossary: `CONTEXT.md` "Platform releases"; decisions: ADR 0001 (pinned-digest
  trust), ADR 0002.

- **Pushing a `vX.Y.Z` tag on `main` publishes a platform release (#104, #108).** The
  Images workflow gains a `v*` tag-push trigger beside manual dispatch. A `release-gate`
  job runs first and every build needs it: the tag must be strict semver, its commit must
  be reachable from `main`, and `CHANGELOG.md` must carry a non-empty section for that
  version — each refusal fails in seconds, before the ~85-minute node-agent build. After
  the existing build/validate/preflight/promote lane, a `release` job creates the GitHub
  Release with that section as its body (a prerelease tag makes a GitHub prerelease) and
  attaches `platform-release-manifest.json`: format version, release version, source
  commit, build time, the highest embedded control-plane migration, and the two component
  images by tag-free reference and sha256 digest. The workflow asserts the promoted
  `:X.Y.Z` tags resolve to exactly those digests before it publishes. Generator,
  validator, changelog extractor and their fixture tests live in `scripts/release/`
  (schema: `scripts/release/platform-release-manifest.md`). Branch pushes still build
  nothing and `develop` publishing stays manual.

- **Protocol amendment 1 for platform releases — identity and the release read surface
  (#104, #106).** `protocol/` is pinned to the `amend/platform-release-identity` branch of
  `quasar-protocol` (merge to its `main` is the operator's sign-off): `register` gains four
  optional identity fields (`source_commit`, `built_at`, `install_mode`, `updater_present`;
  replaced wholesale on every register, absent ⇒ unknown), the host body carries them, and
  two admin reads are specified — `GET /v1/admin/platform/identity` and
  `GET /v1/admin/platform/releases` (installed identities, available releases newest first
  by schema version, per-target eligibility with a closed reason vocabulary, faults). The
  channel and edge branch ride `/v1/admin/settings` as `release_channel` /
  `release_edge_branch`. `schema.md` documents the `hosts` identity columns, the
  `platform_releases` table and the two settings columns as provisional migration 0074.

### Changed

- **One hardened outbound HTTP client for the control plane (#105).** The SSRF
  containment that lived inside the registry digest resolver — HTTPS only, per-caller
  host allowlist, no redirects, DNS-rebind dial guard, bounded bodies, short timeouts —
  is now `internal/outbound`, constructed per caller with its own allowlist and timeout
  so the GitHub Releases client and the edge-channel image-config reader (#110) get it by
  construction, each following exactly one validated redirect (https only, redirect host
  allowlisted, no `Authorization` on the hop) to cover the redirects GitHub and GHCR
  actually answer with — `release-assets.githubusercontent.com` and GHCR's blob host join
  the default allowlist (#111). The registry resolver and the template-context resolver
  use it; `QUASAR_IMAGE_REGISTRY_HOSTS` stays the registry's own knob. Two visible
  deltas. A registry token body over 1 MiB now fails with a named "body too large" error
  instead of being silently truncated into a JSON parse failure. And the allowlist is now
  enforced on every host actually contacted, so a Docker Hub ref needs
  `docker.io,registry-1.docker.io,auth.docker.io` in `QUASAR_IMAGE_REGISTRY_HOSTS` — an
  allowlist of `docker.io` alone used to let the manifest request through unchecked and
  now refuses it (`docs/configuration.md`).

- **The platform container images are named for their role, not their
  implementation.** `quasar-control` → `quasar-control-plane`, `quasar-vulkan` →
  `quasar-node-agent`, and the build-time-only images `quasar-toolchain` →
  `quasar-gst-toolchain`, `quasar-dev` → `quasar-agent-dev`. `quasar-nv` was
  left out of the rename because that lineage was being retired rather than
  renamed — see Removed below. App and session images are unaffected.

  **Upgrading requires no action.** Both names are published for one transition
  window and resolve to the same digests, and a local `deploy/build-images.sh`
  writes the old name as an alias tag on the same image id
  (`--no-legacy-alias` opts out). Pin the new names when you next edit
  `deploy/.env`; the old names are dropped one release after the release that
  introduces the new ones. See [`docs/upgrading.md`](docs/upgrading.md).

- **The published GitHub Release body ends with an install/upgrade footer carrying the
  digests (#104).** Generated from the same validated manifest as the machine-readable
  asset, it gives an operator the per-component digests, the updater's image tag,
  `QUASAR_STACK_DIR`, the pull/recreate command, and links to the docs — the
  human-readable form of the facts the manifest already carries for machines.

- **The admin Fleet ▸ Releases tab was rebuilt to the v3 design (#104).** A
  changelog-aware notes renderer replaces the raw markdown dump: category tags,
  bold-title entries, issue-reference chips, and a "View on GitHub" link per release.
  The release view also gains an additive `source_repo` field.

### Fixed
- **Installing a release no longer requires building it.** The documented quick start
  told self-hosters to run `deploy/redeploy.sh <profile> vX.Y.Z`, which compiles the web
  client and both runtime images from source — roughly 25 minutes and 25 GB of Docker
  disk to produce bytes that were already published to GHCR. `deploy/README.md` now
  leads with the pull-based install (fetch the tagged tree for its compose files, write
  `deploy/.env`, apply `docker-compose.release.yml` with digest-pinned
  `QUASAR_CONTROL_IMAGE` / `QUASAR_AGENT_IMAGE`), and the source build moves to a
  contributor section.

- **The release-artifact path could not bring a stack up at all.** Three defects, each
  independently fatal and all invisible on the build path, surfaced on the first virgin
  pull-only install (2026-08-27):
  - `docker-compose.release.yml` reset the control-plane's volume list to empty in order
    to drop a development bind mount, and took the persistent `quasar-control-tls` volume
    with it. The control plane exited at boot on `tls: create TLS dir ... permission
    denied`. The overlay now replaces the list rather than emptying it.
  - The base healthcheck shells out to `wget`, which the published control image (built
    from `Dockerfile.control.prod`) does not ship — it has `curl`. The container stayed
    `unhealthy` forever, so the node agent, which waits on `condition: service_healthy`,
    never started. The release overlay now carries the curl probe.
  - `Dockerfile.control.prod` runs as the non-root `quasar` user but never owned
    `/var/lib/quasar-control`, so a fresh Docker named volume mounted there was
    root-owned and unwritable. The image now creates and chowns the mount point.

  `v0.1.0` predates all three; `deploy/README.md` documents the two workarounds an
  install of that tag needs.

### Removed

- **There is one node-agent image now: `quasar-node-agent` runs on NVIDIA too.**
  The separate `quasar-nv` lineage is gone (#545) — no `nv` build target, no `nv`
  build role, no `quasar-nv` package published.

  It existed to carry one library. `libnvrtc` is CUDA *toolkit* userspace rather
  than driver userspace, so the driver-volume provisioner could not fetch it, and
  without it the four `cuda*` GStreamer elements never register and a session that
  falls back to NVENC cannot build a pipeline. Everything else NVIDIA needs — the
  whole NVENC encoder set included — already worked from the universal image.
  The agent now fetches that library from NVIDIA at launch, the same way it
  already fetches the graphics driver userspace, into the same volume.

  **Upgrading:** on an NVIDIA host, `deploy/docker-compose.nvidia.yml` selects
  `quasar-node-agent` and `deploy/redeploy.sh nvidia` builds it; if your
  `deploy/.env` pins `QUASAR_NODE_IMAGE=quasar-nv:latest` (or
  `QUASAR_PULSE_IMAGE`), change it. The first agent start after the upgrade
  downloads ~58 MB from `developer.download.nvidia.com` and may restart itself
  once to pick the libraries up. Set `QUASAR_CUDA_RUNTIME=0` to skip that
  entirely (the host then encodes on Vulkan only, which is the default anyway),
  or `QUASAR_CUDA_RUNTIME_DIR=<dir>` to stage the libraries from local disk on an
  air-gapped host. A host whose NVIDIA driver is older than r580 skips the fetch
  and says so. See [`docs/configuration.md`](docs/configuration.md).

## 0.1.0 — 2026-08-26

The first tagged release, and the first version a self-hoster can install by
name rather than by branch. Everything below already worked on `develop`; what
0.1.0 adds is a fixed tree, a version number to quote in a bug report, and
matching image tags on GHCR.

Install it with the quick start in [`README.md`](README.md):

```bash
bash deploy/redeploy.sh nvidia v0.1.0   # or: va v0.1.0
```

### Features

- **Browser cloud gaming over WebRTC.** A user registers, logs in, picks an app
  from the library, and plays it in the browser. Video, audio and input ride a
  direct WebRTC connection to the GPU host; only the API and signaling go
  through the control plane. There is no Moonlight/GameStream protocol.
- **Three video codecs — H.264, HEVC and AV1**, one per session, resolved
  server-side at launch from the profile's codec list, the host's encoder set,
  the client's decode probe, and that client's failure history, with H.264 as a
  guaranteed floor. Profiles ship H.264-only; an admin enables the others per
  profile.
- **Hardware encode on AMD, Intel and NVIDIA.** AMD/Intel encode through VA with
  DMABuf zero-copy. NVIDIA defaults to the Vulkan Video encoders for all three
  codecs, with the vendor NVENC elements as a per-session fallback and
  `QUASAR_ENCODER=nvenc` to restore the NVENC path wholesale.
- **Adaptive bitrate on by default** (`smooth` mode): encoder-aware and
  smoothness-biased, with a resolution/fps ladder on the Vulkan path. Client-side
  adaptive playout smooths presentation at the other end.
- **Multi-host scheduling.** Any number of GPU hosts register to one control
  plane; the scheduler places each session on a host with capacity, and supports
  per-GPU reservation, encode-slot and VRAM admission, host drain/cordon, and
  failover when a host goes offline.
- **App catalog with ready-made images** — Steam, a KDE desktop, XFCE, and a
  stream-diagnostics app — installed and configured from the admin console.
  Apps run in containers on `quasar-app`, with virtual keyboard, mouse and
  gamepad injected into a Wayland compositor.
- **Per-user persistent storage**: a managed home directory mounted into the game
  container, with single-writer guarantees and launch-time quotas.
- **Invite-gated registration and device binding.** Registration is closed by
  default and opens by invite; sessions are bound to a device token that can be
  revoked. Admin is a server-enforced role on the user, never a UI flag.
- **Two role-separated web areas in one SPA**: `/app` for players (library,
  search, account, live session) and `/admin` for operators (catalog, hosts and
  GPUs, sessions, users, invites).
- **Audio in both directions**: game audio to the browser, and optional
  microphone capture back to the session.

### Operations

- **One install command.** `deploy/redeploy.sh <va|nvidia> v0.1.0` syncs the ref,
  seeds `deploy/.env` with generated secrets and TLS cert hosts, builds the web
  SPA and the runtime images, brings the stack up, and verifies health. The
  virgin-deploy path is tested end to end on a clean host; roughly 25 minutes and
  25 GB of Docker disk for the first build.
- **Published images.** `ghcr.io/accreleus/quasar/{quasar-control,quasar-vulkan,quasar-nv}`
  are public and unauthenticated to pull, tagged `:0.1.0`, `:latest` and
  `:sha-<commit>`.
- **HTTPS out of the box.** The control plane serves a self-signed certificate by
  default with the host's LAN names baked in; an operator certificate or the
  Caddy-fronted hardened overlay are both supported.
- **Founding admin, two ways.** An interactive first-run wizard gated on a
  one-time setup token written to a file (never the log), or `BOOTSTRAP_ADMIN_*`
  environment variables for unattended installs.
- **Documented upgrade and rollback path** — [`docs/upgrading.md`](docs/upgrading.md)
  covers backing up Postgres, moving between versions, and the one-way migration
  rule (never run a control-plane binary older than its database).
- **Every knob documented.** [`docs/configuration.md`](docs/configuration.md)
  lists each environment variable with its default and accepted values.
- **Observability.** Per-session metrics, a session tracer, an always-on
  client-side glass-to-glass trace, admin host/GPU telemetry, and
  `make diagnose` for a one-page state dump or a sanitized shareable bundle.

### Known limitations

- **No relay ships with Quasar; a LAN or a VPN that acts like one is the
  supported shape.** Media is a direct browser-to-host connection, normally UDP,
  so the browser and the GPU host need a route to each other. Tailscale or an
  ordinary VPN both provide it. Once you run more than one GPU host a TURN relay
  starts to earn its place, because the scheduler may place a session on a host
  the client cannot reach — `QUASAR_ICE_SERVERS` accepts a STUN/TURN list you
  run yourself (coturn is the usual choice), and it is unset by default.
  Exposing the GPU host directly to the public internet is possible and is not
  recommended.
- **No per-session GPU routing.** A host's GPUs are reserved and scheduled
  against, but an operator cannot pin a session to a particular GPU or choose one
  from the admin console yet (tracked as #273).
- **HEVC decode is browser- and platform-dependent.** AV1 decodes everywhere
  Chrome does (dav1d) and H.264 decodes everywhere, but HEVC over WebRTC needs a
  browser and OS that support it — Chrome on Linux commonly does not, and will
  reject the video track outright. This is why profiles ship H.264-only and HEVC
  is an explicit per-profile opt-in. H.264 is negotiated down to
  constrained-baseline for browser receivers on every encoder vendor.
- **Docker Compose only.** The control-plane / node-agent split is
  Kubernetes-ready by design, but no manifests exist yet.
- **Linux GPU hosts only.** The node agent needs `network_mode: host`, which
  Docker Desktop on macOS and Windows cannot provide. This constrains the host,
  not the player: any modern browser on any OS can be the client.
- **Browser client only.** A native client (`photon`) is in design and spike; the
  browser is transport #1.
- Teardown-time `gst-wayland-display` EGL `0x3001` noise appears at ERROR level
  in the agent log and is harmless (#496 F6). It originates inside the vendored
  fork, which is not patched outside a deliberate, reviewed campaign.

### Late changes before the tag

The last batch merged to `develop` before this tag, for anyone who was already
tracking the branch.

#### Added
- Admin-wide persistent banner when the secret store's master key is unset,
  and a strongly-recommended `QUASAR_SECRET_KEY` block in `deploy/.env.example`
  (#522).
- Retryable `capacity_exhausted` responses with `Retry-After` and a client
  waiting state, instead of a dead-end error (#494).
- Access-log verbosity gets its own independent knob, defaulting to
  errors-only (#517).
- Boot now classifies a bad `DATABASE_URL` before blaming migrations (#518).

#### Changed
- Orphaned agent-plane session jobs are reclaimed on agent re-register and by
  a claim-timeout reaper, instead of leaking forever (#492).
- The launch screen distinguishes a real transport failure from ordinary
  scheduling delay, with stage-accurate copy (#482).
- Provider-image uninstall is refused while the provider is still enabled,
  closing a state where the catalog referenced a deleted image (#471).
- Catalog sync re-materializes managed presets when the runtime block changes
  at the same version, instead of silently drifting (#470).
- Admin Invites/Users pages render a real error state on load failure instead
  of an empty collection (#515).
- The provider stack gained an error boundary; admin surfaces show mapped
  error text instead of a raw error object (#521).
- A missing enrollment token now fails the node agent fast, and sustained
  registration failure turns host health unhealthy instead of looking idle
  (#519).

#### Fixed
- Virgin-deploy documentation polish: a DNS-name TLS hint, `--no-deps` on the
  cert re-issue recipe, and a nudge from image install to library discovery
  (#496 F2-F4).
- Two empty-string template env knobs (`QUASAR_TEMPLATE_SETTLE_SECS`,
  `QUASAR_TEMPLATE_WARMUP_TIMEOUT_SECS`) no longer warn "is not a number" when
  compose passes them through unset (#496 F5).
- The control plane's "agent connection closed" warning now notes that an
  abrupt (code 1006) close is expected right after an agent self-restart
  (driver-volume provisioning, GPU-fault recovery, or an admin restart
  command), rather than reading as an unexplained failure (#496 F8).
- `docs/configuration.md` drift: twelve undocumented env vars added, one dead
  knob removed (#516).

#### Documentation
- `SECURITY.md`, `CONTRIBUTING.md`, and `.github/ISSUE_TEMPLATE/` added for
  public-repo hygiene (#520).
- The network story is stated as LAN/VPN plus an operator-supplied relay for
  multi-host, on measured evidence (#509).
- An operator upgrade, backup and rollback guide, and a rollback error that
  explains its own cause (#514).
- The public quick start installs a release tag rather than `develop`, and the
  Images workflow mints matching `:X.Y.Z` image tags when dispatched on that
  tag (#510).
