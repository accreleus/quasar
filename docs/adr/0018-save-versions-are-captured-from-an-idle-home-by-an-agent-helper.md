---
status: proposed
date: 2026-12-25
---
# Save versions are captured from an idle home by an agent helper

Requested in #1816: keep game saves apart from the rest of a user's home, easy to back up, in
several versions. The request names hoard and Ludusavi. We propose that **the node agent copies
each game's saves out of a home once nothing uses that home, through an unprivileged helper built
on Ludusavi, into a save store beside the home root on the same host**. Quasar keeps up to 10
versions of each game. Only the user can download or restore one, from their account page. The
feature is off until an admin turns it on. Nothing is built, and the contract text needs sign-off.

## What exists today

- **A home is one directory on one host**: `{home root}/{user}/{app}`, bound read-write into the app
  container (`control-plane/internal/storage/storage.go`, `EnsureHome`). Every Steam game of a user
  shares the Steam app's home (`RequireHome`). Saves, settings, installed games and Steam's sign-in
  files sit in it together.
- **The host is fixed by a claim** per user and canonical app (`managed_home_claims`, migration
  0090, `internal/session/home_claim.go`). Placement never moves a home; #332 is the request to.
- **A home in use is known twice.** The control plane sets a hold on the claim before it sends a
  launch or swap. Once the launch was sent, only the agent's cleanup proof clears it
  (`internal/session/home_hold.go`, `node-agent/src/home_cleanup.rs`). An agent without
  `terminal_home_cleanup_v1` gets no hold. The agent also checks live containers and mounts before
  it deletes a home, and refuses when it cannot tell (`node-agent/src/session/storage_liveness.rs`).
- **Deleting is delayed.** An admin's delete tombstones the home. The agent removes it after 24
  hours, or at once when the user is gone (`internal/storage/agent_gc.go`,
  `node-agent/src/session/gc.rs`).
- **A parked Steam still uses its home.** With Hot Loading, Steam stays running after a game exits
  (`internal/session/warm_steam.go`). By default the park ends 10 minutes after the last library
  heartbeat, and the hold ends with it.
- **A shared Steam library** (amendment 53) mounts the Steam home's data directory into a desktop
  session. That session holds both claims.
