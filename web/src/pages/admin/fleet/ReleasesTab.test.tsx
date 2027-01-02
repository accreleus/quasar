// Fleet › Releases, laid out to design_handoff_v3/screens/releases-v3.html.
// Covers the three page states through <ResourceStates>, the update banner, the
// release cards and their changelog rows, the targets rollup and the per-host
// detail behind it, the eligibility text, notes sanitisation, the channel
// PATCH, "Check now" being the jobs run-now action rather than this page's
// read, and the per-host apply: the button's gating, the force confirmation
// naming N, live attempt state, a refused apply, and the history.

import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { beforeEach, describe, expect, it, vi } from "vitest";
import * as adminApi from "../../../api/admin";
import { ApiError } from "../../../api/client";
import type {
  PlatformApplyAttempt,
  PlatformApplyRun,
  PlatformPreflight,
  PlatformRelease,
  PlatformReleaseTarget,
  PlatformReleaseView,
} from "../../../api/types";
import { SectionHeadProvider } from "../../../components/shell/sectionHead";
import { FLEET_TABS } from "../../../components/shell/sectionTabs";
import { ToastProvider } from "../../../components/Toast";
import { ReleasesTab } from "./ReleasesTab";

const PF: PlatformPreflight = { state: "unknown", checked_at: null, checks: [] };

vi.mock("../../../auth/context", () => ({ useAuth: () => ({ token: "tok" }) }));
vi.mock("../../../api/admin");

const mocked = vi.mocked(adminApi);

const CP_COMMIT = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW_COMMIT = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

function release(over: Partial<PlatformRelease> = {}): PlatformRelease {
  return {
    id: "r1",
    channel: "stable",
    version: "0.2.0",
    source_commit: NEW_COMMIT,
    built_at: "2026-09-04T12:00:00Z",
    schema_version: 75,
    prerelease: false,
    notes: "### Fixed\n- Boot race in the node agent\n",
    compare_url: null,
    manifest: { format_version: 1 },
    discovered_at: "2026-09-04T02:07:11Z",
    ...over,
  } as PlatformRelease;
}

function view(over: Partial<PlatformReleaseView> = {}): PlatformReleaseView {
  return {
    channel: "stable",
    source_repo: "accreleus/quasar",
    edge_branch: "develop",
    checked_at: "2026-09-04T02:07:11Z",
    last_error: null,
    installed: {
      control_plane: {
        version: "0.1.0",
        source_commit: CP_COMMIT,
        built_at: "2026-08-19T09:14:02Z",
        schema_version: 74,
      },
      hosts: [
        {
          host_id: "h1",
          node_name: "gpu-host-01",
          status: "online",
          agent_version: "0.1.0",
          source_commit: CP_COMMIT,
          built_at: "2026-08-19T09:14:02Z",
          install_mode: "registry",
          updater_present: true,
          identity_known: true,
        },
      ],
    },
    available: [release()],
    targets: [
      { kind: "control_plane", host_id: null, node_name: null, eligible: true, reason: null, preflight: PF },
      {
        kind: "host",
        host_id: "h1",
        node_name: "gpu-host-01",
        eligible: false,
        reason: "release_above_control_plane",
        preflight: PF,
      },
    ],
    faults: [],
    ...over,
  } as PlatformReleaseView;
}

/** The targets card folds the per-host table away; a test that reaches for a
 *  row's control opens it the way an operator would. */
function openPerHostDetail() {
  const detail = document.querySelector("details.rel-detail");
  if (detail) (detail as HTMLDetailsElement).open = true;
}

function renderTab() {
  return render(
    <MemoryRouter>
      <ToastProvider>
        <SectionHeadProvider title="Fleet" tabs={FLEET_TABS}>
          <ReleasesTab />
        </SectionHeadProvider>
      </ToastProvider>
    </MemoryRouter>,
  );
}

function attempt(over: Partial<PlatformApplyAttempt> = {}): PlatformApplyAttempt {
  return {
    id: "a1",
    run_id: null,
    kind: "apply",
    target: "host",
    host_id: "h1",
    node_name: "gpu-host-01",
    release_id: "r1",
    requested_digests: [{ name: "node-agent", image: "img", digest: "sha256:" + "9".repeat(64) }],
    previous_digests: [{ name: "node-agent", digest: "sha256:" + "1".repeat(64) }],
    state: "waiting_sessions",
    reason: null,
    sessions_remaining: 2,
    force: false,
    output: "",
    requested_by: "u1",
    created_at: "2026-09-05T11:00:00Z",
    started_at: null,
    finished_at: null,
    ...over,
  } as PlatformApplyAttempt;
}

/** An eligible host target is what the Apply button is gated on. */
function eligibleHostView(over: Partial<PlatformReleaseView> = {}): PlatformReleaseView {
  return view({
    targets: [
      { kind: "control_plane", host_id: null, node_name: null, eligible: true, reason: null, preflight: PF },
      { kind: "host", host_id: "h1", node_name: "gpu-host-01", eligible: true, reason: null, preflight: PF },
    ],
    ...over,
  });
}

function sessionsOnH1(n: number) {
  return {
    items: Array.from({ length: n }, (_, i) => ({
      id: "s" + i,
      host_id: "h1",
      state: "running",
    })),
    next_cursor: null,
  } as never;
}

beforeEach(() => {
  vi.resetAllMocks();
  mocked.listAllSessions.mockResolvedValue(sessionsOnH1(0));
  mocked.listPlatformAttempts.mockResolvedValue({ attempts: [] });
  mocked.listPlatformApplyRuns.mockResolvedValue({ runs: [] });
  // The head's "next check" fragment reads the detection job's schedule.
  mocked.listJobs.mockResolvedValue({ items: [], next_cursor: null } as never);
  mocked.getSettings.mockResolvedValue({ settings: { release_check: null } } as never);
});

