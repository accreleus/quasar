import { describe, expect, it } from "vitest";
import type { PlatformApplyRun, PlatformReleaseTarget } from "../../../api/types";
import { blockingChecks, holdoutText, partialSummary, unknownChecks, willBeSkipped, willBeUpdated } from "./preflight";

function target(over: Partial<PlatformReleaseTarget>): PlatformReleaseTarget {
  return { kind: "host", host_id: "h1", node_name: "gpu-01", eligible: true, reason: null, ...over } as PlatformReleaseTarget;
}

describe("preflight phrasing", () => {
  it("tolerates a server that sends no preflight", () => {
    const t = target({});
    expect(blockingChecks(t)).toEqual([]);
    expect(unknownChecks(t)).toEqual([]);
    expect(holdoutText(target({ eligible: false, reason: "host_offline" }))).toBe("The host's agent is not connected.");
  });

  it("names the first failing check for a blocked target", () => {
    const t = target({
      eligible: false,
      reason: "preflight_blocked",
      preflight: {
        state: "blocked",
        checked_at: null,
        checks: [
          { id: "agent_connected", status: "pass", detail: "" },
          { id: "updater_socket", status: "fail", detail: "the recovery actor did not answer" },
          { id: "image_resolvable", status: "unknown", detail: "no release" },
        ],
      },
    });
    expect(blockingChecks(t).map((c) => c.id)).toEqual(["updater_socket"]);
    expect(unknownChecks(t).map((c) => c.id)).toEqual(["image_resolvable"]);
    expect(holdoutText(t)).toBe("Blocked: recovery actor reachable");
  });

  it("a fleet run will skip every ineligible host except an up-to-date one", () => {
    const skipped = willBeSkipped([
      target({ kind: "control_plane", host_id: null, eligible: false, reason: "up_to_date" }),
      target({ host_id: "h1", eligible: true }),
      target({ host_id: "h2", eligible: false, reason: "up_to_date" }),
      target({ host_id: "h3", eligible: false, reason: "install_mode_source" }),
      target({ host_id: "h4", eligible: false, reason: "preflight_blocked" }),
    ]);
    expect(skipped.map((t) => t.host_id)).toEqual(["h3", "h4"]);
  });

  describe("a host that waits on the control plane", () => {
    const failed = (id: string) =>
      ({ state: "blocked", checked_at: null, checks: [{ id, status: "fail", detail: "" }] }) as PlatformReleaseTarget["preflight"];
    const cp = (over: Partial<PlatformReleaseTarget>) => target({ kind: "control_plane", host_id: null, node_name: null, ...over });
    const waiting = [
      target({ host_id: "h1", eligible: false, reason: "release_above_control_plane" }),
      target({ host_id: "h2", eligible: false, reason: "control_plane_not_first" }),
    ];
    const ids = (targets: PlatformReleaseTarget[]) => targets.map((t) => t.host_id);

    it.each([
      ["can move", cp({})],
      ["lacks only room for the dump", cp({ eligible: false, reason: "preflight_blocked", preflight: failed("backup_space") })],
    ])("follows a control plane that %s", (_, controlPlane) => {
      expect(ids(willBeUpdated([controlPlane, ...waiting]))).toEqual(["h1", "h2"]);
      expect(willBeSkipped([controlPlane, ...waiting])).toEqual([]);
    });

    it.each([
      ["has no recovery actor", cp({ eligible: false, reason: "updater_absent" })],
      ["is built from source", cp({ eligible: false, reason: "install_mode_source" })],
      ["is already on the newest release", cp({ eligible: false, reason: "up_to_date" })],
      ["fails another check", cp({ eligible: false, reason: "preflight_blocked", preflight: failed("owner_conflict") })],
    ])("does not follow a control plane that %s", (_, controlPlane) => {
      expect(willBeUpdated([controlPlane, ...waiting])).toEqual([]);
      expect(ids(willBeSkipped([controlPlane, ...waiting]))).toEqual(["h1", "h2"]);
    });

    it("is still skipped when one of its own checks fails", () => {
      const targets = [cp({}), { ...waiting[0], preflight: failed("health_addr_bindable") }, waiting[1]];
      expect(ids(willBeUpdated(targets))).toEqual(["h2"]);
      expect(ids(willBeSkipped(targets))).toEqual(["h1"]);
    });
  });

  it("summarises a partial run from its attempts and skips", () => {
    const run = {
      attempts: [
        { target: "host", state: "succeeded" },
        { target: "host", state: "succeeded" },
      ],
      skipped: [
        { host_id: "h3", node_name: "gpu-03", reason: "up_to_date" },
        { host_id: "h4", node_name: "gpu-04", reason: "install_mode_source" },
        { host_id: "h5", node_name: "gpu-05", reason: "preflight_blocked" },
      ],
    } as PlatformApplyRun;
    expect(partialSummary(run)).toBe(
      "Applied to 2 of 4 hosts — 2 skipped: gpu-04 (built from source), gpu-05 (a preflight check failed)",
    );
  });
});
