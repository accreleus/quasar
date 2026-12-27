# Upgrading, backing up, and rolling back

This page is for a self-hoster who already has Quasar running and wants to move to a
newer version, or who has hit a problem after an update and wants to go back.

The short version: an install made with the seed updates itself from the console. Its
recovery actor takes a database dump before any update that changes the database, and
Quasar never runs an older control plane against a newer database. The rest of this page
explains how that works, what to do when it does not, and what the other kinds of install
do instead.

## Which kind of install you have

- **An owned install** (installed with the seed: the one-line command, a `docker run` line,
  or a one-service stack in Dockge or Arcane). One small container, the seed, is the only
  thing you declared; Quasar's **recovery actor** on each machine creates, updates and
  recovers the rest. Everything on this page up to "Replacing an install made from the
  Compose files" is about this kind. How to make one: `docs/configuration.md` "Seed" and the
  site's Install pages.
- **An install made from the Compose files before owned installs existed**
  (`deploy/docker-compose.yml` plus `deploy/.env`, with or without its updater service). It keeps
  running the release it has. It is **not offered** any release that ships owned installs, or
  anything after it, and nothing converts it in place: it is replaced by a fresh seed install
  ("Replacing an install made from the Compose files" below).
- **A source install** (the contributor lane: `deploy/redeploy.sh`, `make redeploy-cp`,
  `make rebuild`). It builds its own images and is never updated from the console
  ("Source installs" below). It is contributor tooling, not a supported install.

A machine is one kind or the other, never both: two installations on one container engine
are not supported.

## Which version to move to

Which releases the console offers is one setting, Admin › Fleet › Releases › **Channel**. It
changes what is *listed*; it never installs anything and never starts a check.

- **`stable`** (the default) — tagged releases with notes. **Prereleases are hidden.**
- **`beta`** — the same tagged releases *and* the prereleases among them.
- **`edge`** — whatever was last published from `release_edge_branch` (default `develop`).
  No version, no notes, a compare link instead. Builds that ship owned installs are published
  under the `o2-<branch>` image tags and no longer move `<branch>`, so a control plane from
  before owned installs, on `edge`, stays on the last build it could run and is never offered
  one it cannot.
- **`preview`** — every build of `develop`, read from one manifest image in the registry
  (`quasar-release-manifest:preview`). Like `edge`: no version, no notes. Checked **daily**; every
  other channel is checked weekly.

A tagged release publishes `platform-release-manifest.v2.json`: the control plane, node agent
and recovery actor by digest, and the **floor**, the oldest node agent and recovery actor the
release still manages ([schema](../scripts/release/platform-release-manifest.md)). Until a
tagged release carries owned installs, an owned install follows the `edge` channel; the stable
and beta channels then list nothing, which is not a fault.

Beta stores nothing of its own: a prerelease is already detected and cached alongside the
stable releases, and beta is the channel that lists it. **What beta costs you:** a prerelease
has not been through a release cut and can carry a migration the next prerelease revises; a
migration is one-way ("The one-way migration rule" below).

**Ordering is by version, not by publication date.** Beta orders its list by SemVer
precedence — `0.2.0-rc.1 < 0.2.0-rc.2 < 0.2.0 < 0.2.1-rc.1`, and `0.3.0-rc.9 < 0.3.0-rc.10` —
so the newest thing on the list is the highest version, never merely the most recently built.

### Switching channel never rolls you back

Suppose the instance runs `0.3.0-rc.1` and you switch back to `stable`. The newest release
stable can see may be `0.2.5`, older than what you run. **No channel offers a build that
orders below the one installed.** Until stable passes you, the Releases list is empty
(*"Nothing newer than this control plane has been detected on the stable channel."*) and each
target reads *"Nothing newer has been detected on this channel."* That is not a failure;
switching back restores the list. The reason is the one-way migration rule: a downgrade is
unrepresentable here, not merely discouraged.

---

## A reverse proxy on the HTTP port: name it before you update