describe("ReleasesTab", () => {
  it("lists an available release with its version, date, commit and note rows", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    renderTab();

    expect(await screen.findByText("v0.2.0")).toBeInTheDocument();
    expect(screen.getByText(NEW_COMMIT.slice(0, 12))).toBeInTheDocument();
    // The body is parsed into rows: a category tag and a title, not markdown.
    expect(screen.getByText("FIX")).toBeInTheDocument();
    expect(screen.getByText("Boot race in the node agent")).toBeInTheDocument();
    // Once on the update banner, once on the release card.
    expect(screen.getAllByText(/1 fixed/).length).toBe(2);
  });

  it("chips the newest release as latest and the installed one as installed", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      view({ available: [release(), release({ id: "r0", version: "0.1.0", source_commit: CP_COMMIT })] }),
    );
    renderTab();

    await screen.findByText("v0.2.0");
    expect(screen.getByText("Latest", { selector: ".chip" })).toBeInTheDocument();
    expect(screen.getByText("Installed", { selector: ".chip" })).toBeInTheDocument();
  });

  it("links each release card at its GitHub release page, composed from source_repo", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    renderTab();

    expect(await screen.findByRole("link", { name: "View on GitHub" })).toHaveAttribute(
      "href",
      "https://github.com/accreleus/quasar/releases/tag/v0.2.0",
    );
  });

  it("links a note row's issues at that repo, and expanding shows the detail", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      view({
        available: [
          release({ notes: "### Fixed\n- **Boot race in the node agent (#98).** It raced.\n" }),
        ],
      }),
    );
    const { container } = renderTab();

    await screen.findByText("Boot race in the node agent");
    expect(screen.getByRole("link", { name: "#98" })).toHaveAttribute(
      "href",
      "https://github.com/accreleus/quasar/issues/98",
    );
    // The detail is in the row's disclosure, not in the summary line.
    expect(container.querySelector(".rel-b")).toHaveTextContent("It raced.");
  });

  it("offers the update as a version step, and does not when there is none", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    const { container, unmount } = renderTab();
    expect(await screen.findByText(/Update available/i)).toBeInTheDocument();
    // The step reads "v<installed> → v<available>" in one line.
    expect(container.querySelector(".rel-version")).toHaveTextContent("v0.1.0 → v0.2.0");
    unmount();

    mocked.getPlatformReleases.mockResolvedValue(
      view({ available: [release({ source_commit: CP_COMMIT })] }),
    );
    renderTab();
    expect(await screen.findByText(/Up to date/)).toBeInTheDocument();
    expect(screen.queryByText(/Update available/i)).not.toBeInTheDocument();
  });

  it("rolls the targets up, and the per-host detail still carries the table", async () => {
    mocked.getPlatformReleases.mockResolvedValue(eligibleHostView());
    renderTab();

    // The rollup: the control plane's chip and k/N for the agents. The one host
    // is eligible, so it is still to update and not yet counted.
    expect(await screen.findByText("0/1")).toBeInTheDocument();
    expect(nodeAgentsBar("0/1")).toHaveClass("warning");
    expect(screen.getByText("Per-host detail")).toBeInTheDocument();
    openPerHostDetail();
    expect(screen.getByRole("columnheader", { name: "Target" })).toBeInTheDocument();
  });

  function cp(eligible: boolean, reason: PlatformReleaseTarget["reason"]): PlatformReleaseTarget {
    return { kind: "control_plane", host_id: null, node_name: null, eligible, reason, preflight: PF };
  }

  function nodeAgentsBar(count: string): Element | null | undefined {
    return screen.getByText(count).parentElement?.querySelector(".bar");
  }

  it("counts every host already on the release as done, with a success bar", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      view({
        targets: [
          { kind: "control_plane", host_id: null, node_name: null, eligible: false, reason: "up_to_date", preflight: PF },
          { kind: "host", host_id: "h1", node_name: "gpu-host-01", eligible: false, reason: "up_to_date", preflight: PF },
          { kind: "host", host_id: "h2", node_name: "gpu-host-02", eligible: false, reason: "up_to_date", preflight: PF },
        ],
      }),
    );
    renderTab();

    expect(await screen.findByText("2/2")).toBeInTheDocument();
    expect(nodeAgentsBar("2/2")).toHaveClass("success");
    expect(nodeAgentsBar("2/2")).not.toHaveClass("warning");
  });

  it("counts an up-to-date host and leaves an eligible one to update, with a warning bar", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      view({
        targets: [
          { kind: "control_plane", host_id: null, node_name: null, eligible: true, reason: null, preflight: PF },
          { kind: "host", host_id: "h1", node_name: "gpu-host-01", eligible: false, reason: "up_to_date", preflight: PF },
          { kind: "host", host_id: "h2", node_name: "gpu-host-02", eligible: true, reason: null, preflight: PF },
        ],
      }),
    );
    renderTab();

    expect(await screen.findByText("1/2")).toBeInTheDocument();
    expect(nodeAgentsBar("1/2")).toHaveClass("warning");
  });

  it("does not count a host that is ineligible for another reason as done", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      view({
        targets: [
          { kind: "control_plane", host_id: null, node_name: null, eligible: true, reason: null, preflight: PF },
          { kind: "host", host_id: "h1", node_name: "gpu-host-01", eligible: false, reason: "up_to_date", preflight: PF },
          { kind: "host", host_id: "h2", node_name: "gpu-host-02", eligible: false, reason: "host_offline", preflight: PF },
        ],
      }),
    );
    renderTab();

    expect(await screen.findByText("1/2")).toBeInTheDocument();
    expect(nodeAgentsBar("1/2")).toHaveClass("warning");
  });

  it("lists no host rows for a fully updated fleet, even past three hosts", async () => {
    const up = (i: number) => ({
      kind: "host" as const, host_id: `h${i}`, node_name: `gpu-host-0${i}`, eligible: false, reason: "up_to_date" as const, preflight: PF,
    });
    mocked.getPlatformReleases.mockResolvedValue(
      view({
        targets: [cp(false, "up_to_date"), up(1), up(2), up(3), up(4), up(5)],
      }),
    );
    const { container } = renderTab();

    expect(await screen.findByText("5/5")).toBeInTheDocument();
    expect(nodeAgentsBar("5/5")).toHaveClass("success");
    expect(container.querySelectorAll(".rel-holdout")).toHaveLength(0);
    expect(screen.queryByText(/more not ready/)).not.toBeInTheDocument();
  });

  it("lists only the hosts that are not done, behind a count of the done ones", async () => {
    const up = (i: number) => ({
      kind: "host" as const, host_id: `h${i}`, node_name: `gpu-host-0${i}`, eligible: false, reason: "up_to_date" as const, preflight: PF,
    });
    mocked.getPlatformReleases.mockResolvedValue(
      view({
        targets: [
          cp(false, "up_to_date"),
          up(1),
          up(2),
          up(3),
          { kind: "host", host_id: "h4", node_name: "gpu-host-04", eligible: false, reason: "host_offline", preflight: PF },
          { kind: "host", host_id: "h5", node_name: "gpu-host-05", eligible: false, reason: "install_mode_source", preflight: PF },
        ],
      }),
    );
    const { container } = renderTab();

    expect(await screen.findByText("3/5")).toBeInTheDocument();
    expect(nodeAgentsBar("3/5")).toHaveClass("warning");
    const rows = [...container.querySelectorAll(".rel-holdout")].map((r) => r.textContent ?? "");
    expect(rows).toHaveLength(2);
    expect(rows[0]).toContain("gpu-host-04");
    expect(rows[1]).toContain("gpu-host-05");
    expect(screen.queryByText(/more not ready/)).not.toBeInTheDocument();
  });

  it("renders release notes sanitised", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      view({ available: [release({ notes: "<script>window.__pwned = true</script>\n\nhi" })] }),
    );
    const { container } = renderTab();

    await screen.findByText("v0.2.0");
    expect(container.querySelector("script")).toBeNull();
    expect((window as unknown as { __pwned?: boolean }).__pwned).toBeUndefined();
  });

  it("maps each eligibility reason to text and offers no apply control for an ineligible host", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    renderTab();

    // The rollup names the not-ready host, and the table behind it repeats the
    // reason on its own row.
    expect((await screen.findAllByText("gpu-host-01")).length).toBeGreaterThan(0);
    expect(
      screen.getAllByText(/Waiting on the control plane: this release carries a newer schema/)
        .length,
    ).toBeGreaterThan(0);
    // An ineligible target never gets the button; the gate is the server's too.
    openPerHostDetail();
    expect(screen.queryByRole("button", { name: /^apply$/i })).not.toBeInTheDocument();
  });

  it("calls a current control plane up to date, not not-ready", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      view({
        available: [release({ source_commit: CP_COMMIT })],
        targets: [
          {
            kind: "control_plane",
            host_id: null,
            node_name: null,
            eligible: false,
            reason: "up_to_date",
            preflight: PF,
          },
          { kind: "host", host_id: "h1", node_name: "gpu-host-01", eligible: true, reason: null, preflight: PF },
        ],
      }),
    );
    renderTab();

    // Once in the rollup, once on the row behind the per-host disclosure.
    expect((await screen.findAllByText("Up to date")).length).toBe(2);
    expect(screen.queryByText("Not ready")).not.toBeInTheDocument();
  });

  it("keeps Not ready for every other ineligibility", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view()); // host: release_above_control_plane
    renderTab();

    expect(await screen.findByText("Not ready")).toBeInTheDocument();
    expect(screen.queryByText("Up to date")).not.toBeInTheDocument();
  });

  it("says so when nothing is available, and does not claim an update", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view({ available: [], targets: [] }));
    renderTab();

    expect(
      await screen.findByText(/Nothing newer than this control plane has been detected/),
    ).toBeInTheDocument();
  });

  it("names the held-back release instead of nothing-detected when available is empty", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      view({
        available: [],
        targets: [],
        held_back: { channel: "stable", schema_version: 73, reason: "schema_below_installed" },
      }),
    );
    renderTab();

    // The note wraps the schema version in a mono span, so the prose regex
    // matches the contiguous text node before it; the number lives in the
    // span (getByText reads only an element's direct text nodes, not its
    // child elements').
    const note = await screen.findByText(/channel is held back: its schema/);
    expect(within(note).getByText("73")).toBeInTheDocument();
    expect(note).toHaveTextContent("is below the installed control plane");
    expect(
      screen.queryByText(/Nothing newer than this control plane has been detected/),
    ).toBeNull();
  });

  it("reports a load failure instead of spinning", async () => {
    mocked.getPlatformReleases.mockRejectedValue(new ApiError(503, "internal", "database down"));
    renderTab();

    expect(await screen.findByRole("alert")).toHaveTextContent("database down");
  });

  it("surfaces a failing detector alongside a stale checked_at", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      view({ last_error: "api.github.com answered 503" }),
    );
    renderTab();

    expect(await screen.findByRole("alert")).toHaveTextContent("api.github.com answered 503");
  });

  it("switching the channel PATCHes the settings and refetches", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    mocked.updateSettings.mockResolvedValue({ settings: {} } as never);
    renderTab();

    (await screen.findByRole("tab", { name: "Edge (test builds)" })).click();

    await waitFor(() =>
      expect(mocked.updateSettings).toHaveBeenCalledWith("tok", { release_channel: "edge" }),
    );
    await waitFor(() => expect(mocked.getPlatformReleases).toHaveBeenCalledTimes(2));
  });

  it("offers beta as a third channel and PATCHes it", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    mocked.updateSettings.mockResolvedValue({ settings: {} } as never);
    renderTab();

    (await screen.findByRole("tab", { name: "Beta" })).click();

    await waitFor(() =>
      expect(mocked.updateSettings).toHaveBeenCalledWith("tok", { release_channel: "beta" }),
    );
  });

  it("offers preview and PATCHes it", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    mocked.updateSettings.mockResolvedValue({ settings: {} } as never);
    renderTab();

    (await screen.findByRole("tab", { name: "Preview" })).click();

    await waitFor(() =>
      expect(mocked.updateSettings).toHaveBeenCalledWith("tok", { release_channel: "preview" }),
    );
  });

  describe("check frequency", () => {
    const detectJob = (interval_secs: number, locked_by = "instance_settings.release_check") =>
      ({
        id: "platform.release_detect",
        enabled: true,
        next_run_at: null,
        schedule: { interval_secs, locked: true, locked_by },
      }) as never;
    const jobs = (job: never) => ({ items: [job], next_cursor: null }) as never;
    const settings = (release_check: "daily" | "weekly" | null) =>
      ({ settings: { release_check } }) as never;
    const selected = (name: string) =>
      expect(screen.getByRole("tab", { name })).toHaveAttribute("aria-selected", "true");

    it("shows the job's period, says it follows the channel, and moves to a pick once the job reports it", async () => {
      mocked.getPlatformReleases.mockResolvedValue(view());
      mocked.listJobs
        .mockResolvedValueOnce(jobs(detectJob(7 * 86400)))
        .mockResolvedValue(jobs(detectJob(86400)));
      mocked.getSettings
        .mockResolvedValueOnce(settings(null))
        .mockResolvedValue(settings("daily"));
      mocked.updateSettings.mockResolvedValue({ settings: {} } as never);
      renderTab();

      expect(await screen.findByRole("tab", { name: "Weekly" })).toHaveAttribute("aria-selected", "true");
      expect(await screen.findByText(/Follows the channel/)).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "Follow the channel" })).not.toBeInTheDocument();

      screen.getByRole("tab", { name: "Daily" }).click();
      await waitFor(() =>
        expect(mocked.updateSettings).toHaveBeenCalledWith("tok", { release_check: "daily" }),
      );
      // The job's period and the stored choice are read again, and the control
      // follows them: Daily selected, the hint says it is the admin's pick.
      await waitFor(() => expect(screen.getByRole("tab", { name: "Daily" })).toHaveAttribute("aria-selected", "true"));
      expect(screen.getByRole("tab", { name: "Weekly" })).toHaveAttribute("aria-selected", "false");
      expect(await screen.findByText(/Your choice/)).toBeInTheDocument();
      expect(screen.queryByText(/Follows the channel/)).not.toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Follow the channel" })).toBeInTheDocument();
    });

    it("an explicit choice goes back to the channel's period with a null once the job reports it", async () => {
      mocked.getPlatformReleases.mockResolvedValue(view());
      mocked.listJobs
        .mockResolvedValueOnce(jobs(detectJob(86400)))
        .mockResolvedValue(jobs(detectJob(7 * 86400)));
      mocked.getSettings
        .mockResolvedValueOnce(settings("daily"))
        .mockResolvedValue(settings(null));
      mocked.updateSettings.mockResolvedValue({ settings: {} } as never);
      renderTab();

      expect(await screen.findByRole("tab", { name: "Daily" })).toHaveAttribute("aria-selected", "true");
      expect(await screen.findByText(/Your choice/)).toBeInTheDocument();
      (await screen.findByRole("button", { name: "Follow the channel" })).click();
      await waitFor(() =>
        expect(mocked.updateSettings).toHaveBeenCalledWith("tok", { release_check: null }),
      );
      // Stable's period is weekly again, and the hint says it follows.
      await waitFor(() => selected("Weekly"));
      expect(screen.getByRole("tab", { name: "Daily" })).toHaveAttribute("aria-selected", "false");
      expect(await screen.findByText(/Follows the channel/)).toBeInTheDocument();
      expect(screen.queryByText(/Your choice/)).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "Follow the channel" })).not.toBeInTheDocument();
    });

    it("is read-only as a whole while an environment variable owns the period, and still shows it", async () => {
      mocked.getPlatformReleases.mockResolvedValue(view());
      mocked.listJobs.mockResolvedValue(
        jobs(detectJob(86400, "QUASAR_PLATFORM_RELEASE_DETECT_INTERVAL")),
      );
      mocked.getSettings.mockResolvedValue(settings("weekly"));
      renderTab();

      expect(await screen.findByText(/Set by QUASAR_PLATFORM_RELEASE_DETECT_INTERVAL/)).toBeInTheDocument();
      // The environment says daily, whatever the stored choice is.
      selected("Daily");
      expect(screen.getByRole("tab", { name: "Daily" })).toBeDisabled();
      expect(screen.getByRole("tab", { name: "Weekly" })).toBeDisabled();
      expect(screen.queryByRole("button", { name: "Follow the channel" })).not.toBeInTheDocument();
    });

    it("says the period in words when an environment variable sets one that is neither a day nor a week", async () => {
      mocked.getPlatformReleases.mockResolvedValue(view());
      mocked.listJobs.mockResolvedValue(
        jobs(detectJob(6 * 3600, "QUASAR_PLATFORM_RELEASE_DETECT_INTERVAL")),
      );
      mocked.getSettings.mockResolvedValue(settings(null));
      renderTab();

      expect(
        await screen.findByText(/every 6 hours, set by QUASAR_PLATFORM_RELEASE_DETECT_INTERVAL/),
      ).toBeInTheDocument();
      for (const name of ["Daily", "Weekly"]) {
        const tab = screen.getByRole("tab", { name });
        expect(tab).toHaveAttribute("aria-selected", "false");
        expect(tab).toBeDisabled();
      }
    });

    it("shows the settings error and claims nothing about the stored choice when that read fails", async () => {
      mocked.getPlatformReleases.mockResolvedValue(view());
      mocked.listJobs.mockResolvedValue(jobs(detectJob(7 * 86400)));
      mocked.getSettings.mockRejectedValue(new ApiError(503, "internal", "settings unavailable"));
      renderTab();

      expect(await screen.findByRole("alert")).toHaveTextContent("settings unavailable");
      // The job still says what detection runs on.
      selected("Weekly");
      expect(screen.queryByText(/Follows the channel/)).not.toBeInTheDocument();
      expect(screen.queryByText(/Your choice/)).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "Follow the channel" })).not.toBeInTheDocument();
    });

    it("claims nothing about the stored choice while the settings read is loading", async () => {
      mocked.getPlatformReleases.mockResolvedValue(view());
      mocked.listJobs.mockResolvedValue(jobs(detectJob(7 * 86400)));
      mocked.getSettings.mockReturnValue(new Promise(() => {}) as never);
      renderTab();

      expect(await screen.findByRole("tab", { name: "Weekly" })).toHaveAttribute("aria-selected", "true");
      expect(screen.queryByText(/Follows the channel/)).not.toBeInTheDocument();
      expect(screen.queryByText(/Your choice/)).not.toBeInTheDocument();
    });

    it("names the picker by its visible label", async () => {
      mocked.getPlatformReleases.mockResolvedValue(view());
      renderTab();

      const tab = await screen.findByRole("tab", { name: "Daily" });
      expect(tab.closest('[role="tablist"]')).toHaveAccessibleName("Check for releases");
    });
  });

  it("Check now runs the detection job rather than the page's own read", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    mocked.runJobNow.mockResolvedValue({ run: { id: "run-1" } } as never);
    renderTab();

    (await screen.findByRole("button", { name: "Check now" })).click();

    await waitFor(() =>
      expect(mocked.runJobNow).toHaveBeenCalledWith("tok", "platform.release_detect"),
    );
  });

  it("puts the channel, the last check and the job's next run in the head", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    mocked.listJobs.mockResolvedValue({
      items: [
        {
          id: "platform.release_detect",
          enabled: true,
          next_run_at: "2026-09-07T02:00:00Z",
          schedule: { interval_secs: 604800, locked: true, locked_by: "instance_settings.release_check" },
        },
      ],
      next_cursor: null,
    } as never);
    renderTab();

    expect(await screen.findByText(/stable channel/)).toHaveTextContent(
      /next check Mon 02:00 UTC/,
    );
  });

  it("omits the next check rather than inventing one when the job says nothing", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    renderTab();

    expect(await screen.findByText(/stable channel/)).not.toHaveTextContent(/next check/);
  });

  it("offers Apply on an eligible host, and its confirmation names the live sessions force ends", async () => {
    mocked.getPlatformReleases.mockResolvedValue(eligibleHostView());
    mocked.listAllSessions.mockResolvedValue(sessionsOnH1(2));
    mocked.applyPlatformReleaseToHost.mockResolvedValue({ attempt: attempt() } as never);
    renderTab();

    await screen.findByText("Per-host detail");
    openPerHostDetail();
    screen.getByRole("button", { name: /^Apply$/ }).click();

    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText(/ends 2 live sessions/)).toBeInTheDocument();

    within(dialog).getByRole("checkbox").click();
    within(dialog).getByRole("button", { name: "Update" }).click();

    await waitFor(() =>
      expect(mocked.applyPlatformReleaseToHost).toHaveBeenCalledWith("tok", "h1", {
        release_id: "r1",
        force: true,
      }),
    );
  });

  it("sends force false by default", async () => {
    mocked.getPlatformReleases.mockResolvedValue(eligibleHostView());
    mocked.applyPlatformReleaseToHost.mockResolvedValue({ attempt: attempt() } as never);
    renderTab();

    await screen.findByText("Per-host detail");
    openPerHostDetail();
    screen.getByRole("button", { name: /^Apply$/ }).click();
    (await screen.findByRole("button", { name: "Update" })).click();

    await waitFor(() =>
      expect(mocked.applyPlatformReleaseToHost).toHaveBeenCalledWith("tok", "h1", {
        release_id: "r1",
        force: false,
      }),
    );
  });

  it("says the count is unknown rather than inventing one", async () => {
    mocked.getPlatformReleases.mockResolvedValue(eligibleHostView());
    mocked.listAllSessions.mockRejectedValue(new ApiError(503, "internal", "no"));
    renderTab();

    await screen.findByText("Per-host detail");
    openPerHostDetail();
    screen.getByRole("button", { name: /^Apply$/ }).click();
    expect(
      within(await screen.findByRole("dialog")).getByText(/ends every live session on this host/),
    ).toBeInTheDocument();
  });

  it("renders each attempt state on the target row, and no Apply while one is open", async () => {
    for (const [state, text] of [
      ["waiting_sessions", "Waiting for sessions to end"],
      ["pulling", "Pulling the image"],
      ["recreating", "Recreating the agent"],
      ["verifying", "Verifying"],
    ] as const) {
      mocked.getPlatformReleases.mockResolvedValue(
        eligibleHostView({ active_apply: { run: null, attempts: [attempt({ state })] } }),
      );
      const { unmount } = renderTab();
      expect(await screen.findByText(text)).toBeInTheDocument();
      openPerHostDetail();
      expect(screen.queryByRole("button", { name: /^Apply$/ })).not.toBeInTheDocument();
      unmount();
    }
  });

  it("carries a fleet run through the control plane's restart without a reload, then stops polling", async () => {
    vi.useFakeTimers();
    try {
      const advance = (ms: number) =>
        act(async () => {
          await vi.advanceTimersByTimeAsync(ms);
        });
      const cpAttempt = attempt({
        run_id: "run-1",
        target: "control_plane",
        host_id: null,
        node_name: null,
        state: "recreating",
        sessions_remaining: null,
      });
      const activeRun = {
        id: "run-1",
        release_id: "r1",
        state: "running",
        cancel_requested: false,
        current_target: "control_plane",
        current_host_id: null,
        error: null,
        skipped: [],
        attempts: [cpAttempt],
      } as unknown as PlatformApplyRun;
      const before = view();
      const done = view({
        installed: {
          control_plane: {
            ...before.installed.control_plane,
            version: "0.2.0",
            source_commit: NEW_COMMIT,
            schema_version: 75,
          },
          hosts: [{ ...before.installed.hosts[0], agent_version: "0.2.0", source_commit: NEW_COMMIT }],
        },
        targets: before.targets.map((t) => ({ ...t, eligible: false, reason: "up_to_date" as const })),
        active_apply: null,
      });
      mocked.getPlatformReleases
        .mockResolvedValueOnce(view({ active_apply: { run: activeRun, attempts: [cpAttempt] } }))
        .mockRejectedValueOnce(new TypeError("Failed to fetch"))
        .mockResolvedValue(done);

      renderTab();
      await advance(0);
      expect(mocked.getPlatformReleases).toHaveBeenCalledTimes(1);
      expect(screen.getByText("Fleet update")).toBeInTheDocument();
      expect(screen.getByText("Nothing has been applied on this instance yet.")).toBeInTheDocument();

      await advance(3000);
      expect(mocked.getPlatformReleases).toHaveBeenCalledTimes(2);
      expect(screen.getByText(/The control plane is restarting on the new release/)).toBeInTheDocument();
      expect(screen.getByText("Fleet update")).toBeInTheDocument();
      expect(screen.queryByText("could not load platform releases")).not.toBeInTheDocument();

      mocked.listPlatformAttempts.mockResolvedValue({ attempts: [{ ...cpAttempt, state: "succeeded" }] });
      await advance(3000);
      expect(mocked.getPlatformReleases).toHaveBeenCalledTimes(3);
      expect(screen.getByText("Up to date.")).toBeInTheDocument();
      expect(screen.getByText("all on v0.2.0")).toBeInTheDocument();
      expect(screen.queryByText("Fleet update")).not.toBeInTheDocument();
      expect(screen.queryByText(/The control plane is restarting/)).not.toBeInTheDocument();

      await advance(60_000);
      expect(mocked.getPlatformReleases).toHaveBeenCalledTimes(3);
      expect(screen.getByText(/· Updated$/)).toBeInTheDocument();
      expect(screen.queryByText("Nothing has been applied on this instance yet.")).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("shows how many sessions an open attempt is waiting on", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      eligibleHostView({ active_apply: { run: null, attempts: [attempt()] } }),
    );
    renderTab();

    expect(await screen.findByText(/waiting on 2 sessions/)).toBeInTheDocument();
  });

  it("renders a failed attempt's reason as text", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      eligibleHostView({
        active_apply: {
          run: null,
          attempts: [attempt({ state: "failed", reason: "recreate_failed" })],
        },
      }),
    );
    renderTab();

    expect(await screen.findByText(/this host's agent is stopped/)).toBeInTheDocument();
  });

  it("surfaces a refused apply through the action hook's toast", async () => {
    mocked.getPlatformReleases.mockResolvedValue(eligibleHostView());
    mocked.applyPlatformReleaseToHost.mockRejectedValue(
      new ApiError(409, "attempt_in_flight", "an update is already in flight on this host"),
    );
    renderTab();

    await screen.findByText("Per-host detail");
    openPerHostDetail();
    screen.getByRole("button", { name: /^Apply$/ }).click();
    (await screen.findByRole("button", { name: "Update" })).click();

    expect(
      await screen.findByText(/an update is already in flight on this host/),
    ).toBeInTheDocument();
  });

  it("lists the apply history with its digests", async () => {
    mocked.getPlatformReleases.mockResolvedValue(eligibleHostView());
    mocked.listPlatformAttempts.mockResolvedValue({
      attempts: [attempt({ state: "succeeded", sessions_remaining: null })],
    });
    renderTab();

    // "Apply · Updated", the row's own state line, over its digest step.
    expect(await screen.findByText("Apply", { selector: "span" })).toBeInTheDocument();
    expect(screen.getByText(/Updated/)).toBeInTheDocument();
    expect(screen.getByText(/111111111111/)).toBeInTheDocument();
  });

  it("lists a fault so a wrong state is visible", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      view({
        faults: [
          {
            kind: "agent_ahead_of_control_plane",
            host_id: "h1",
            node_name: "gpu-host-01",
            detail: "the agent is on release 0.3.0",
          },
        ],
      }),
    );
    renderTab();

    expect(await screen.findByText("Agent ahead of the control plane")).toBeInTheDocument();
    expect(screen.getByText(/the agent is on release 0\.3\.0/)).toBeInTheDocument();
  });
});