- **Library drives** (#1831, a design that is not in 0.6.9) put games on a second disk in one folder per
  user. Proton keeps a game's prefix in the same library as the game [1], so **the saves of a game on
  a drive are on the drive, not in the home**.
- **The only backup is `tar` of the whole home root** (`site/src/content/docs/operations/backup.mdx`).

## The tools, compared

| | Ludusavi | hoard | Snapshot of the home |
|---|---|---|---|
| Knows which files are saves | Yes, from its manifest | Yes, from a catalogue built from the same manifest | No |
| Shape | A program that runs and exits | A server plus a daemon that watches processes | A file-system feature or `tar` |
| Versions | Full and differential, with a limit per game | Every save, deduplicated | One per snapshot, of everything |
| Restore one game | Yes | Yes | By hand |
| Licence | MIT | AGPL-3.0 | n/a |

**Ludusavi** [2]. First release July 2020; 0.32.1 is from 2026-12-24.
- Its manifest held 53,732 titles on 2026-12-25. 22,753 have file rules, and 20,182 of those carry a
  Steam id. 12,449 of the titles with file rules also use Steam Cloud. **A game without a rule is
  not covered.**
- It finds saves inside Proton prefixes and copies the prefix's `.reg` files when a game keeps saves
  in the registry. A Wine prefix given as its own root gets files only.
- It writes nothing when a game has not changed. It adds a version to its history only after the
  archive is written (`back_up`, `src/scan/layout.rs`).
- A restore checks the archive first and each file afterwards. **It does not delete files that are
  newer than the version** (`restore`, same file).
- 0.32.0 fixed two faults that matter here: an unreadable history file led the next backup to delete
  the older ones, and a damaged archive could overwrite good saves. Nothing older than 0.32 is
  acceptable.
- The Linux release binary links GTK 3, which the agent image does not have. The same code is
  published as a library without the GUI. Its author calls that API unstable.

**hoard** [3]. The repository dates from 2026-05-03 and 1.0.0 from 2026-07-05. There are 17 releases,
the latest 1.3.1 (2026-12-03), and about 1,057 commits, 1,034 of them by one account. Its security
policy says one person runs it. It is active and does more than Ludusavi, but it does not fit inside
Quasar: it brings its own accounts, device tokens and version database next to ours; its daemon
would run in every session with a credential in the home; and it reports the open game to its server
every 30 seconds with no off switch. It is a good choice for a user who wants to sync several PCs.

**Snapshots.** A btrfs snapshot covers a whole subvolume, and btrfs' own documentation says a
snapshot is not a backup [4]. Quasar's homes are plain directories. A reflink copy, which the agent
already uses for templates (`session/template.rs`), would be cheap where the file system has it and
hundreds of gigabytes where it does not. Every version would also hold the user's Steam sign-in
files, and going back would undo everything else in the home. An operator can still snapshot the
disk below Quasar.

**The catalogue's licence is a real constraint.** The manifest repository is MIT, but its data comes
from PCGamingWiki, which is CC BY-NC-SA [5]. hoard's own NOTICE warns about shipping that data beside
a paid product. So the data is never in a Quasar image, repository or release, and the feature must
work without it ("Which files are saves", below).

## The decision

### Where it runs

**In a helper container that the agent starts**, on the library-scan helper's pattern
(`session/library_scan/helper.rs`): no network, no devices, no capabilities, running as the owner of
the home and never as root. A capture binds the home read-only, at its usual container path, and one
save set's folder read-write. A restore binds them the other way round. A symlink a user planted
therefore leads nowhere the session itself could not reach.

- *Not the control plane*: it never touches a host file system (invariant 1).
- *Not the app container*: it writes the home while it runs, it is the user's own code, and each
  image would need the tool.

The helper is a small binary of our own in the agent image, built on the `ludusavi` library at an
exact version. Its store is ordinary Ludusavi format, so a stock Ludusavi can open it without Quasar.

### Which files are saves

Two sources, and either is enough:

- **Save folders set by hand.** An admin names the folders for a game tile or for an app with its own
  home. They count for every user of it. A path is relative to the home, `*` may stand for one path
  component (Steam's per-account folder needs that), and `..`, an absolute path, the home itself and
  Steam's own `config` directory are refused. A hand-set entry replaces the catalogue's rule for that
  game.
- **The catalogue**, Ludusavi's manifest. **It is off until an admin turns it on.** The switch first
  shows where the data comes from and its licence (CC BY-NC-SA: attribution, non-commercial,
  share-alike), and turning it on writes an audit entry. Only then does each host download it, by the
  commit and SHA-256 that the Quasar release names, as NVRTC is
  (`node-agent/src/cuda_runtime.rs`). The attribution and licence are stored beside the file. Every
  host uses the same rules, and a wiki edit reaches nobody until a release names a newer commit.
  Turning the catalogue off removes the file and stops captures that need it. Versions stay.

With neither, there is nothing to capture, and the Storage page says so.

### When

**After the last session on a home has ended**, by a host-scoped background job, `saves.capture`.
Clearing a hold makes the job due at once, and it also runs every 15 minutes. The rule is about
state: every home used since its last capture, and idle now, is due. A missed event, an offline host
or an agent restart therefore catches up by itself.

- **Before a launch: no.** Nothing has changed since the last capture, and the user would wait.
- **On demand:** an admin's "Run now" on the job. Idle homes only.
- **Before a restore:** always. The current state becomes its own version, so a restore can be undone.

**A home that may be written is never copied.** The control plane offers a home only with no hold, no
live or parked session, no tombstone, and an agent that proves cleanup. The agent then runs the
liveness check itself. Inside the agent, a per-home lock is taken by capture, restore, GC and every
path that mounts a home (launch, swap, console start).

**A launch always beats a capture.** It stops the helper, waits until the container is proven gone
(killed after 5 seconds), then mounts the home. The game being copied keeps its older versions and is
captured next time.

With Hot Loading this means one version after Steam has closed, not one per game played.

### Where versions live, and limits

```text
<saves root>/<save set id>/<game>/mapping.yaml
                                 /backup-<time>.zip
```

- The **saves root** is `QUASAR_SAVES_ROOT`, by default `saves` beside the home root. The template
  root's rule applies: absolute, never inside the home root. No app mount or library drive may
  overlap it.
- A **save set** is one user's versions for one canonical app on one host. Its folder is a UUID the
  control plane mints, so a renamed user or a deleted home does not lose it.
- **The default is the same disk.** It protects against a bad save, a broken game or a deleted home,
  not against a dead disk. An operator points the root at another disk, or backs up this one small
  directory instead of every home.
- Deleting a **home** keeps its versions: a broken home is when they are needed. The delete dialog
  says so, with their number and size. Deleting the **app** or removing it from a host keeps them
  too; they can be downloaded, and restored only where that home exists.
- A version goes away in four ways: the user deletes it, a limit removes it, an admin deletes it for
  space, or the **account** is deleted. The last removes every version as soon as the host confirms.
- Forgetting a **host** leaves its files on its disk, as with homes today. Quasar can no longer reach
  them, says so, and stops counting them.
- Throwaway test users are never captured.

**The limits.** An admin can change all three.

| Limit | Default | Counts |
|---|---|---|
| Versions per game | 10 | One game in one save set |
| Size per game | 1 GiB | All versions of that game together |
| Size per user | 10 GiB | All of the user's versions, over every app and host |

- **Making room removes that game's oldest versions, never its newest and never another game's.** If
  the new version still does not fit beside the newest one, it is refused with a message that names
  the limit and what to do. The user sees it on the game, an admin sees a count.
- **The helper applies the limits per game, before it writes.** Kept versions count at their stored
  size. The new one counts at its uncompressed size, which is known beforehand and is the safe side.
  The control plane adds up the user's total and sends the allowance that is left with each job. Two
  hosts capturing for one user at the same moment can go over by one run; the next is refused.
- **Lowering a limit deletes nothing by itself.** It applies at each game's next capture.
- The free-space floor for homes (`QUASAR_HOMES_FREE_SPACE_FLOOR_GIB`) also stops captures.

With the defaults, and saves that do not compress:

| One save is | Versions kept |
|---|---|
| up to 100 MiB | 10 |
| 300 MiB | 3 |
| 600 MiB | 1, and every later one is refused |
| over 1 GiB | none |

So **a game whose save is over half the size limit keeps its first version and never gets a newer
one** until the user deletes that version or an admin raises the limit. We accept this over the
alternative, dropping the only good copy before its successor is safe. The message has to be hard to
miss, because the old version looks like a current backup and is not.

### Download

The user downloads one version as a zip from Account ▸ Saves. The agent sends it through the control
plane, which passes it on and stores nothing. The browser never calls the agent (invariant 6). It
works while the home is in use, because it reads only the save store. The host must be online.

### Restore

1. The user picks a game and a version under Account ▸ Saves. The request is refused with
   `home_in_use` while a session or a parked Steam has the home.
2. The agent takes the lock, protects the chosen version from the limits, and **saves the current
   state as its own version**. If that fails, nothing is restored.
3. The helper checks the archive, writes the files and verifies each one.
4. If a launch came first, the restore ends as "a session started first". It never waits in a queue
   and changes a home later.

- **A restore never runs while the game runs.** The rule is wider than that: nothing may use the home,
  since Steam itself writes saves when it syncs.
- **The version saved before a restore may go over the size limits**, or a user at a limit could never
  restore. The free-space floor still holds. A game has at most one such version: the next restore
  replaces it once its own copy is safe.
- **A launch during a restore is refused** with a reason, and works again when the restore is done.
- **An interrupted restore bars the home.** A marker in the save set makes the next launch fail with
  a reason until the agent has finished the restore or put the captured state back.
- **Files written after the version stay.** The page says so: a game with numbered slots keeps its
  newer slots.
- **A Proton game must have run once in this home.** Without its prefix the answer is "start the game
  once first", because writing files into a missing prefix would leave half of one.

**Steam Cloud.** Steam syncs a game's files before and after each session [6], so it runs before the
game reads what we restored. Quasar does not touch Steam's sync records and does not switch Cloud
off. If Steam asks which copy to keep, the loader already shows that prompt
(`crates/quasar-launch-watch`, `CloudConflict`), and the restore page tells the user to pick the one
on this device. If the cloud copy wins, both states are still in the store. Cloud games are captured
too: Steam keeps the latest state, not a history we can offer.

**Another host.** A home has one host, so its versions are where they are needed. If a claim is
repaired onto another host, the old versions are listed with their host's name. They can be
downloaded but not restored. Moving them belongs with #332.

### Who sees what

| Who | Sees |
|---|---|
| The user | Their own games, times and sizes. **Only they can download or restore a version.** They can delete one. |
| An admin | Per user and app: folder id, host, last result, and the size and date of each version. May delete versions for space, with an audit entry. **Cannot open, download or restore one, and sees no game titles or file names.** |
| Fleet ▸ Jobs and logs | Counts and fixed reasons. Never a title, a path or a Steam id. |
| Whoever has root on the host | Everything, unencrypted, as with homes today. Quasar's rules bind its own pages and routes, not the owner of the disk. |

Titles reach the database only for the user's own page, and so also the database backup. Admins can
already see which app or tile a session ran; this adds nothing to that. The gate is the server's
(`RequireAuth`, `RequireAdmin`), not the page's.

### What fails closed

- Use of the home is unknown, or the agent is too old: no capture, no restore.
- The home belongs to root, or a folder that should be bound is missing: the home is skipped.
- The catalogue is missing or has the wrong digest: only games with hand-set folders are captured.
  Launches are not affected.
- A size limit or the free-space floor is reached: the new version is refused, and the newest stays.
- Some files of a game could not be read: that run counts as failed, and older versions stay.
- The version history cannot be read: Ludusavi refuses that game, and an admin sees the count.
- The host is offline when an account or a version is deleted: the deletion stays pending until the
  host confirms.

## Considered options

- **Run hoard's server and daemon.** Rejected above: second accounts, a credential in each home, a
  daemon in each session, and a project seven months old with one main author.
- **Ludusavi's own binary.** Its JSON output is a documented interface, but it brings GTK into the
  agent image or needs an image of its own. This is the fallback if the library proves unworkable.
- **`ludusavi wrap` around each game.** Covers a parked Steam, but it needs a launch option per game
  and runs as the user while Steam syncs.
- **Our own reader of the manifest.** Placeholders, prefixes, registry files and history are most of
  Ludusavi.
- **Versions on the control plane.** They would outlive a host, but all saves would then cross the
  network into a machine sized for a database.

## Not in the first version

Games on a library drive or another mount outside the home. Catalogue rules for anything but the
Steam app: emulators, other launchers and desktops need hand-set folders. That includes a native
Linux game played from a desktop, since its saves go to the desktop's home. Capture while Steam is
parked. Pinned versions, limits per game or per user, folders set by a user, uploading a save,
encryption, and syncing with a PC outside Quasar.

## Build plan

The contract amendment comes first. All of it is additive, and all of it needs sign-off.

1. **Capture.** *This is the smallest useful unit*: saves end up in one small directory, apart from
   the homes, in versions, and an operator can back up that directory instead of every home. Quasar
   offers no way to get a version back before unit 2, so units 1 and 2 belong in one release.
   Touches: `control-api.md` (the job, the switch, the limits, the catalogue switch, hand-set folders,
   the admin's list and delete), `schema.md` (`save_sets`, `save_versions`, `save_folders`),
   `agent-api.md` (a capability); the job, the trigger where holds clear and the deletion paths in the
   control plane; the helper, the per-home lock, the limits, the catalogue download and the root in
   the agent; the image contract; the settings, app and Storage pages with the home-delete dialog;
   `backup.mdx`.
   **Risk: medium.** It only reads homes, but the lock is on the launch path. Lab row: launch during a
   capture, on both GPU hosts, and measure the added wait.
2. **List, download and delete, for users.** Small, and independent of library drives. Touches: the
   `/v1/me/saves` routes, a request to the agent for one version's bytes, the account page.
   **Risk: medium.** It never writes to a home, but it is the first time saves leave the host: the
   route must prove the version is the caller's, and an admin's token must not open another user's.
3. **Restore, for users.** Touches: one route, an event job `saves.restore`, the launch refusal, the
   account page. **Risk: high.** It writes user data. Two review seats, a kill at every step of a
   restore, and real Steam Cloud games.
4. **Library drives.** Bind the user's drive folders as extra Steam roots, and skip the home when one
   is missing. Needs the agent part of #1831. **Risk: medium.** A partial view must not become the
   newest version.

## Read, and assumed

**Read on 2026-12-25:** the Quasar files named above on the 0.6.9 batch branch, the draft of
amendment 116, and the sources below, including Ludusavi's source at v0.32.1. The manifest counts
are our own count of that day's file. The GTK link was read from the released binary's headers.
Nothing was run.

**Assumed, to be measured in unit 1:** the library builds in our workspace without the GUI and does
what the program does, with the catalogue and with hand-set folders alone; one pass over a large
Steam home takes seconds; few games have a save over 512 MiB; a killed capture leaves the older
versions readable.

**Assumed, to be measured in unit 3:** what Steam does with a restored file when the cloud copy is
unchanged and when it is newer (Valve's page does not say); that Proton accepts a restored `.reg`
file from an older version of the same prefix.

## Decided

These were this record's open questions. They were decided on 2026-12-25 under the owner's
delegation, and the owner may still change them.

1. **The catalogue is never shipped.** An admin turns it on after seeing its source and licence, and
   Quasar then downloads it. The feature works without it, with save folders set by hand.
2. **Only the user restores or downloads their saves.** An admin sees sizes and dates and may delete
   for space, with an audit entry, and cannot open or restore them.
3. **Versions outlive the home they came from**, until the user deletes them, a limit or an admin
   removes them, or the account is deleted. The page says so when a home is deleted.
4. **10 versions and 1 GiB per game, 10 GiB per user, off by default, adjustable by an admin.** The
   newest version is never dropped to make room; the new one is refused with a clear message.
5. **Download comes before restore and before library drives.** It is small and depends on neither.
6. **A restore first saves the current state as its own version**, and never runs while that game is
   running.

## Sources

All read 2026-12-25.

1. Proton FAQ, "How does Proton manage WINE prefixes?":
   <https://github.com/ValveSoftware/Proton/wiki/Proton-FAQ>
2. Ludusavi: <https://github.com/mtkennerly/ludusavi> (`docs/help/roots.md`, `backup-retention.md`,
   `backup-structure.md`, `docs/cli.md`, `CHANGELOG.md`, `src/lib.rs`, `src/scan/layout.rs`) and
   <https://github.com/mtkennerly/ludusavi-manifest> (data branch at `83ae52b7`)
3. hoard: <https://github.com/rleeon/hoard> (`README.md`, `EXPLAINING.md`, `SELF-HOST_GUIDE.md`,
   `SECURITY.md`, `NOTICE`, releases, contributors)
4. btrfs, "Subvolumes": <https://btrfs.readthedocs.io/en/latest/Subvolumes.html>
5. PCGamingWiki copyright notice: <https://www.pcgamingwiki.com/wiki/PCGamingWiki:Copyrights>
6. Valve, "Steam Cloud": <https://partner.steamgames.com/doc/features/cloud>