Sign-in, registration and password change are refused over plain HTTP (#604). A browser on the
control plane's HTTPS port, or a proxy pointed at it, needs nothing. A proxy pointed at the
**HTTP** port must be named in `QUASAR_TRUSTED_PROXIES` and send `X-Forwarded-Proto: https`, or
nobody can sign in through it after the update. The bundled hardened Caddy overlay is one, and it
now refuses to start (`compose up` names the variable) until it is set. Signed-in users keep working until their sign-in expires.

- **Owned install:** `docker exec -it quasar-recovery quasar-recovery reconfigure --yes
  QUASAR_TRUSTED_PROXIES=<proxy address>` on the control plane's machine. It re-creates the
  control plane; live sessions keep streaming.
- **Compose or source install:** set it in `deploy/.env` and recreate the control plane.
- **Who needs it:** a control plane on 0.5.1 that logged `credential-route-plaintext` or
  `forwarded-from-unlisted-peer`. Rules: `docs/configuration.md` `QUASAR_TRUSTED_PROXIES`.
- **It worked when** you can sign in through your usual address and the control plane logs no
  `credential-route-plaintext` line.

## How an owned install is updated

Every machine runs one recovery actor. It is the only thing that creates or replaces that
machine's Quasar containers, it works through the container engine directly, and it keeps its
journal, the machine's secrets and its settings in the `quasar-machine` volume, **the one
volume that must never be deleted**. Nothing reads or writes a Compose file or an `.env`.

An update is a **replacement**: the actor pulls the new image by digest, stops the old
container and **keeps** it (renamed `<name>.kept`, its restart policy disabled), starts the new
one and verifies it (running, and healthy if it has a health check; a control plane must
report healthy). A verified
container replaces the kept one; one that does not verify is removed and the kept one started
again, with no pull (ADR 0004). An attempt may replace several services, and the recovery actor
always **moves first**: it replaces itself by handing over to a successor, which must verify
itself before the old actor is discarded (ADR 0008). If the actor, the engine or the machine
restarts part-way, the actor settles the attempt on its next start: interrupted before anything
was taken out of service, it ends `failed`/`interrupted` with nothing changed; after, it
continues to verification. Nothing is retried on its own.

- **A GPU host** is replaced through its node agent, which relays the console's request to the
  recovery actor beside it. Replacing the agent **ends that host's sessions.**
- **The control plane** is replaced by the recovery actor on its own machine, over that
  machine's control socket, never through a node agent. The console and API go away for the
  length of the replacement. The control plane writes the request down before it asks, and the
  build that boots reads the actor's verdict back. A new control plane that never becomes
  healthy is put back automatically, unless the release changes the database (below).
### Applying from the console

Admin › Fleet › Releases lists every target and, for an eligible host, offers **Apply**. The
host is cordoned, the attempt sits in **waiting_sessions** showing how many sessions are still
running, and only when the count reaches zero is the apply handed to that host's recovery
actor. The cordon is then restored to whatever it was before. The confirmation's **force**
checkbox skips the wait and names the number of live sessions it ends, because replacing the
agent ends them all either way.

Success is the host registering again on the release's commit, which is why a successful apply
is reported by the *new* agent. A failed apply records the previous digests and shows the
reason. If the new agent never came up, the recovery actor put the previous one back itself and
the history shows "Reverted automatically" beside the failed apply, with the failed container's
last log lines in the failure. A pull that failed leaves the old agent running.

**A host step that ends in `timeout`.** The verdict of a host apply is the recovery actor's, and
it comes home over that host's agent. When no agent comes back to relay it, the attempt can
only expire on its apply deadline (15 minutes). The failed attempt carries the request id; ask
the recovery actor on that host, not the node agent:

```bash
docker exec quasar-recovery cat /var/lib/quasar-machine/journal/<request-id>.json
docker exec quasar-recovery quasar-recovery status
```

The journal is the verdict: the reason, the failed container's last log lines, and the previous
digests. No such file means the actor never admitted the request and nothing on the host was
changed.

### Update Quasar from the console

**Update Quasar** moves the whole instance in one action, in one order that is not
configurable: **the control plane first, then every eligible host, one at a time.** An agent is
never moved past the control plane (ADR 0002).

1. **The whole fleet is cordoned, and drains first only if the release changes the database.**
   A release that runs no migration does not wait: live sessions stream straight through the
   control-plane restart. A release that carries a migration waits for the instance to empty
   (force skips the wait and ends them), because every migration was written assuming no
   session was live while it ran. The confirmation tells you which before you press Update.
2. **The control plane is replaced by the recovery actor on its machine.** On a combined or
   control-only machine the recovery actor moves first (it may be one release ahead of a
   control plane it then restores, ADR 0008's A1 exception).
3. **The new build reports the outcome**, and the run, persisted in Postgres, resumes on it.
4. **Each host follows**, cordoned, drained, replaced and uncordoned as a per-host Apply is.
5. **The run stops at the first target that fails**, and says which.
6. **A run that passed a host over ends "succeeded_partial".** **Retry skipped hosts** starts a
   plain fleet apply of the same release once the cause is fixed.

**Hosts that cannot take the release are skipped, not failed**: an offline host, a host below
the floor (it reads "must update before it can be managed" and is offered only an update), one
with no recovery actor answering, one whose preflight checks fail. **Every target is checked
before Update is offered**: its recovery actor answers, no container on its machine looks like a
Quasar service without this installation's labels (an owner conflict, below), there is room
for the pre-update dump when the release migrates, the release's images resolve at the
registry, and for a host its agent's health port is answered by that agent. A failing check
makes the target **Blocked** with the fix named; a check that could not be evaluated warns and
never blocks.

**Cancel stops the run before its next target and never interrupts one in flight.** An admin
tab left open across the control-plane step shows "Quasar was updated" with a Reload button.

### An update that changes the database

A release **migrates** when its schema is above the installed control plane's. Before replacing
the control plane with it:

- **Quasar's own database.** The recovery actor checks the machine has room, then takes a
  **pre-update dump** (`pg_dump --format=custom`) into `dumps/` in machine state, and checks it
  reads back. A dump that fails, does not fit or does not read back refuses the step
  `backup_failed`: the control plane was not replaced and the database was not touched. The
  last three dumps are kept.
- **Your own database.** Quasar never dumps, restores or resets it. The update asks you to
  confirm that you have a current backup of it (the console's checkbox); without it the step is
  refused `backup_unconfirmed` before anything stops.

A migrating update is **never restored automatically**. If the new control plane does not
verify, it is left running (it matches the migrated schema) and the old one stays kept. The
failed attempt names its dump, and its output ends with the one command that goes back, run on
that machine:

```bash
docker exec quasar-recovery quasar-recovery restore --dump <name> --to <version>
docker exec quasar-recovery quasar-recovery restore --to <version>   # your own database, once you restored your backup
docker exec quasar-recovery quasar-recovery restore --list           # the dumps kept here
```

`--to` is the version the control plane was on. The restore checks the dump before touching
anything (checksum, readable, schema matches the version named), holds every control plane off,
loads the dump into a fresh database, starts that version's control plane and waits for it to
report healthy; a restart part-way continues it. Details: `docs/configuration.md` "A migrating
control-plane update, and `restore`".

### After restoring a pre-update dump

Before you restore, note which host settings changed since the dump.

**Only the control plane goes back.** Agents and recovery actors stay on the newer release:
revert each host from Fleet afterwards ("Reverting an agent" below).

**After a restore, the database is older than the hosts' agents.** From 0.6.10 on, the control
plane handles both things that follow:

- **Setting changes.** An agent refuses a change numbered lower than one it already took. When
  each agent reconnects, the control plane renumbers that host's settings above the agent's.
  Saved values do not change. A renumbered setting shows as pending until the host confirms it;
  one that needs a host restart waits for your approval, even if the value is the same.
  A setting you changed after the restore and before its host reconnected can still be
  refused by the host (`revision_conflict`) when one of its values is Automatic or left to the
  deployment setting. It shows as failed, or, if it needs a host restart, stays pending after
  you approve it: save it again.
  A setting that needs a host restart is offered for approval again when the restored record
  says it is applied and the host verifiably runs something else.
- **A host held for "Agent journal review".** A host that restarted for a setting change after
  the dump was taken stays `draining`: its agent's journal records a change the database has no
  record of. In Fleet, open the host and choose **Review entries** on that line, check the
  list, and accept it as restored history. The host takes sessions again within a few seconds.
  Accepting changes no setting and runs nothing on the host.
  - A change the agent is still working on cannot be accepted. Open the list again when the
    agent has finished it.
  - An `uncertain` entry cannot be accepted, and there is no repair for it yet. Removing the
    host and adding it again does not help: the agent keeps its journal on the machine, and the
    re-added host stays held.

**Both need the version you go back to to be 0.6.10 or later**, because the control plane that
runs after a restore is the older one. A restore back to 0.6.8 or earlier has neither: there a
held host stays held (uncordoning it or restarting the control plane does not clear it) until
that control plane is updated to 0.6.10 or later again, and setting changes are refused until
enough later edits pass the agent's numbering.

After a restore, **Apply history** shows an update that had worked as failed: "The update worked
and was then rolled back", reason `rolled_back` in the API. The dump holds that update still in
progress, so the restored control plane asks the recovery actor how it ended. The actor is not
part of the restore and stays on the newer release, so what counts is **its** version:

- **Going back from 0.6.10 or later**, to any release: the history is right. A console older than
  0.6.10 has no text of its own for this and words it "Failed · not restored". Nothing more to
  do; do not run the restore again.
- **Going back from 0.6.8 or older**: the history still says the update succeeded. The version
  shown for the control plane is right in every case.

The actor keeps its last 16 finished attempts; for an older update the history says it did not
finish in time.

For a fleet update that was in progress in the dump, the run ends failed and lifts its own hold
on the hosts.

**On Podman, a restore back to 0.4.1 or earlier (or an older `edge` build) ends `unhealthy`
after 300 s although it worked.** Those control planes have no health check of their own and
Podman keeps none from a published image, so the restore cannot see one report healthy
(`state=running health=none`). The dump is loaded and that version's control plane is left
running on it.

- **Check it yourself**, on that machine: `curl -fsS http://localhost:8080/health`
  (`QUASAR_HTTP_PORT`) answers `{"status":"ok","db":"ok"}`, and the console signs you in.
- **Do not run the restore again.** It would load the dump a second time and drop whatever was
  written since.
- The control plane gets a health check with its next update to a release after 0.4.1.

Docker is not affected, and neither is a restore between two releases after 0.4.1.

### Reverting an agent

A host row also offers **Revert** once that host has one succeeded update behind it: an apply
with the digests recorded as `previous_digests` on its last succeeded attempt. On an owned host a
revert replaces the agent first, then the recovery actor, and never goes below the control
plane's floor. **The control plane is never revertible from the console, at any depth**: the
only way back is a restore of a pre-update dump. Agents never move above the control plane's own
release (`release_above_control_plane`).

**Before reverting a host to 0.6.4 or older,** unset any of the settings 0.6.4 and later added
(`QUASAR_WT_CAPACITY`, `QUASAR_WT_REF_RECOVERY`, `QUASAR_NON_REF_P`, `QUASAR_WT_AUDIO_PACING`,
`QUASAR_WEBRTC_PACER`) on that host:
`docker exec -it quasar-recovery quasar-recovery reconfigure --yes QUASAR_WT_CAPACITY=` (one per
setting you set). The recovery actor of those releases refuses a machine whose saved settings
name one it does not know, and every later update of that host then fails (`recreate_failed`).
If a host is already stuck that way, remove the key from the recovery actor's `machine.json` by
hand, then apply again. From 0.6.5 the actor skips a setting it does not know (it logs
`actor-agent-variable-unknown`, does not pass it to the agent, and `reconfigure` can unset it),
so a revert to 0.6.5 or later needs none of this.

Without reverting: 0.6.8 sends WebRTC with `max-queue-ms=10`; set `QUASAR_WEBRTC_PACER=max-queue-ms=30` to get 0.6.7's pacer back (on an owned install via `quasar-recovery reconfigure`).

### Installing updates automatically

**Off by default.** Settings ▸ Platform updates ▸ *Install updates automatically*
(`platform_auto_apply`). With it on, Quasar applies a detected release through exactly the fleet
run **Update Quasar** starts, when release detection next runs (Jobs ▸ **Platform release
detection**; move the job and you move the update hour).

- **A release that changes the database is never installed this way.** It is still listed and
  waits for you.
- **An automatic update is never forced**: it always waits for sessions.
- **A failure stops that release, not the feature.** Quasar does not retry that release
  automatically; a newer one is still installed, and applying the failed one yourself clears the
  block. A run you cancel is not a failure.
- **Where to read what happened.** Jobs ▸ Platform release detection ▸ its latest run: the
  summary carries `auto_apply` — `started` with the run id, or why not (`carries_migration`,
  `no_release`, `not_eligible`, `in_flight`, `failed_before`).

### Developer apply

An admin can apply an arbitrary digest set from an allowlisted registry namespace to one owned
target, without it being published as a release: the product lane's way to test a branch build
on the path users run. It is never offered and never unattended. Setup and rules:
`docs/configuration.md` (`QUASAR_UPDATER_ALLOWED_NAMESPACES`, `QUASAR_PLATFORM_INSECURE_REGISTRIES`).

---

## App-image updates and the Steam preset

App images (Admin ▸ Library ▸ Images) update separately from platform releases, on every kind of install. If your Steam app uses a runtime preset you made yourself, rather than the one the Steam image installed, add `STEAM_STARTUP_FLAGS=-bigpicture` to it to keep Big Picture on the plain Steam app.

## Back up the database

**Quasar's own database** lives in the `quasar-postgres-data` volume. The recovery actor dumps it
before every update that changes it (above), and keeps the last three. For a backup of your own,
off the machine:

```bash
docker exec quasar-postgres \
  pg_dump --format=custom --no-owner --no-privileges -U quasar quasar \
  > quasar-backup-$(date +%Y%m%d%H%M%S).dump
```

Keep the `.dump` file somewhere off the host: it is a full copy of your accounts, app catalog
and session history. The generated secrets (the database password and `QUASAR_SECRET_KEY`) live
in the `quasar-machine` volume; `QUASAR_SECRET_KEY` protects only values you can enter again (the
cover-artwork key, the release-notification signing secret).

**Your own database** is yours to back up, before any update that changes it.

`deploy/db-backup-restore-drill.sh` is a rehearsal of `pg_dump` and `pg_restore` in a disposable
Postgres, safe to run any time: `bash deploy/db-backup-restore-drill.sh`.

## The one-way migration rule

The control plane runs its database migrations on boot, and they only move forward. **Never run
a control-plane binary that is older than the migration version already applied to its
database**: it cannot start. The database is not damaged; the binary is asking for a migration it
was never built with, and says so in its log with the fix.

On an owned install Quasar enforces this: before a migrating control plane starts, the recovery
actor records the schema it may migrate to, and no control plane whose image declares a lower
schema is ever created, started or put back on that machine again, until a `restore` lowers it.
The only way back from a migration is a restore of a dump taken before it. On a source install
the fix is to redeploy the newer ref that has the migration (`deploy/redeploy.sh <va|nvidia> <ref>`),
not to hand-edit `schema_migrations`.

---

## When the recovery actor does not answer

The console reads a machine whose recovery actor does not answer as `updater_absent` ("No
recovery actor answers on this machine"), and nothing on it can be updated until it does. On
that machine:

```bash
docker ps -a --filter name=quasar-recovery
docker logs --tail 50 quasar-recovery
```

- **It is not there at all.** The seed re-creates it from the last verified recovery-actor
  image within 30 seconds, as long as the seed is running. A seed that is stopped re-creates
  nothing: start it again.
- **It is stopped (`Exited`), and its log ends normally.** It was stopped with `docker stop` or
  `docker kill`, and Docker never restarts a container stopped that way: a crash comes back in
  under a second, this does not. Nothing on the machine is replaced or recovered until it runs,
  and a replacement it had started waits; on the control plane's own machine, stopped after the
  old control plane, that means no control plane and no console. A running seed starts it again
  on its second look, 30 to 60 seconds later (`seed-actor-started`, ADR 0007 "An actor stopped
  from outside"), and it finishes the attempt where it stopped; with no seed running,
  `docker start quasar-recovery` does the same. To keep the actor stopped, stop the seed first,
  or run `uninstall` (#381).
- **It exits at start.** Its last log line names the reason by token (`docs/configuration.md`
  "Recovery actor" lists them).
- **A hand-over was interrupted and no actor starts.** The old actor is kept:
  `docker start quasar-recovery.kept 2>/dev/null || docker start quasar-recovery`.

`docker exec quasar-recovery quasar-recovery status` prints the machine's inventory and one line
for every service that is missing, unhealthy or in the way.

**The actor is older than what it manages.** An update whose `seed.json` write failed
(`token="actor-seed-file-not-updated"`) used to leave the file on the previous actor image for
good, so removing every actor container made the seed re-create an actor older than the
services it manages. Now the new actor writes the file again at every start
(`actor-seed-file-healed`; `actor-seed-file-stale` while the write still fails). It does so only
while the attempt that moved it is among the last 16 finished ones; after that a stale file only
gets the `actor-seed-file-differs` warning.

What this does not fix: an older actor that finds an update a newer actor left half done. What it
leaves running depends on how far the update got:

- **The update had not begun to stop the old service.** The update ends `failed` with `interrupted` and the old
  service keeps running, untouched, whether or not the update migrates the database. A previous
  actor from 0.6.10 or older that you start again after the newer one is gone does not have this
  rule: it goes on with the update.
- **The old service was already being stopped.** The older actor carries the update on: the new
  service runs once it verifies, and otherwise the old one is put back (a control plane whose
  update migrates the database is not; its output prints the `restore` command). If the new
  service needs a recipe this actor does not carry, it runs, but every start of this actor ends
  with `actor-resume-failed … recipe_unsupported` and the install pass stops there.
- **The older actor cannot read the update's record** (`actor-journal-unreadable`), which happens
  when the newer recipe uses a container setting it does not know. It changes nothing: a running
  service keeps running, one already stopped stays stopped, and every apply is refused `busy`
  until a newer actor is back.

To get out of any of these, bring the newer actor back. If the one running is `quasar-recovery.kept`,
remove it (`docker rm -f quasar-recovery.kept`): a running seed then starts or re-creates the
actor `seed.json` names. After a failed update, apply it again. If `seed.json` is stale too, on a
GPU host apply the release again from Fleet ▸ Releases: its first step moves the actor, which
rewrites `seed.json`. Then `docker exec quasar-recovery quasar-recovery status` shows the new digest.
On the control plane's own machine, combined or control-only, no release apply moves the actor:
the control plane reads up to date, and on a combined machine the host step never sends the
actor. Developer apply (Fleet ▸ Releases) can move it there, naming the new actor digest
together with the control plane's current one. On either machine, removing the actor container
does not help while `seed.json` is stale: the seed re-creates the old one.

**An owner conflict** is a container that looks like a Quasar service but lacks this
installation's labels: a leftover Compose stack, or a definition a stack manager still holds. The
recovery actor never acts on it, and the target reads **Blocked** naming it. Remove it, and the
stack or manager definition that re-creates it.

## Changing install-time settings, and taking a machine apart

- **Install-time settings** (home root, template root, release trust, app-container defaults) are
  recorded in machine state at the first install and change with `quasar-recovery reconfigure`, a
  verified replacement with the same images and new inputs. The role, node name, database and
  images are fixed at install. On a combined or control-only machine it also changes the
  control plane's inputs (the public host, TLS names, trusted proxies, HSTS, the `/play` off switch
  `QUASAR_PLAY_DOCUMENT`, the agent register window `QUASAR_AGENT_REGISTER_TIMEOUT_S`, ports), re-creating the
  control plane first. Naming a reverse proxy, which sign-in through a proxy on the HTTP port
  needs (#604), is one: `docker exec -it quasar-recovery quasar-recovery reconfigure --yes
  QUASAR_TRUSTED_PROXIES=<proxy address>`. Turning on HSTS (opt-in, off by default) is another:
  `reconfigure --yes QUASAR_HSTS_MAX_AGE=<seconds>`; it pins the whole host name for that long, so
  read the warning at `QUASAR_HSTS_MAX_AGE` in `docs/configuration.md` first. Restoring back to a release before HSTS was settable turns it off until the next update. `docs/configuration.md`
  "Changing machine inputs: `reconfigure`".
- **A GPU host** is removed from the console: the host → **Remove host** drains it, then removes
  its agent and recovery actor. Any machine can be taken apart on the machine with the recovery
  image's `uninstall`, which keeps the database, machine state and homes unless `--purge`.
  `docs/configuration.md` "Taking a machine apart".
- Removing or redeploying the **seed** in your stack manager never stops or removes Quasar.

---

## Replacing an install made from the Compose files

An install started from `deploy/docker-compose.yml` and `deploy/.env` is not converted in place.
It keeps running its release, and its console shows no newer release rather than an error: the
releases that ship owned installs publish only the format-2 manifest, which an older control
plane cannot read, and their edge builds use the `o2-` tags it never resolves. So nothing forces
the move, and the old stack keeps working while you prepare it.

Moving over is a **fresh install that loads the old database before it first starts** (#380).
Accounts, the app library, profiles and settings carry over, and the new control plane migrates
the data forward on its first boot. Every host is added again, under its old node name, which
keeps its history and its homes. The site's "Move a Compose install" is the operator guide; in
short:

1. **Write down** each host's node name and every machine's home root, and keep `deploy/.env`.
2. **Stop the old control plane and agents, not the database**:
   `docker compose -f deploy/docker-compose.yml stop quasar-control-plane quasar-node-agent`
   on the control-plane machine, and `docker compose --project-directory /opt/quasar-agent down`
   on every other GPU host.
3. **Dump it, custom format**:
   `docker compose -f deploy/docker-compose.yml exec -T quasar-postgres pg_dump -Fc -U quasar quasar > quasar-move.dump`
   (it starts `PGDMP`), then `docker compose -f deploy/docker-compose.yml down`, **no `-v`**.
4. **Install the first machine with the seed and `QUASAR_AWAIT_RESTORE=1`**, the same home root,
   and on a combined machine `QUASAR_NODE_NAME` set to the old `NODE_NAME`. It installs Quasar's own
   Postgres and holds the control plane (and a combined machine's agent) back
   (`token="actor-awaiting-restore"`, then `actor-control-plane-held` on every start).
5. **Load the dump**: `docker exec -i quasar-recovery quasar-recovery restore --dump - < quasar-move.dump`.
   It refuses, with nothing changed, a file that is not a whole custom-format dump of a Quasar
   database, a dirty one, and one whose schema is newer than the installed control plane's; then it
   loads it, sets every host the old install recorded offline, creates the control plane and waits
   for it to report healthy (its first boot migrates the data). A failure before the control plane
   is created keeps nothing: run the same command again.
6. **Sign in with the old admin account** and add each GPU host from Admin › Fleet › Add host under
   its old node name. Stored credentials (Admin › Settings) were encrypted with the old
   `QUASAR_SECRET_KEY`: enter each again. Sign-ins carry over with the database.
7. **Keep the old volumes and `deploy/.env`** until the new install is verified. The move only reads
   them: `docker compose -f deploy/docker-compose.yml up -d` (and each GPU host's
   `docker compose --project-directory /opt/quasar-agent up -d`) brings the old stack back as it was.

A database of your own (`QUASAR_DATABASE_HOST`) is restored with your own tools before the
install's first start; `QUASAR_AWAIT_RESTORE` is refused with it.

## Legacy Compose installs

A stack made from the Compose files keeps working on the release it has. It has no recovery
actor, so the console never updates it (its targets read `updater_absent`); it can still be moved
by hand between the releases published **before** owned installs, with those releases' own files.

### Upgrading a registry install

A **registry install** runs published images pinned by digest in `deploy/.env`. It upgrades by
re-pinning the two digests and recreating the two containers they name. Take the digests from
that release's `platform-release-manifest.json` asset (control-plane, then node-agent). The
admin Releases page shows the same commands for a target with no recovery actor.

```bash
# 1. Pin the release's digests — the two lines in deploy/.env.
QUASAR_CONTROL_IMAGE=ghcr.io/accreleus/quasar/quasar-control-plane@sha256:<control-plane digest>
QUASAR_AGENT_IMAGE=ghcr.io/accreleus/quasar/quasar-node-agent@sha256:<node-agent digest>

# 2. Pull the pinned images and recreate only those two services.
docker compose -f deploy/docker-compose.yml pull quasar-control-plane quasar-node-agent
docker compose -f deploy/docker-compose.yml up -d --force-recreate --no-deps quasar-control-plane quasar-node-agent
```

- **Repeat every `-f` you deploy with**; a compose invocation that drops an overlay recreates the
  containers without it.
- **Recreating the node agent ends every session on that host**, and **recreating the control
  plane runs migrations**, so the one-way rule applies from that moment.

### One-time: the control-plane TLS volume's ownership

Only for a stack that was built from source before both control-plane images ran as uid 1000,
and only once. A root-owned `quasar-control-tls` volume makes a published control plane
crash-loop with `tls: write TLS key ... permission denied`. Give the volume to uid 1000:

```bash
docker volume ls --format '{{.Name}}' | grep quasar-control-tls
docker run --rm -v <that name>:/t alpine chown -R 1000:1000 /t
docker compose -f deploy/docker-compose.yml up -d --no-deps quasar-control-plane
```

`deploy/redeploy.sh` does this on every deploy that touches the control plane.

## Source installs (the contributor lane)

A source install builds its own images from a checkout. It is never updated from the console
(its targets read `install_mode_source`, with the redeploy command beside them) and a recovery
actor never acts on it. It is contributor tooling, not a supported install.

1. Back up the database (as for a legacy stack: `docker compose ... exec -T quasar-postgres pg_dump ...`).
2. Redeploy. On a host set up with `deploy/redeploy.sh`, one command rebuilds every component
   from the ref you name, brings the stack back up and waits for it to report healthy (which is
   also waiting for any migration):
   ```bash
   deploy/redeploy.sh <va|nvidia> <ref>
   ```
   `va` for an AMD/Intel host, `nvidia` for an NVIDIA host. If only the control plane changed,
   `deploy/redeploy.sh <va|nvidia> <ref> control` (or `make redeploy-cp HOST=<host>`) takes about
   a minute and leaves the agent and its sessions alone.
3. Confirm the stack is healthy and on the version you expect.

A fresh source stack's agent enrolls with a token this control plane minted (Admin › Fleet › Add
host, then `ENROLLMENT_TOKEN` in `deploy/.env`, as `deploy/.env.example` describes): there is no
fleet-wide static enrollment token.

---

## Release notifications

The Releases page shows a banner when an update appears. That only helps someone who is looking
at it. **Fleet ▸ Releases ▸ Notifications** takes a webhook URL and POSTs one message when the
detector finds a release this instance could move to. A webhook rather than email: a URL and a
POST already work with Slack, Discord, ntfy, or a script behind a reverse proxy.

### Wiring one up

1. Get an incoming-webhook URL from wherever you want the message. Slack: *Incoming Webhooks* →
   *Add New Webhook to Workspace*. Discord: channel *Settings* → *Integrations* → *Webhooks* →
   *New Webhook* → *Copy Webhook URL*. ntfy: `https://ntfy.sh/<your-topic>`.
2. Paste it into **Webhook URL** and press **Save URL**.
3. Press **Send test**. A test goes out whether or not notifications are switched on, and it
   records nothing.
4. Press **Turn notifications on**.

**The URL is a credential.** Quasar never shows it in a log line, in the audit record of the
setting change, or in a delivery error.

### What is delivered

One `POST` with a JSON body:

```json
{
  "event": "platform.release.detected",
  "sent_at": "2026-09-08T02:00:11Z",
  "text":    "Quasar 0.2.4 is available. This instance is on 0.2.3 — open Fleet ▸ Releases to apply it.",
  "content": "Quasar 0.2.4 is available. This instance is on 0.2.3 — open Fleet ▸ Releases to apply it.",
  "instance": { "version": "0.2.3", "source_commit": "abc1234", "schema_version": 78, "channel": "stable" },
  "release":  { "id": "…", "channel": "stable", "version": "0.2.4", "source_commit": "def5678",
                "built_at": "…", "schema_version": 79, "prerelease": false,
                "compare_url": null, "notes_excerpt": "### Added\n- …" }
}
```

`text` and `content` are the same sentence under the two field names Slack and Discord read.
`notes_excerpt` is bounded; the full notes are on the Releases page.

### Signing (optional)

A receiver you wrote yourself can ask for proof: store a secret under **Secrets → Release
notification signing secret** (or set `QUASAR_PLATFORM_RELEASE_WEBHOOK_SECRET`). Every delivery
then carries

```
X-Quasar-Timestamp:     1757295611
X-Quasar-Signature-256: sha256=<hex HMAC-SHA256(secret, "<timestamp>.<raw body>")>
X-Quasar-Delivery:      <one per notification, repeated across its retries — dedupe on it>
```

Verify by recomputing over the **raw** body you received and comparing in constant time:

```python
# flask, for illustration
import hashlib, hmac, os, time
secret = os.environ["QUASAR_WEBHOOK_SECRET"].encode()
ts   = request.headers["X-Quasar-Timestamp"]
want = "sha256=" + hmac.new(secret, ts.encode() + b"." + request.get_data(), hashlib.sha256).hexdigest()
assert hmac.compare_digest(want, request.headers["X-Quasar-Signature-256"])
assert abs(time.time() - int(ts)) < 300          # reject a stale replay
```

### Rules worth knowing before you rely on it

- **The same release is announced once**, and a fresh install does not announce its back
  catalogue.
- **A failure retries, then stops**: a few times within the pass, then on each following
  detection pass, up to five passes. The Notifications card shows the last attempt and its
  error; the detection job's run summary carries `notify`, `notify_reason` and
  `notify_status_code`.
- **A failing webhook never fails detection.**
- **`https` only, and public addresses only**: a receiver on the LAN or on localhost is not
  reachable; put a public https endpoint in front of it. `QUASAR_PLATFORM_WEBHOOK_HOSTS` narrows
  the destination further (`docs/configuration.md`).
- Clearing the URL switches notifications off in the same save.

---

## Cutting a release

This is for a maintainer publishing a new Quasar version, not for a self-hoster upgrading one.

`make release VERSION=x.y.z` (`scripts/release/release-cut.sh`) is the one command: on a clean
`main` that matches `origin/main`, it moves `CHANGELOG.md`'s `## Unreleased` section into a dated
`## X.Y.Z — YYYY-MM-DD` section directly above the old one, leaving a fresh empty
`## Unreleased`, commits that (`chore(release): x.y.z`), tags the commit `vX.Y.Z` (annotated),
and pushes both. Pushing the tag triggers the tag-push release lane
(`.github/workflows/images.yml`): it builds and validates the control-plane, node-agent and
recovery-actor images, promotes them, and publishes a GitHub Release whose body is that
version's changelog section, with a `platform-release-manifest.v2.json` asset naming the three
images by digest and the floor ([schema](../scripts/release/platform-release-manifest.md)).
Before it publishes, `scripts/release/check-release-compatibility.sh` refuses a release whose
recovery actor cannot render its images' recipes or reach back to the floor, or whose floor lies
above the previous release. No format-1 `platform-release-manifest.json` is published, so a
control plane from before owned installs is never offered the release. The release notes end
with an "Install or upgrade" section generated from the manifest. Publish the public
documentation from the released tree after this workflow succeeds (`pages.yml` is manually
dispatched).

It refuses — with a one-line reason, before touching anything — unless:

- the repo is on `main`, with a clean working tree that matches `origin/main`
- `VERSION` is strict semver (`X.Y.Z`, an optional `-prerelease` part is allowed for a release
  candidate; no leading `v`, no build metadata) and strictly newer than the newest existing `v*`
  tag
- the `## Unreleased` section is non-empty

**Signed tags (GitHub's "Verified").** Set `QUASAR_RELEASE_TAG_SIGNING_KEY` to the path of an
OpenSSH private key, kept outside the repository and registered on the releasing GitHub account
as a *signing* key (Settings › SSH and GPG keys). The cut then SSH-signs the release commit and
the tag and verifies the tag against that key before it pushes anything; an unusable key refuses
the cut before anything is written; a key with a passphrase is refused, since the cut never
prompts. Set `QUASAR_RELEASE_TAG_SIGNING_PUB` to the public key registered on GitHub to make the
cut check it is signing with that key. Needs git 2.34 or newer and `ssh-keygen`. This key is not the release-manifest key of "Signing platform
releases": keep the two separate. Unset, the commit and tag are unsigned.

It never merges `develop` into `main` for you — that merge, and the operator sign-off it requires
(`CLAUDE.md`, "Git branching & environments"), happens first, by hand. Add `DRY_RUN=1` to see the
changelog diff and the exact git commands it would run without executing any of them:

```bash
make release VERSION=0.2.0 DRY_RUN=1   # preview
make release VERSION=0.2.0             # cut, commit, tag and push v0.2.0
```

A prerelease tag (`v0.2.0-rc.1`) runs the same workflow and publishes a GitHub prerelease instead
of a stable release.

---

## Signing platform releases

On by default (#621). Every release publishes a detached signature over its manifest, and every
machine's recovery actor verifies it with the org's public key before applying a named release.
What gets installed is still the pinned digest (ADR 0001); the signature answers whether the
digest set came from whoever holds the release key. Format:
`scripts/release/platform-release-signature.md`. Decision record:
`docs/adr/0003-release-signatures.md`.

### The publishing half

The org's key is `quasar-release-2026`. Its private half is the secret
`QUASAR_RELEASE_SIGNING_KEY` of the GitHub environment `release` (deployment policy: tags `v*`),
beside the environment variable `QUASAR_RELEASE_SIGNING_KEY_ID`. Only a run on a `v*` tag can use
the `release` environment, and the Images workflow's `release` job is the one job that names it; a
repository secret would be readable by every workflow run.

1. **Cut a release as usual.** The `release` job signs the manifest right after it validates it,
   verifies its own signature before uploading anything, and attaches
   `platform-release-manifest.v2.json.sig` beside the manifest. It also checks that signature
   against the org key compiled into the actor (`DEFAULT_TRUSTED_KEYS` in
   `node-agent/crates/quasar-recovery/src/trust/signature.rs`, read by
   `scripts/release/org-release-keys.sh`), so a release signed by a key the default machines do not
   trust fails the job. With no secret configured, a tag release of `accreleus/quasar` fails; a
   fork's warns and publishes unsigned, which every verifying machine refuses (`signature_missing`).
2. **Check the release**:

   ```bash
   gh release download vX.Y.Z --pattern 'platform-release-manifest.v2.json*'
   scripts/release/verify-platform-release-manifest.sh \
     --manifest  platform-release-manifest.v2.json \
     --signature platform-release-manifest.v2.json.sig \
     --public-key quasar-release-2026:dvZHzSFv+4+++Ci+XrbakCozOv/13bsAGEo8nyemhZg=
   ```

3. **A release published unsigned** is signed by hand, by the key holder:
   `scripts/release/sign-platform-release-manifest.sh --manifest platform-release-manifest.v2.json --output platform-release-manifest.v2.json.sig --key-id quasar-release-2026 --key-file <private key PEM, outside the tree>`,
   then `gh release upload vX.Y.Z platform-release-manifest.v2.json.sig --clobber`. The releases
   published before signing was on (v0.4.0 to v0.6.3) get their `.sig` this way, by the
   maintainer. A named apply or revert to a release with no `.sig` is refused
   `signature_missing`.

A fork that publishes its own releases makes its own key (`scripts/release/new-release-signing-key.sh`,
off CI, never inside the working tree), puts it in its own `release` environment, and gives its
machines its public key (`QUASAR_UPDATER_TRUSTED_KEYS`) and its release URL
(`QUASAR_UPDATER_MANIFEST_BASE_URL`), or runs `off`.

### The verifying half

With nothing recorded, a machine verifies (`QUASAR_UPDATER_SIGNATURE_MODE=verify`) against the
org's key compiled into the actor. A machine that recorded a mode or keys at install, or with
`reconfigure`, keeps them.

- **`verify`** (the default): a named release with a bad signature, an untrusted key, a manifest
  that does not name the request's digests, or no signature at all is refused. A request that
  names no version (a developer apply, an edge build, a revert to an unnamed build) is applied,
  with a WARN, because no published manifest could have signed it.
- **`require`**: also refuses a request that names no version, `signature_missing`.
- **`off`**: fetches and checks nothing, ADR 0001 trust (the pinned digest and the namespace
  allowlist).

**Detection checks too (#824).** Under `verify` or `require`, the control plane's own actor also
grades each new stable release's signature when detection finds it, over the bytes the control
plane fetched. A release with a missing or bad signature is never listed, notified or
auto-applied; the detection run in Fleet ▸ Jobs counts it under `manifest_invalid` and names it
in `manifest_errors`, and the control plane logs `platform release manifest rejected`. If the
actor does not answer, the release is refused for that pass and tried again on the next. A
release listed before the check was on stays listed (the apply gate still refuses it).

**Machines that must opt out.** The verifying fetch has no proxy client and trusts the public
web roots only, so a machine that reaches GitHub only through an HTTPS proxy, through a mirror
behind a private certificate authority, or not at all fails closed: every stable apply is refused
`signature_invalid`, while the console still offers the release (the control plane's egress uses
the proxy). Such a machine runs `off`:

```bash
docker exec -it quasar-recovery quasar-recovery reconfigure --yes \
  QUASAR_UPDATER_SIGNATURE_MODE=off
```

### Rotating the key

Both sides are lists, which makes this a period rather than a flag day. A machine on the default
trusts the keys compiled into its running actor, and the actor that applies a release is the one
already running, so a new key reaches the default one release before anything is signed with it
alone.

1. **Generate the new key** (`scripts/release/new-release-signing-key.sh --out <path outside the tree> --key-id quasar-release-2027`)
   and ship a release whose actor trusts both (`DEFAULT_TRUSTED_KEYS` in
   `node-agent/crates/quasar-recovery/src/trust/signature.rs`, with its pinning vector in
   `testdata/recovery/trust-vectors/config.json`). A machine that set its own
   `QUASAR_UPDATER_TRUSTED_KEYS` adds the new key with `reconfigure`:
   `QUASAR_UPDATER_TRUSTED_KEYS=quasar-release-2026:<old>,quasar-release-2027:<new>`.
2. **Sign the next releases with both keys**: move the *new* key into the `release` environment's
   primary secret and the *old* one into the previous-key pair; the release job signs with both
   when both are set.

   ```bash
   gh secret   set QUASAR_RELEASE_SIGNING_KEY             --env release --repo <owner/name> < <new key>
   gh variable set QUASAR_RELEASE_SIGNING_KEY_ID          --env release --repo <owner/name> --body 'quasar-release-2027'
   gh secret   set QUASAR_RELEASE_SIGNING_KEY_PREVIOUS    --env release --repo <owner/name> < <old key>
   gh variable set QUASAR_RELEASE_SIGNING_KEY_ID_PREVIOUS --env release --repo <owner/name> --body 'quasar-release-2026'
   ```

   Signing an existing release's manifest by hand does the same thing —
   `sign-platform-release-manifest.sh … --append <the existing .sig>` — followed by
   `gh release upload <tag> platform-release-manifest.v2.json.sig --clobber`.
3. **Drop the old key** from the compiled default (and from every machine that set its own list)
   once every machine runs an actor with the new one and every release you might still apply or
   revert to is signed by it. Then delete `QUASAR_RELEASE_SIGNING_KEY_PREVIOUS` and its label
   variable.
4. **Destroy the old private key.**

If a key is **compromised**, step 3 comes first and immediately, and any release signed only by
it must be re-signed and its `.sig` asset replaced. A machine on the default trusts only the keys
compiled into its running actor, so a fix release signed only by the new key is refused
`signature_invalid` there. Until the release whose actor carries the new key is applied, each such
machine either names the new key (an explicit list replaces the compiled default, so the
compromised key is no longer trusted):

```bash
docker exec -it quasar-recovery quasar-recovery reconfigure --yes \
  QUASAR_UPDATER_TRUSTED_KEYS=<new-id>:<new-key>
```

or runs `QUASAR_UPDATER_SIGNATURE_MODE=off` for the update and then goes back to `verify`. A
release cannot revoke a compiled-in key on a machine that never updates: that machine trusts the
compromised key until its operator applies an update or runs `reconfigure`.

## See also

- [`../CHANGELOG.md`](../CHANGELOG.md): what changed in each released version
- [`docs/configuration.md`](configuration.md): the seed, the recovery actor and every variable
- [`deploy/README.md`](../deploy/README.md): the Compose files, as contributor tooling
- [`deploy/db-backup-restore-drill.sh`](../deploy/db-backup-restore-drill.sh): the backup/restore rehearsal