describe("ReleasesTab › manual update paths", () => {
  const hostIdentity = (over: Record<string, unknown> = {}) => ({
    host_id: "h1",
    node_name: "gpu-host-01",
    status: "online",
    agent_version: "0.1.0",
    source_commit: CP_COMMIT,
    built_at: "2026-08-19T09:14:02Z",
    install_mode: "registry",
    updater_present: true,
    identity_known: true,
    ...over,
  });

  /** A view whose one host is ineligible for `reason`, with `identity` as the
   *  facts the commands are keyed on. */
  function ineligible(reason: string, identity: Record<string, unknown> = {}): PlatformReleaseView {
    return view({
      installed: {
        control_plane: {
          version: "0.1.0",
          source_commit: NEW_COMMIT,
          built_at: "2026-08-19T09:14:02Z",
          schema_version: 75,
        },
        hosts: [hostIdentity(identity)],
      },
      targets: [
        { kind: "control_plane", host_id: null, node_name: null, eligible: true, reason: null, preflight: PF },
        { kind: "host", host_id: "h1", node_name: "gpu-host-01", eligible: false, reason, preflight: PF },
      ],
    } as Partial<PlatformReleaseView>);
  }

  it("a source-built host shows its commit, the release and the redeploy command, with no apply", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      ineligible("install_mode_source", { install_mode: "source" }),
    );
    renderTab();

    const block = await screen.findByTestId("manual-h1");
    expect(block).toHaveTextContent(CP_COMMIT.slice(0, 12));
    expect(block).toHaveTextContent("release 0.2.0");
    expect(block).toHaveTextContent("deploy/redeploy.sh <va|nvidia> v0.2.0");
    expect(screen.queryByRole("button", { name: /^apply/i })).not.toBeInTheDocument();
  });

  it("a host with no recovery actor shows the registry recipe and no updater to add", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      ineligible("updater_absent", { updater_present: false }),
    );
    renderTab();

    const block = await screen.findByTestId("manual-h1");
    expect(block).not.toHaveTextContent("quasar-updater");
    expect(block).toHaveTextContent("pull quasar-control-plane quasar-node-agent");
    expect(block).toHaveTextContent("QUASAR_CONTROL_IMAGE=");
  });

  it("a host with no identity is told to upgrade the agent first", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      ineligible("identity_unknown", {
        source_commit: null,
        install_mode: null,
        updater_present: null,
        identity_known: false,
      }),
    );
    renderTab();

    const block = await screen.findByTestId("manual-h1");
    expect(block).toHaveTextContent(/predates identity reporting/i);
    expect(block).toHaveTextContent("build unknown");
  });

  it("an offline host gets the state and no command to run at it", async () => {
    mocked.getPlatformReleases.mockResolvedValue(ineligible("host_offline", { status: "offline" }));
    renderTab();

    const block = await screen.findByTestId("manual-h1");
    expect(block).toHaveTextContent(/online first/i);
    expect(within(block).queryByRole("button", { name: /copy/i })).not.toBeInTheDocument();
  });

  it("an eligible target and a waiting one show no commands at all", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view()); // host: release_above_control_plane
    renderTab();

    expect((await screen.findAllByText("gpu-host-01")).length).toBeGreaterThan(0);
    expect(screen.queryByTestId("manual-h1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("manual-control-plane")).not.toBeInTheDocument();
  });
});

