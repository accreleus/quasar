---
status: accepted
date: 2026-12-25
---
# A session's virtual pads are created with its app container

Couch co-op (#1466) needs a second controller to drive its own virtual pad. We decided that the
node agent creates **all of a session's pads before its app container, `n` of them, and never adds
or removes one while the container lives**. `n` is a host setting, 1 to 4
(`QUASAR_VIRTUAL_PADS`); the first build keeps the default at 1. The alternative, creating pad N
in the running container when controller N first appears (hot-plug, as Wolf does), is rejected for
this codebase.

This is what `protocol/input.md` §Gamepad index (amendment 80, #1428) already describes: the host
"presents pads `0` to `n − 1`, all created with the session's app container", and "a pad that gets
no input reads as a connected controller at rest". The wire needs nothing: the web client already
numbers controllers 0 to 3 densely and rests a number before freeing it
(`web/src/input/capture.ts`, `MAX_PADS`), and the agent drops every number but 0
(`session/input.rs`, `drop_pad`).

## How a pad reaches a game today

- `VirtualDevices::create` (`node-agent/src/session/virtual_input.rs`) makes a keyboard, a mouse
  and one gamepad through `/dev/uinput`, waits for the host's `/dev/input/eventN` to show through
  the agent's bind, and never runs `mknod` (#401).
- The three node paths go into the app container as one `--device` each when it is created
  (`session/host.rs`, `session/source.rs`, `session/container.rs`). Nothing adds a device later.
- Games find the pad through libudev, so the agent writes each device's record into a per-session
  directory that the container mounts read-only at `/run/udev/data`. Records are read when the
  game or Steam enumerates. A udev event reaches only a container in the host's network
  namespace (the console plan shares it for that reason, `session/console_plan.rs`); a streamed
  app's network is `none` by default.
- The app container runs with `--cap-drop ALL` plus eight capabilities, none of them `MKNOD`, no
  device-cgroup rule, and no `/dev/uinput`.
- On a rootless engine there is no device cgroup at all (`runtime/docker/application.rs`,
  `rootless_device_cgroup_rules`, #460) and no `mknod`; a `--device` is a bind of the host node,
  and what opens is decided by the host's ACL, which gives the Quasar group every device named
  `Quasar Virtual *` (`deploy/udev/70-quasar.rules`).

## What each option does

| | Pads at launch (chosen) | Hot-plug |
|---|---|---|
| **Agent change** | the pad fields in `VirtualDevices` become lists; `n − 1` more `--device` | a device-cgroup rule, a root `exec` per new pad to create the node, a udev record written live, and a way to tell libudev inside a container that gets no udev events |
| **Security surface** | none new: each node is this session's own, named at create | rootful: `c 13:* rwm`, the whole evdev major, because the minor is not known at create; only the missing `MKNOD` capability then keeps an app from every input node on the host. Rootless: no rule and no `mknod` exist, so the only route is binding the whole `/dev/input`, where the host ACL opens every other session's keyboard and mouse |
| **Engines** | the same on all four (Docker and Podman, rootful and rootless) | two mechanisms, and the rootless one is not acceptable |
| **Phantom pads** | a game sees `n` controllers whoever holds them (see below) | none until a controller appears; then the same question returns unless pads are also removed |
| **Steam Input** | Steam lists `n` identical Xbox 360 pads from its first enumeration; it gets no `/dev/uinput`, so it adds none of its own | Steam must notice a device arriving mid-session |
| **Hot Loading** | a parked runtime is built with the host's `n` and needs no viewer to know it; an adoption keeps the runner and its devices (`agent.rs`, `adopt_runtime`) | a parked runtime outlives many viewers: pads either pile up to 4 (this option, reached late) or are unplugged under a running Steam |
| **Take-over, reconnect** | `release_all` rests every pad when a peer leaves; the pads stay, so the game sees no unplug. The new client numbers its own controllers from 0 | each client change is an unplug and a plug, or the pads stay and it is the chosen option again |
| **Maximum** | 4, the contract's range | 4 |
| **Contract** | one bullet of amendment 80 names `n = 1` and needs rewording | amendment 80's "all created with the session's app container" would have to go |

A console session (ADR 0009) is outside both: it is given the host's physical devices and takes no
stream input.

Hot-plug would also be the agent's second privileged `exec` (the first is the NVIDIA params
unmount), and each one is a journaled operation with its own recovery path.

## Phantom pads, and why the default stays 1

With `n > 1`, every game on that host sees `n − 1` controllers nobody holds, at rest. All pads
share one name and USB identity (`GAMEPAD_NAME`, `gamepad_input_id`), so Steam and SDL treat them
as the same model and a saved layout applies to each. What a single-player game or Steam's Big
Picture does with idle pads is **not measured**: which pad it takes as player one, whether it opens
a join prompt or a split screen. The kernel also gives each pad the lowest free event number, so
pad 0 is not guaranteed the lowest one.

So the first build ships the setting and leaves it at 1, which is today's behaviour. The lab row
below measures 2 and 4. Raising the default is the owner's call on that evidence.

## What would reopen the question

- The lab row shows idle pads break ordinary single-player games and no value above 1 is safe
  host-wide. Then the count has to follow the app or the launch (a contract change: catalog, launch
  and `session_start`), with the host setting as its cap. Hot-plug stays rejected while a rootless
  engine cannot add a device to a running container.
- A container engine gains a way to add one named device to a running container on rootless.

## Build plan (one writer)

1. `session/virtual_input.rs`: `gamepad`, `gamepad_path`, `last_pad` and the pad half of
   `HeldInputs` become per-pad, `n` read from `QUASAR_VIRTUAL_PADS` at create (1 to 4, anything
   else warns and is 1); `phys` carries the pad number; one udev record per pad; `gamepad` takes
   the number; `release_all` rests every pad. Tests: `HeldInputs` per pad; in `uinput_tests`,
   `n = 4` gives four pad nodes and a write to pad 1 reads back on pad 1 only.
2. `session/input.rs`: `drop_pad` drops a number at or above the session's own pad count (asked of
   its `VirtualDevices`, not the environment, so a parked runtime keeps the `n` it was built
   with) and `handle` passes the number on. Tests: the existing drop tests for `n = 1` and
   `n = 2`; a `gp` for 1 reaches pad 1's sink.
3. `session/host.rs`, `session/source.rs`: one accessor for the device node list in place of the
   two copies, with every pad in it. Test: the container arguments carry `n + 2` `--device`.
4. `docs/configuration.md` (the knob: read from the agent's environment, so a change recreates the
   agent and applies to runtimes created after that) and `CHANGELOG.md`. No web change.
5. Contract: the reworded amendment 80 bullet lands in `quasar-protocol` with sign-off before
   step 1 merges.
6. Lab row, on the AMD lab host (no GPU dependence), `n` 1, 2 and 4, two real controllers on one
   client: a single-player game and Steam Big Picture take input from controller 0 and show no
   join prompt; a local co-op game moves two players independently; a take-over by a second
   browser leaves nothing held and both pads still present; a parked runtime adopted by a play
   session has the runtime's `n`. Pass: every one holds at `n = 2`; `n = 4` is recorded.
