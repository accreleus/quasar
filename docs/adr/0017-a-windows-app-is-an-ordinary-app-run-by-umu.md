---
status: proposed
date: 2026-12-25
---
# A Windows app is an ordinary app, run by umu with a GE-Proton build Quasar already manages

A **Windows app** (`GLOSSARY.md`) is a Windows program from outside Steam that has its own tile. We
propose that it is an ordinary Quasar app: one small image that holds umu-launcher, `args` that
name the executable, a GE-Proton build from the host's compatibility tools, and the Wine prefix in
the user's managed home. No launcher window sits between the tile and the game. Requested in #1815,
which names Bottles and Lutris. Nothing is built and nothing was run for this record: "read" below
means read in our code or in the project's own source or docs on 2026-12-25, and what is only
expected is listed under "Assumed, not verified".

## What Quasar does today

- **An app is an image plus a runtime spec.** `AppSpec` (`node-agent/src/messages.rs`) carries
  `image`, `args`, `env`, `mounts`, `network` and `on_app_exit`. `args` replace the image's command,
  so they can name an executable. The app editor already edits args, env and mounts
  (`web/src/pages/admin/AdminApps/editor/RuntimeTab.tsx`).
- **The container already allows a nested sandbox.** Steam's own runtime needs user namespaces, so
  every app container runs with `seccomp=unconfined` unless the host sets `QUASAR_APP_SECCOMP`, and
  the agent checks the host's user-namespace settings (`node-agent/src/session/container.rs`,
  `readiness.rs`). There is no `SYS_ADMIN`. `flatpak run` needs one thing more, an unmasked
  `/proc`: that is `systempaths_unconfined`, which a host can refuse with
  `QUASAR_APP_PRIVILEGE_OPTOUT=deny`. The Steam image does not ask for it.
- **GE-Proton is installed once per host** under the trust rules of ADR 0013 and mounted read-only
  at `/opt/quasar/compatibilitytools/<name>` (`node-agent/src/compat_tools/mod.rs`). The agent
  mounts what `session_assign.compat_tools` lists, whatever the app. Only the control plane limits
  it to Steam (`compatToolsFor` in `control-plane/internal/session/compat_tools.go`), and the
  contract says the same. `control-api.md` §Compatibility tools already names the next step: "A later
  provider (an umu-based launcher) binds the same installed directory through its own variable
  (`PROTONPATH`)".
- **Library providers are Steam only**, in the schema's checks, in
  `control-plane/internal/library/store.go` and in the scanner. A derived tile needs a Steam appid.
- **A home belongs to one user and one app** (`control-plane/internal/session/home.go`), and an
  entitlement gives an app to everyone or to one user. An app mount is the same directory for every
  user, only from paths the host allows (`QUASAR_APP_MOUNT_ALLOW`), read-only unless marked `:rw`.
- **The session ends when the container exits** (`on_app_exit: fail`, the default): `app_exited` if
  it had shown a frame, `app_exited_early` with the end of the app's log if not
  (`node-agent/src/session/runner.rs`).
- **The desktop images** (KDE, XFCE in `accreleus/quasar-images`) carry Flatpak and a store, set
  `systempaths_unconfined: true` and `no_new_privileges: false`, and keep the home. There is no
  image for Wine, Bottles, Lutris or Heroic.

## The model

- **One game, one app.** Tile, artwork, entitlement, launch profile and history work as they do for
  any app. It is not a derived tile and no library provider is involved.
- **The image** (working name `quasar-windows`) holds umu-launcher, gamescope and a wrapper. It
  builds on `quasar-steam-runtime`, because the 32-bit graphics libraries and the patched bubblewrap
  are there and a host with the Steam image already has those layers. The cost is an unused Steam
  client inside.
- **The wrapper** runs `quasar-windows <path to .exe> [arguments]`: it sets `WINEPREFIX` to a fixed
  folder in the home and `PROTONPATH` to a mounted tool, starts umu under gamescope, and exits when
  the game does. The tool is the fleet default when that is a mounted GE-Proton build, otherwise the
  newest one mounted. With none mounted it says so and exits, so the admin reads the reason in
  `app_exited_early`. It never downloads a Proton itself: umu does that only when `PROTONPATH` is a
  codename such as `GE-Proton`, and that would go around ADR 0013.