// ── Notifications card (#123) ────────────────────────────────────────────────
// No v3 mock covers this card; it reuses the rail's existing primitives, so the
// tests are about behaviour, not layout.

function webhook(
  over: Partial<NonNullable<PlatformReleaseView["release_webhook"]>> = {},
): PlatformReleaseView {
  return view({
    release_webhook: {
      enabled: false,
      url: "",
      secret_configured: false,
      last_delivery: null,
      ...over,
    },
  } as Partial<PlatformReleaseView>);
}

describe("ReleasesTab notifications", () => {
  it("renders no card at all on a server that does not serve the surface", async () => {
    mocked.getPlatformReleases.mockResolvedValue(view());
    renderTab();

    expect(await screen.findByText("Channel")).toBeInTheDocument();
    expect(screen.queryByText("Notifications")).not.toBeInTheDocument();
  });

  it("saves a URL and then offers the test send", async () => {
    mocked.getPlatformReleases.mockResolvedValue(webhook());
    mocked.updateSettings.mockResolvedValue({ settings: {} } as never);
    renderTab();

    const field = await screen.findByLabelText("Webhook URL");
    // Send test is gated until the field matches what is stored.
    expect(screen.getByRole("button", { name: "Send test" })).toBeDisabled();

    fireEvent.change(field, { target: { value: "https://hooks.example.com/a" } });
    screen.getByRole("button", { name: "Save URL" }).click();

    await waitFor(() =>
      expect(mocked.updateSettings).toHaveBeenCalledWith("tok", {
        release_webhook_url: "https://hooks.example.com/a",
      }),
    );
  });

  it("reports a refused test send from the 200 body rather than as a failure", async () => {
    mocked.getPlatformReleases.mockResolvedValue(webhook({ url: "https://hooks.example.com/a" }));
    mocked.testReleaseWebhook.mockResolvedValue({
      delivery: { ok: false, status_code: 404, error: "the webhook receiver answered 404 Not Found", duration_ms: 12 },
    } as never);
    renderTab();

    (await screen.findByRole("button", { name: "Send test" })).click();

    expect(await screen.findByText(/Not delivered: .*404/)).toBeInTheDocument();
  });

  it("surfaces the last failed delivery, and never the URL inside it", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      webhook({
        enabled: true,
        url: "https://hooks.example.com/services/T/B/SECRET",
        last_delivery: {
          release_id: "r1",
          release_version: "0.2.0",
          status: "failed",
          attempts: 2,
          attempted_at: "2026-09-06T02:00:00Z",
          status_code: 500,
          error: "the webhook receiver answered 500 Internal Server Error",
        },
      }),
    );
    renderTab();

    const alert = await screen.findByText(/Last notification failed/);
    expect(alert).toHaveTextContent("500");
    expect(alert).not.toHaveTextContent("SECRET");
  });

  it("toggles the switch through the settings PATCH", async () => {
    mocked.getPlatformReleases.mockResolvedValue(
      webhook({ enabled: false, url: "https://hooks.example.com/a" }),
    );
    mocked.updateSettings.mockResolvedValue({ settings: {} } as never);
    renderTab();

    (await screen.findByRole("button", { name: "Turn notifications on" })).click();

    await waitFor(() =>
      expect(mocked.updateSettings).toHaveBeenCalledWith("tok", { release_webhook_enabled: true }),
    );
  });
});

