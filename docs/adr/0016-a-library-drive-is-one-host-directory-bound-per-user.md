---
status: proposed
date: 2026-12-25
---
# A library drive is one host directory, bound per user and wired into Steam by the Steam image

A **library drive** is a directory on one host that an admin offers to chosen users as an extra
place to install games, next to their managed home (`GLOSSARY.md`, **Home**). Each assigned user
gets their own folder on it, mounted at a fixed container path, and the Steam image adds that path
to the user's `libraryfolders.vdf` before Steam starts. Requested in #1831 (a hard disk beside the
SSD that holds the homes, without hand-editing the file per user). Nothing is built yet: this
record is the design, and its contract text still needs sign-off.

## Where the contract now differs

The contract text (`control-api.md` §Library drives, amendment 116, still a draft) was written
after this record and wins wherever the two disagree. The differences that matter:

- **No modes.** There is no `mode` field and no `single_user` drive; every drive gives each
  assigned user a folder of their own.
- **The folder is a UUID the control plane mints** per drive and user
  (`library_drive_folders`), not the user's id. A folder that may exist on the host without
  ever having run is detached and never reused.
- **Deleting a drive retires it.** Its root stays reserved, with its folder records, until an
  admin releases it. The roots of a host are sent to its agent with every command that builds
  an app container.
- **Placement reads drives in one case.** A host with a reserved root takes sessions only while
  its agent's connection supports drives.
- **A session's drives are fixed when it is scheduled** (`sessions.library_drives`). A drive or
  assignment write stops nothing and supersedes nothing: a claim or a park compares sets.

## Why the existing pieces are not enough