- **Valve's Steam Linux Runtime is not in our image. The host fetches it from Valve, once.** umu
  needs it to run Proton. Left alone, umu downloads the latest public beta into each home (175 MB
  compressed), so every user of every game would hold a copy nobody pinned. Instead the agent
  downloads one pinned version from `repo.steampowered.com` the first time a Windows app starts on
  the host, checks it against a digest kept in our source, and mounts it read-only into the app, as
  it does for a GE-Proton build. The agent already has that downloader for NVIDIA's NVRTC library
  (`node-agent/src/artifact.rs`, `cuda_runtime.rs`). The first launch waits for the download; if it
  fails, the launch fails and the message names the download. `UMU_RUNTIME_UPDATE=0` stops umu's own
  update check. The app itself needs no network for this, so a single-player game can keep
  `network: none`. Running Proton without the runtime would drop the download, but umu 1.4.4's
  manual has no option for it, so it is only the fallback to measure if the mount does not work.
- **Game files are a folder the admin puts on the host**, shared read-only by an app mount and
  allowed in `QUASAR_APP_MOUNT_ALLOW`. The admin sets the game up once and every user gets a prefix
  of their own, with their own saves and registry.
- **A game that writes into its install folder** (settings, saves or a patcher beside the
  executable) gets a "read-only" error on that write. Depending on the game it shows an error, loses
  the setting, or does not start. The shared copy never changes, so no user can break the game for
  another. A `:rw` mount is no answer, because users would overwrite each other. Such a game needs a
  full copy per user, which is what the installer unit gives: until then the docs page says these
  games are not supported, and how to recognise one.
- **The app asks for the tools.** A new runtime-spec key, `compat_tools: true`, set by the image's
  manifest entry, makes the control plane send the existing `session_assign.compat_tools` block. The
  agent treats the block as it does today, and also mounts the runtime for such an app.
- **A Quick switch into a Windows app needs the tools already mounted.** A swap sends no tools and
  the agent carries the running session's. A session that mounted none is refused with the existing
  `compat_tool_missing`, and the game is launched on its own.
- **Exit.** umu waits for Proton and returns its exit code. Proton waits for the program it started,
  not for one that program leaves behind, so a game behind a small starter program could end the
  session early. The wrapper must therefore wait until nothing runs in the prefix. This is the first
  thing to measure.

## Considered options

| | (a) umu image | (b) Bottles | (c) Lutris | (d) Heroic | (e) desktop recipe |
|---|---|---|---|---|---|
| Licence | GPL-3.0; GE-Proton mixed | GPL-3.0 | GPL-3.0 | GPL-3.0 | as installed |
| Version read | 1.4.4 | 67.12 | 0.5.23 | 2.22.4 | - |
| Packaged as | RPM (0.4 MB), zipapp | Flatpak only | RPM, Flatpak | RPM (114 MB), Flatpak | the image's store |
| Extra privilege here | none expected | unmasked `/proc` | none expected with the RPM | none expected with the RPM | the desktop images have it |
| Start by command | `umu-run game.exe` | `bottles-cli run -b … -p …` | `lutris lutris:<game>` | `heroic --no-gui heroic://launch?…` | no |
| Install by command | copy files, or run the installer | `bottles-cli new`, `add` | `lutris -i <file>`, windows appear | needs a store login first | no |
| Prefix lives in | the path we set | its own data folder | its own data folder | its own data folder | the desktop's home |
| Proton comes from | Quasar's tools | its own download | its own download, through umu | its own download, through umu | its own download |
| Size to add | little on the Steam runtime layers, plus a 0.2 GB runtime once per host | 0.5 GB plus a 1.1 GB GNOME runtime, installed | 1.0 GB as Flatpak, installed | 0.6 GB as Flatpak, installed | none |
| Tile per game | yes | possible, through its library | possible, through its library | possible, through its library | no, one desktop tile |

- **(a) umu-launcher, recommended.** GE-Proton's README says running it outside Steam "is only
  supported using umu". It is a command, not an application with a library of its own, so Quasar
  stays the only place that knows which games exist, who may play them and which Proton runs them.
  There is one small package and one wrapper to keep up.
- **(b) Bottles.** The project ships a Flatpak only; Fedora's package is far behind (52.0). So the
  app needs the unmasked `/proc` that a host may refuse, a large runtime, and Bottles' own downloads
  of Wine builds outside ADR 0013. Each user would also build a bottle by hand first. Whether its
  `run` command waits for the game was not settled from the source.
- **(c) Lutris.** Runs from an RPM and can start a game by name, and it quits when that game exits.
  But its value is the community install scripts, which download and run what their authors chose,
  and it keeps a second library and its own Proton per home. For GE-Proton it calls umu anyway.