// Amendment 9: a blocked target reads Blocked, and the check that blocks it is
// shown with the fix its detail names.
describe("preflight on the targets card (#187)", () => {
  it("shows the blocking check and its fix for a blocked host", async () => {
    const v = view();
    v.targets = [
      { kind: "control_plane", host_id: null, node_name: null, eligible: false, reason: "up_to_date", preflight: PF },
      {
        kind: "host",
        host_id: "h1",
        node_name: "gpu-host-01",
        eligible: false,
        reason: "preflight_blocked",
        preflight: {
          state: "blocked",
          checked_at: "2026-09-05T11:00:00Z",
          checks: [
            { id: "agent_connected", status: "pass", detail: "the agent is connected" },
            {
              id: "health_addr_bindable",
              status: "fail",
              detail: "127.0.0.1:9091 is answered by node gpu-host-01 pid 4121, not this agent — free the port (ss -ltnp | grep 9091)",
            },
          ],
        },
      },
    ] as PlatformReleaseView["targets"];
    mocked.getPlatformReleases.mockResolvedValue(v);
    renderTab();

    expect(await screen.findByText("Blocked")).toBeInTheDocument();
    const note = await screen.findByTestId("preflight-h1");
    expect(note).toHaveTextContent("agent health port free");
    expect(note).toHaveTextContent("ss -ltnp | grep 9091");
    // The passing check is not listed: the note names fixes, not facts.
    expect(note).not.toHaveTextContent("the agent is connected");
    // The rollup line names the check rather than the generic reason.
    expect((await screen.findAllByText("Blocked: agent health port free")).length).toBeGreaterThan(0);
  });

  it("shows an unevaluated check as a warning and keeps the host eligible", async () => {
    const v = view();
    v.targets = [
      { kind: "control_plane", host_id: null, node_name: null, eligible: false, reason: "up_to_date", preflight: PF },
      {
        kind: "host",
        host_id: "h1",
        node_name: "gpu-host-01",
        eligible: true,
        reason: null,
        preflight: {
          state: "unknown",
          checked_at: null,
          checks: [{ id: "health_addr_bindable", status: "unknown", detail: "the agent has not reported this check" }],
        },
      },
    ] as PlatformReleaseView["targets"];
    mocked.getPlatformReleases.mockResolvedValue(v);
    renderTab();

    expect((await screen.findAllByText("Ready")).length).toBeGreaterThan(0);
    expect(await screen.findByTestId("preflight-h1")).toHaveTextContent("not evaluated");
  });
});