- **An app mount is the same directory for everyone.** A preset or app `mounts` entry gives every
  user of the app the whole tree. That suits a read-only library all users share, which already
  works since amendment 115 (#1822). It cannot give each user a private, writable folder.
- **Nothing writes `libraryfolders.vdf`.** #1822 reads it during a scan and finds games in
  folders it lists. Someone still has to add the folder, in every user's home, by hand.

What #1822 already gives a drive for free: once the drive's folder is in the user's file and in
the scan job's `scan_mounts`, the scan helper reads it read-only as the home's owner, refuses
symlinks, and the games become tiles. The agent's scan needs no change.

## The model

- **One drive is one directory on one host.** Fields: `name`, the library provider app it serves
  (the Steam app), `host_id`, `host_path`, `container_path`, `mode`, `enabled`. A home already
  lives on one host and a tile is pinned to it, so a drive on another host could never be used
  by that home. A fleet with the same share on two hosts declares two drives.
- **Two modes.** `per_user`: each user gets `<host_path>/<user id>`. `single_user`: the directory
  is bound as it is, for one user, so an existing Steam library can be taken over without moving
  it. The folder name is the user's id, never a name the user chose.
- **Assignment reuses the entitlement subjects**: everyone, or named users. A `single_user` drive
  takes exactly one user and never everyone. There are no groups, because Quasar has none.
- **At most 4 enabled drives per provider app and host**, and container paths are unique within
  that pair.
- **State is in Postgres** (invariant 5): `library_drives`, `library_drive_assignments`, and the
  drive ids a session started with on `sessions`. Admin routes under `/v1/admin/library-drives`
  own it, behind `RequireAuth → RequireAdmin`. The page is a "Library drives" section on Library
  ▸ Sources, under the provider it belongs to.
- **Host, paths, mode and app are fixed at creation.** Only `name` and `enabled` change later. A
  `per_user` drive switched to `single_user` would hand one user every other user's folder.
- **Quasar never deletes or moves drive data.** Deleting a drive, unassigning a user or deleting
  a user removes rows only.

## How a drive reaches a session

**The drive rides with the user's Steam data.** Every session that mounts the user's Steam data
directory for that provider app, on the drive's host, carries the user's drives: the Steam app,
its derived tiles, a desktop that shares the Steam library (amendment 53) and a parked session.
No other session does. Those sessions are already single-writer per user, so two Steam clients
never share one drive folder.

The control plane sends each drive in a new `library_drives` list on the assign and app-swap
messages, only to an agent that advertised `library_drives_v1`. It cannot ride in the opaque
`app.mounts` array like the home does: the agent has to know it is a drive, to prepare the folder
and tell the wrapper. For each entry the agent, in order:

1. **Validates** the shape, and refuses a root equal to, under or containing its homes, template
   or compatibility-tools root, or a container path equal to, under or containing the home's.
2. **Asks its own mount policy.** The root must be under a `:rw` entry of
   `QUASAR_APP_MOUNT_ALLOW`. The host still decides which of its paths a session sees; an admin
   token alone cannot expose a host directory.
3. **Prepares the folder through a helper**, the library-scan helper's pattern: an isolated
   container that binds the drive root and nothing else, with no network and no capabilities,
   running as the owner of the session's home and never as root. It requires the marker file
   `.quasar-library-drive` in the root (a regular file the host operator creates once), then for
   a `per_user` drive creates the user's folder with mode `0700` if it is absent, with steps
   that never follow a symlink (`nofollow_dir`).
4. **Binds** `<root>/<folder>` (or the root) read-write, `nosuid,nodev`, with a typed bind that
   never creates a missing source, and sets `QUASAR_LIBRARY_DRIVES` to the container paths.

The folder is created by the user that will write it, so the agent never changes ownership. The
operator makes the root writable by the app user. Isolation between users is the bind, not the
mode: sessions share one uid, and a session only ever sees its own folder.

**The marker is what makes an unmounted disk safe.** An unmounted disk leaves an empty mount
point. Without the marker the helper would create folders on the system disk and Steam would fill
it. With it, a missing or unmounted drive fails every check the same way.

**A drive that cannot be mounted fails the launch**, with a reason naming the drive: not allowed
by the host, marker missing, folder not creatable, or an agent too old to advertise the
capability. Launching without it would show the user's games as not installed and invite a
second download onto the home disk. The admin's way out is one switch: `enabled = false` takes
the drive out of every launch at once.

## Wiring `libraryfolders.vdf`

- **The Steam image's launch wrapper writes the entry, not the agent.** It already binds
  compatibility tools this way (ADR 0012). It runs inside the session container as the app user,
  so a symlink in the home can only reach what that session can already reach. The agent, which
  is root on the host, never opens a file a user can write for this feature.
- **Before Steam starts, at every start, and only then.** Steam does not re-read the file while
  it runs and rewrites it on exit (ADR 0012's finding for `config.vdf`).
- **Idempotent.** For each path in `QUASAR_LIBRARY_DRIVES` the wrapper makes `<path>/steamapps`,
  then looks for an entry whose `path` is that path. Present: the file is left byte for byte.
  Absent: one entry is added under the lowest unused index, written to a temporary file in the
  same directory and renamed over the old one.
- **Removing it in Steam does not stick.** The next start adds it again. Removing a library
  folder in Steam deletes no game, so nothing is lost either way, and the wrapper needs no record
  of what it wrote. An entry left behind after an unassignment is Steam's to handle, as an
  unplugged disk is.
- **The file is the user's.** The wrapper edits only a regular file of at most 1 MiB that it can
  parse, keeps its line endings, and leaves anything else untouched with a log line. It never
  blocks the start of Steam. A home with no file yet gets the entry at its second start.
- **Container paths are limited to `[A-Za-z0-9._/-]`**, so the value needs no quoting in the
  environment or in the file.

Four facts about Steam are assumed and are measured before the wrapper is written: which of the
two `libraryfolders.vdf` files Steam trusts, that an entry holding only `path` is accepted, what
Steam does with a file written before its first run, and what it does with an entry whose path
is missing.

## Several hosts, placement and Hot Loading

- **Placement does not know about drives.** A user's first Steam launch can still create the
  home on a host without the drive. The admin steers that with the existing app placement.
- **Hot Loading.** A parked session carries the drives it started with. Every drive or
  assignment write supersedes the parked sessions of that app on that host, and a claim adopts a
  parked session only when its recorded drive ids equal what a new launch would get.
- **A live session keeps its drives** until it ends. To keep one folder single-writer, a
  `single_user` drive cannot be reassigned or deleted while a live session mounts it.

## Security

- **The admin API validates both paths**: absolute, normalised, no `..`, `:`, `,` or control
  character, at most 1024 bytes, the deny list app mounts already use, and no host path equal
  to, under or over another drive's on that host or an app or preset mount's source.
- **No user ever chooses a host path.** A user contributes an id the server generated.
- **No cross-user read.** A session binds one folder, never the root. The agent re-checks
  everything it is sent and trusts the control plane for nothing but the user's folder name.
- **No privileged code follows a user's symlink.** The helper is unprivileged and touches only
  the root and the folder's own name; the scan helper already refuses symlinks; the wrapper is
  the user's own process.

## Considered options

- **A `{user}` placeholder in app mount sources.** No tables, routes or page. Rejected: no
  per-user assignment and no `single_user` drive, and the agent would still need to be told
  which mount is a drive. A first-class resource is what quotas and visibility will hang on.
- **The agent writes the file.** Works for images without the wrapper, and keeps the work in one
  repository. Rejected: root on the host would parse and rewrite a user's file, and the agent
  would learn a provider's file format on the launch path.
- **A fleet-wide drive with a path per host.** One more table for a case a home's host pin
  makes rare.
- **Launch without a missing drive.** Quieter, and Steam stays usable when a disk dies. Rejected
  for the reason above; `enabled` is the manual version of it.
- **A home-style folder name from the username.** Easier to browse, but needs a stored path per
  user and host so a rename cannot orphan data. The admin page shows each user's folder instead.

## Not in the first version

Groups. Drive-aware placement and moving a drive or home between hosts. A user-facing switch to
opt out. Quotas and usage on drives. Copying an existing library in. Read-only drives (a shared
read-only library is an app mount). Providers other than Steam. A host readiness line for the
allow list and marker (a launch failure says it). Stopping live sessions on unassignment.
Editing a drive's paths. Each is additive later; none is needed to install a game on a second
disk.

## New contract surface

All additive, all needing sign-off before anything is built.

- **`control-api.md`**: `GET` and `POST /v1/admin/library-drives`; `PATCH` and `DELETE
  /v1/admin/library-drives/{id}`; `PUT /v1/admin/library-drives/{id}/assignments`. Shapes
  `LibraryDrive`, `LibraryDriveWrite`, `LibraryDriveAssignments`. Error `409
  library_drive_in_use`. The launch failure reasons `library_drive_unavailable` and
  `library_drive_unsupported`. One sentence added to amendment 115: a scan job's `scan_mounts`
  also carries the scanned user's drive folders on that host. One sentence in Hot Loading.
- **`schema.md`**: one migration (the next free number at landing) creating `library_drives` and
  `library_drive_assignments` and adding `sessions.library_drive_ids`.
- **`agent-api.md`**: the `library_drives_v1` capability in `register`; the `library_drives`
  list on assign and app swap; the checks, the marker, the helper and the
  `QUASAR_LIBRARY_DRIVES` key.

## Build plan

The contract amendment comes first. Tests ship inside each unit rather than as a unit of their
own, which leaves the fourth unit for the Steam image.

1. **Control plane and migration.** Tables, the five routes and their validation, the dispatch
   list, the `scan_mounts` addition, the parked-session rules and the in-use guard. Gates:
   `make test-go`, `make test-db`. No lab row of its own; row A proves what it sends.
2. **Agent.** Capability, checks, the helper profile, the bind and the environment key. Tests
   include a symlink planted at the folder name and at the marker, and the control plane's real
   assign message. **Lab row A**, on the AMD and the NVIDIA lab host: two users launch Steam on
   one `per_user` drive; each sees only its own folder, both folders belong to the app user with
   mode `0700`; with the disk unmounted, and again with the root off the allow list, the launch
   fails with the drive reason and nothing is created; helper time over 10 launches is reported.
3. **Steam image wrapper** (the images repository). The four Steam facts first, then the edit,
   with fixtures for present, absent, CRLF, malformed, symlinked and oversized files. **Lab row
   B**, one lab host: a new home and a template-seeded home each show the drive in Steam; a
   small game installs to it, survives a restart, becomes a tile after a scan and launches from
   the tile; the folder removed in Steam is back at the next start; a session parked before the
   assignment is superseded; a `single_user` drive over an existing library shows its game
   without a download.
4. **Admin page and documents.** The Library ▸ Sources section from `DESIGN.md` and the
   `admin-console-v3` mock, on `useResource` and `useAdminAction`, showing the two host commands
   after a drive is created; `docs/configuration.md`, the `GLOSSARY.md` term, the changelog.
   Gates: `make test-web`, the web lint, a visual verdict. **Lab row C**: create, assign,
   unassign, disable and delete a drive from the page against a lab host; the files remain.