- **(d) Heroic.** The right tool for a different request: Epic, GOG and Amazon games a user owns.
  That needs each user's store login and fits Quasar as a second **library provider** with derived
  tiles, not as an image that runs one executable. It also uses umu by default, so (a) is a step
  towards it.
- **(e) A recipe for the desktop image.** Costs no code and may answer the requester today, but
  gives one desktop tile instead of a tile per game, and each user installs everything themselves.
  Good as an interim answer once somebody has run it, not as the feature.
- **Wine from the distribution.** Rejected: no Proton patches for games, and a second kind of tool
  to install, trust and update.

Two limits are the same for all of them. **Anti-cheat**: Valve's docs say Proton supports Easy
Anti-Cheat and BattlEye only where the game's developer turned it on, and that kernel-level
anti-cheat is not supported. Lutris and Heroic also download the two anti-cheat runtimes; umu does
not, so those games do not work in the first version. **DRM**: a game that needs its store's client
running (Steam, Epic, Ubisoft, EA) is not served by naming its executable.

## Not in the first version

- Bottles, Lutris and Heroic images, and any Wine or Proton upload (ADR 0013 stays as it is).
- Store accounts (Epic, GOG, Amazon).
- Finding games in a folder, and tiles made automatically. Installers come second (unit 2).
- A Proton choice per game, protonfixes by game id, and the anti-cheat runtimes.
- A prefix shared between users or between games, library drives (#1831, not in 0.6.9) for these apps,
  and Hot Loading, which is for Steam.

## New contract surface

Additive, no migration. The direction is approved (see "Decisions"). The text still goes through a
contract amendment with two reviews, once there is code for it. That is not in 0.6.9.

- `agent-api.md`, `session_assign.compat_tools`: "only for a Steam-family app" becomes "for a
  Steam-family app, or an app whose effective runtime spec sets `compat_tools: true`". For the
  second kind `mount` has the same meaning, and `entries` holds only the fleet default (appid `0`).
- `control-api.md` §Compatibility tools, "What the session receives" and the swap rule: the same
  widening, and the refusal of a Quick switch from a session that mounted no tool.
- `control-api.md`, runtime spec: the key `compat_tools` (boolean, default false).
- How the app learns where the runtime is mounted: a fixed path, stated beside the tools' one.
- `schema.md`, `sessions.compat_tool_names`: wording only, it now covers these sessions too.

## Build plan

1. **One Windows game from a shared folder (the smallest useful unit).** *Images repo*: the image,
   wrapper, verify script and manifest entry. *Control plane*: add the key
   to the copied set in `internal/images/launch_profile.go` (creating or editing an app stamps it
   from there), widen `compatToolsFor`, refuse the swap. *Agent*: fetch the pinned runtime and mount
   it. *Contract*: the text above. *Web*: none, the editor has
   the fields. *Docs*: one page, "Add a Windows game". Risk: medium, all of it in the assumptions
   below, so the image is built and run by hand on a lab host before the contract text is merged.
   Lab rows on the AMD and the NVIDIA lab host, with a Windows program that may be freely shared: it
   streams, closing it ends the session, a starter program does not end it early, two users get
   separate prefixes, and a disabled tool gives the clear message.
2. **Installers.** *Images repo* mostly: a first launch that runs a GOG-style setup program into the
   user's prefix, then the game. Serves games that write beside their executable, at the cost of a
   full copy per user. Risk: medium, installers differ.
3. **A Proton choice per app.** *Contract*, *migration*, *control plane*, *web* (the app editor),
   and *images repo* for the variable. Placement then treats "tool not installed here" as
   ineligible, as it does for Steam. The tool mappings table is keyed by Steam appid, so this needs
   a column on the app or a wider key. Risk: medium.
4. **An "Add a Windows game" form** that picks the folder, executable and artwork. *Web*, and the
   *control plane* and *agent* if it lists a host's files. Risk: low without the listing.
5. **Heroic as a library provider.** *All four*, including the frozen provider and external-id
   checks, a scanner and store logins. Large, high risk, and not planned.

Option (e) becomes a docs page only after somebody has installed and streamed a game that way in a
desktop session from start to finish, with a recording.

## Decisions

Made on 2026-12-25 by the 0.6.9 planning agent, which the owner told to decide without waiting.
They are not the owner's own answers, and the owner can overrule them. The requester has been asked
about 1 and 2 on the issue and has not answered yet; an answer that disagrees reopens them.

1. One tile per game, not one launcher tile.
2. Ready folders first (unit 1), then installers (unit 2). No store accounts in the first version.
3. One read-only copy of a game, and one prefix per user.
4. Our images do not contain Valve's Steam Linux Runtime for now. The host fetches it from Valve, or
   the design does without it. Shipping it ourselves stays the owner's decision; the terms we read
   are below.
5. Widening `compat_tools` is approved as the direction. The contract text is not signed.
6. No desktop recipe until somebody has run it from start to finish.

### Licence terms read for the Steam Linux Runtime

This is what the texts say, not a legal opinion.

- [`COPYING` in ValveSoftware/steam-runtime](https://github.com/ValveSoftware/steam-runtime/blob/master/COPYING):
  "This is a collection of software packages and scripts to build them. The individual packages each
  have their own licensing terms included with them." Only Valve's own scripts and documentation
  carry a permission notice there.
- [umu-launcher's README](https://github.com/Open-Wine-Components/umu-launcher/blob/1.4.4/README.md),
  repeating Valve's notes: "The Steam Runtime contains many third-party software packages under
  various open-source licenses", with a link to the full source.
- [Valve's image directory](https://repo.steampowered.com/steamrt4/images/): each version has a
  `sources/` folder, package manifests and a `source-required.txt`, but no licence file beside them.
- [Steam Subscriber Agreement](https://store.steampowered.com/subscriber_agreement/): covers software
  downloaded "via Steam". It does not mention this runtime or files fetched from Valve's repository.

We found no single licence for the runtime as a whole. The licence files in Valve's own GitLab could
not be read (access refused), and nobody has gone through the packages one by one.

## Assumed, not verified

- umu and Proton run in our app container with `/proc` masked and `no_new_privileges` on. The Steam
  image runs the same kind of runtime with `/proc` masked, but nobody has tried umu.
- umu accepts a runtime mounted read-only from the host. It writes lock and marker files beside the
  runtime, so the wrapper may have to link or copy parts of it into the home.
- One pinned runtime fits every GE-Proton build a fleet enables. GE-Proton11-19 asks for
  `steamrt4`; a release that asks for another would need a second pin.
- The wrapper can tell when a prefix is idle. Valve's runtime helper adopts processes that outlive
  their parent and has a timeout option to end them, off by default; what it does under umu was not
  measured.
- The Steam runtime layer has all the 32-bit NVIDIA libraries Proton needs without Steam running.
- Bottles, Lutris and Heroic behave in our containers as their docs say. The table's "none
  expected" is a reading of how they are packaged, and the Flatpak sizes are Flathub's.
- The size of a prefix per user and game.

## Sources (read 2026-12-25)

- umu-launcher: [repository](https://github.com/Open-Wine-Components/umu-launcher),
  [manual](https://github.com/Open-Wine-Components/umu-launcher/blob/1.4.4/docs/umu.1.scd), and
  `umu_run.py`, `umu_runtime.py` and `umu_util.py` at tag 1.4.4.
- [GE-Proton](https://github.com/GloriousEggroll/proton-ge-custom): README, licence and release
  GE-Proton11-19 (599 MB). [Proton](https://github.com/ValveSoftware/Proton/tree/proton_11.0):
  `proton` and `steam_helper/steam.c`.
- Steam Linux Runtime: [images](https://repo.steampowered.com/steamrt4/images/) (4.0.20261209 and
  4.0.20261110) and
  [steam-runtime-tools](https://gitlab.steamos.cloud/steamrt/steam-runtime-tools), files
  `docs/distro-assumptions.md`, `pressure-vessel/adverb.1.md` and `pressure-vessel/wrap.1.md`.
- Bottles: [repository](https://github.com/bottlesdevs/Bottles),
  [installation](https://docs.usebottles.com/getting-started/installation),
  [Flathub manifest](https://github.com/flathub/com.usebottles.bottles),
  [Fedora package](https://packages.fedoraproject.org/pkgs/bottles/bottles/).
- [Lutris](https://github.com/lutris/lutris) and
  [Heroic](https://github.com/Heroic-Games-Launcher/HeroicGamesLauncher): README, releases and the
  launch code; sizes from [Flathub](https://flathub.org).
- [Steamworks: Steam Deck and Proton](https://partner.steamgames.com/doc/steamdeck/proton), the
  anti-cheat section.