describe("Releases on an owned control plane (#363)", () => {
  function ownedView(migrates: boolean): PlatformReleaseView {
    const v = eligibleHostView({ available: [release({ migrates, schema_version: migrates ? 75 : 74 })] });
    Object.assign(v.installed.control_plane, {
      install_mode: "owned",
      machine_role: "combined",
      machine_node_name: "gpu-host-01",
    });
    v.installed.hosts[0].install_mode = "owned";
    return v;
  }

  it("says every machine's recovery actor moves first, and that sessions ride a non-migrating update", async () => {
    mocked.getPlatformReleases.mockResolvedValue(ownedView(false));
    renderTab();
    expect(await screen.findByText(/Each machine’s recovery actor is updated before its other services/)).toBeInTheDocument();
    expect(screen.getByText(/live sessions keep streaming while the control plane restarts/)).toBeInTheDocument();
    expect(screen.queryByText("Changes the database")).not.toBeInTheDocument();
  });

  it("says a migrating release dumps Quasar's own database before the control plane moves", async () => {
    const v = ownedView(true);
    Object.assign(v.installed.control_plane, { database_mode: "owned" });
    mocked.getPlatformReleases.mockResolvedValue(v);
    renderTab();
    expect(await screen.findByText("Changes the database")).toBeInTheDocument();
    expect(screen.getByText(/never applied unattended/)).toHaveTextContent(
      "Quasar dumps its database before the control plane moves",
    );
    expect(screen.queryByText(/not available in this version/)).not.toBeInTheDocument();
  });

  it("says a migrating release on the operator's own database needs their confirmed backup", async () => {
    const v = ownedView(true);
    Object.assign(v.installed.control_plane, { database_mode: "external" });
    mocked.getPlatformReleases.mockResolvedValue(v);
    renderTab();
    expect(await screen.findByText(/never applied unattended/)).toHaveTextContent(
      "needs your confirmation that you have a current backup of your own database",
    );
  });

  it("keeps the per-host detail to three columns, so Revert stays inside the rail", async () => {
    mocked.getPlatformReleases.mockResolvedValue(ownedView(false));
    renderTab();
    await screen.findByText("Per-host detail");
    openPerHostDetail();
    const heads = screen.getAllByRole("columnheader").map((th) => th.textContent);
    expect(heads).toEqual(["Target", "State", ""]);
  });

  it("counts the agents on the control plane's version under the host total", async () => {
    const v = ownedView(false);
    v.installed.hosts.push({ ...v.installed.hosts[0], host_id: "h2", node_name: "gpu-host-02", agent_version: "0.0.9" });
    mocked.getPlatformReleases.mockResolvedValue(v);
    renderTab();
    expect(await screen.findByText("1 on v0.1.0 · 1 older")).toBeInTheDocument();
  });
});
