import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../../auth/context", () => ({ useAuth: () => ({ token: "token" }) }));
const { addToastMock } = vi.hoisted(() => ({ addToastMock: vi.fn() }));
vi.mock("../../../components/Toast", () => ({ useToast: () => ({ addToast: addToastMock }) }));
// Hosts come from the fleet poll AdminLayout mounts above this page; stubbing
// the context is what keeps the page from opening a second hosts read.
let fleetHosts: Host[] = [];
vi.mock("../../../lib/fleet/FleetContext", () => ({
  useFleetContext: () => ({ hosts: fleetHosts, sessions: [] }),
}));
vi.mock("../../../api/admin", () => ({
  listAdminHomes: vi.fn(),
  listAdminHomeClaims: vi.fn(),
  listHosts: vi.fn(),
  tombstoneHome: vi.fn(),
  releaseHomeClaim: vi.fn(),
  runJobNow: vi.fn(),
}));

import * as adminApi from "../../../api/admin";
import { ApiError } from "../../../api/client";
import type { AdminHome, Host } from "../../../api/types";
import { SectionHeadProvider } from "../../../components/shell/sectionHead";
import { FLEET_TABS } from "../../../components/shell/sectionTabs";
import { StorageTab } from "./StorageTab";

// The page publishes its head to the Fleet section container — its Refresh /
// Reclaim pending actions render there, so every test mounts the container.
function renderPage() {
  return render(
    <MemoryRouter initialEntries={["/admin/fleet/storage"]}>
      <SectionHeadProvider title="Fleet" tabs={FLEET_TABS}>
        <StorageTab />
      </SectionHeadProvider>
    </MemoryRouter>,
  );
}

function makeHome(overrides: Partial<AdminHome>): AdminHome {
  return {
    id: "home-id",
    user_id: "u-alice",
    app_id: "a-steam",
    host_id: "h-lab",
    username: "alice",
    app_name: "Steam",
    host_name: "lab-host",
    provider: "local",
    ref: "/data/quasar/homes/alice/steam",
    bytes_used: 500,
    created_at: "2026-01-01T00:00:00Z",
    last_used_at: "2026-01-01T00:00:00Z",
    gc_after: null,
    ...overrides,
  };
}

function makeHost(overrides: Partial<Host> = {}): Host {
  return {
    id: "h-lab",
    node_name: "lab-host",
    status: "online",
    agent_version: "0.1.0",
    cpu_cores: 16,
    mem_mb: 65536,
    cpu_model: "AMD",
    last_registered_at: "2026-01-01T00:00:00Z",
    last_heartbeat_at: "2026-01-01T00:00:00Z",
    storage: [{ label: "root", path: "/var/lib/quasar", total_mb: 1_000_000, available_mb: 500_000 }],
    capacity_detection: "ok",
    capacity_reason: null,
    readiness: null,
    readiness_reported_at: null,
    capacity: { slots_total: 0, slots_used: 0, vram_mb_total: 0, vram_mb_used: 0 },
    ...overrides,
  } as Host;
}

describe("StorageTab", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(adminApi.listAdminHomeClaims).mockResolvedValue({ items: [], next_cursor: null } as never);
    addToastMock.mockClear();
    fleetHosts = [makeHost()];
  });

  it("shows the empty state with no homes", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({ items: [], next_cursor: null } as never);
    renderPage();
    await waitFor(() =>
      expect(screen.getByText(/No managed homes yet\. Enable/)).toBeTruthy(),
    );
    expect(screen.queryByText("alice")).toBeNull();
  });

  it("shows a claim-only conflict for admin diagnosis without a home row", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({ items: [], next_cursor: null } as never);
    vi.mocked(adminApi.listAdminHomeClaims).mockResolvedValue({
      items: [{ user_id: "u-alice", username: "alice", canonical_app_id: "a-steam", app_name: "Steam",
        host_id: null, host_name: null, state: "conflict", conflict_reason: "claim_owner_missing",
        materialized_at: null, recorded_host_ids: [] }], next_cursor: null,
    } as never);
    renderPage();
    await waitFor(() => expect(screen.getByText("Home ownership")).toBeTruthy());
    expect(screen.getByText("Claimed host was deleted")).toBeTruthy();
    expect(screen.getByText("Steam")).toBeTruthy();
    expect(screen.getByText(/No managed homes yet/)).toBeTruthy();
  });

  it("releases a claim whose host is gone, only after the admin says what they checked", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({ items: [], next_cursor: null } as never);
    vi.mocked(adminApi.listAdminHomeClaims).mockResolvedValue({
      items: [{ user_id: "u-alice", username: "alice", canonical_app_id: "a-steam", app_name: "Steam",
        host_id: null, host_name: null, state: "conflict", conflict_reason: "claim_owner_missing",
        materialized_at: null, recorded_host_ids: [], pending_home_operation: false }], next_cursor: null,
    } as never);
    vi.mocked(adminApi.releaseHomeClaim).mockResolvedValue(undefined as never);
    renderPage();

    fireEvent.click(await screen.findByLabelText(/Actions for alice's Steam claim/));
    fireEvent.click(screen.getByRole("menuitem", { name: "Release claim" }));
    const dialog = await screen.findByRole("dialog", { name: "Release home claim" });
    const release = within(dialog).getByRole("button", { name: "Release" }) as HTMLButtonElement;
    expect(release.disabled).toBe(true);
    expect(within(dialog).queryByRole("checkbox")).toBeNull();
    fireEvent.change(within(dialog).getByLabelText("What did you check"), { target: { value: "machine retired" } });
    fireEvent.click(release);

    // Strict: an older control plane answers 400 to a field it does not know.
    await waitFor(() => expect(vi.mocked(adminApi.releaseHomeClaim).mock.calls).toStrictEqual([["token", {
      user_id: "u-alice", app_id: "a-steam", expected_state: "conflict",
      expected_conflict_reason: "claim_owner_missing", attestation: "machine retired",
    }]]));
  });

  const heldClaim = {
    user_id: "u-alice", username: "alice", canonical_app_id: "a-steam", app_name: "Steam",
    host_id: null, host_name: null, state: "conflict", conflict_reason: "claim_owner_missing",
    materialized_at: null, recorded_host_ids: [], pending_home_operation: true,
  };
  async function openHeldRelease() {
    fireEvent.click(await screen.findByLabelText(/Actions for alice's Steam claim/));
    fireEvent.click(screen.getByRole("menuitem", { name: "Release claim" }));
    const dialog = await screen.findByRole("dialog", { name: "Release home claim" });
    return {
      dialog,
      release: within(dialog).getByRole("button", { name: "Release" }) as HTMLButtonElement,
      note: within(dialog).getByLabelText("What did you check"),
      tick: within(dialog).getByRole("checkbox", {
        name: "I checked that nothing on that machine still uses this home.",
      }) as HTMLInputElement,
    };
  }

  it("ends the hold of a claim whose host is gone, only with the note and the tick", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({ items: [], next_cursor: null } as never);
    vi.mocked(adminApi.listAdminHomeClaims).mockResolvedValue({ items: [heldClaim], next_cursor: null } as never);
    vi.mocked(adminApi.releaseHomeClaim).mockResolvedValue(undefined as never);
    renderPage();

    const first = await openHeldRelease();
    expect(within(first.dialog).getByText(/never confirmed that it closed/).textContent).toMatch(/network share/);
    expect(within(first.dialog).getByText(/never confirmed that it closed/).textContent).toMatch(/enrolled again/);
    expect(within(first.dialog).getByText(/never confirmed that it closed/).textContent).toMatch(/cannot check this for you/);
    fireEvent.click(first.tick);
    expect(first.release.disabled).toBe(true);
    fireEvent.click(within(first.dialog).getByRole("button", { name: "Cancel" }));

    const { release, note, tick } = await openHeldRelease();
    expect(tick.checked).toBe(false);
    fireEvent.change(note, { target: { value: "machine retired" } });
    expect(release.disabled).toBe(true);
    fireEvent.click(tick);
    expect(release.disabled).toBe(false);
    fireEvent.click(release);

    await waitFor(() => expect(vi.mocked(adminApi.releaseHomeClaim).mock.calls).toStrictEqual([["token", {
      user_id: "u-alice", app_id: "a-steam", expected_state: "conflict",
      expected_conflict_reason: "claim_owner_missing", expected_pending_home_operation: true,
      attestation: "machine retired",
    }]]));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("keeps the dialog open on a changed claim and reads the claims again", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({ items: [], next_cursor: null } as never);
    vi.mocked(adminApi.listAdminHomeClaims).mockResolvedValue({ items: [heldClaim], next_cursor: null } as never);
    vi.mocked(adminApi.releaseHomeClaim).mockRejectedValue(new ApiError(409, "conflict", "changed"));
    renderPage();

    const { dialog, release, note, tick } = await openHeldRelease();
    fireEvent.change(note, { target: { value: "machine retired" } });
    fireEvent.click(tick);
    const reads = vi.mocked(adminApi.listAdminHomeClaims).mock.calls.length;
    fireEvent.click(release);

    expect((await within(dialog).findByRole("alert")).textContent).toMatch(/This claim changed/);
    await waitFor(() => expect(vi.mocked(adminApi.listAdminHomeClaims).mock.calls.length).toBeGreaterThan(reads));
  });

  it("does not offer release for a claim with a recorded host", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({ items: [], next_cursor: null } as never);
    vi.mocked(adminApi.listAdminHomeClaims).mockResolvedValue({
      items: [{ user_id: "u-alice", username: "alice", canonical_app_id: "a-steam", app_name: "Steam",
        host_id: null, host_name: null, state: "conflict", conflict_reason: "location_mismatch",
        materialized_at: null, recorded_host_ids: ["h-2"], pending_home_operation: false }], next_cursor: null,
    } as never);
    renderPage();

    fireEvent.click(await screen.findByLabelText(/Actions for alice's Steam claim/));
    const item = screen.getByRole("menuitem", { name: "Release claim" }) as HTMLButtonElement;
    expect(item.disabled || item.getAttribute("aria-disabled") === "true").toBe(true);
  });

  it("shows pending cleanup proof and unsupported older-agent coverage", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({ items: [], next_cursor: null } as never);
    vi.mocked(adminApi.listAdminHomeClaims).mockResolvedValue({
      items: [{ user_id: "u-alice", username: "alice", canonical_app_id: "a-steam", app_name: "Steam",
        host_id: "host-role", host_name: "test role", state: "reserved", conflict_reason: null,
        materialized_at: null, recorded_host_ids: [], pending_home_operation: true,
        home_cleanup_capability: "unsupported", legacy_unprotected_dispatch: true }], next_cursor: null,
    } as never);
    renderPage();
    await waitFor(() => expect(screen.getByText("Cleanup proof pending; this home remains protected")).toBeTruthy());
    expect(screen.getByText("Earlier dispatch lacked cleanup proof")).toBeTruthy();
    expect(screen.getByText("Agent cleanup capability: unsupported")).toBeTruthy();
  });

  it("publishes the section head sub-line and storage count", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [makeHome({ id: "h1", bytes_used: 500 })],
      next_cursor: null,
    } as never);
    renderPage();
    await waitFor(() => expect(screen.getByText(/1 managed home/)).toBeTruthy());
    expect(screen.getByText("1", { selector: ".cnt" })).toBeTruthy();
  });

  it("shows the KPI strip: managed homes, total size, active, pending cleanup", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [
        makeHome({ id: "h1", bytes_used: 500, gc_after: null }),
        makeHome({ id: "h2", bytes_used: 1024 * 1024 * 1024, gc_after: "2026-02-01T00:00:00Z" }),
        makeHome({ id: "h3", bytes_used: 6.5 * 1024 * 1024 * 1024, gc_after: null }),
      ],
      next_cursor: null,
    } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("Managed homes")).toBeTruthy());
    const managedHomesCard = screen.getByText("Managed homes").closest<HTMLElement>(".card")!;
    expect(within(managedHomesCard).getByText("3")).toBeTruthy();
    expect(screen.getByText("Active")).toBeTruthy();
    expect(screen.getByText("Pending cleanup")).toBeTruthy();
    expect(screen.getByText("attached to a user")).toBeTruthy();
    // One formatter (lib/format/bytes) for the head sub-line, the KPI and the
    // Size column, so a home never reads two sizes on one screen — and it keeps
    // the fraction rather than rounding 7.5 GB down to 7.
    const totalSizeCard = screen.getByText("Total size").closest<HTMLElement>(".card")!;
    expect(within(totalSizeCard).getByText("7.5 GB")).toBeTruthy();
  });

  it("groups homes by user, collapsed until expanded", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [
        makeHome({ id: "h1", app_id: "a-steam", app_name: "Steam", bytes_used: 500 }),
        makeHome({ id: "h2", app_id: "a-portal", app_name: "Portal 2", bytes_used: 300 }),
      ],
      next_cursor: null,
    } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("alice")).toBeTruthy());
    expect(screen.queryByText("Steam")).toBeNull();
    expect(screen.queryByText("Portal 2")).toBeNull();

    fireEvent.click(screen.getByLabelText("Expand row"));
    expect(screen.getByText("Steam")).toBeTruthy();
    expect(screen.getByText("Portal 2")).toBeTruthy();
  });

  it("shows last-used and the short home id in the per-home meta line", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [makeHome({ id: "home-abcdefgh12345", last_used_at: "2026-01-01T00:00:00Z" })],
      next_cursor: null,
    } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("alice")).toBeTruthy());
    fireEvent.click(screen.getByLabelText("Expand row"));

    expect(screen.getByText(/Last used .* · home-abc/)).toBeTruthy();
  });

  it("shows a State chip per home once expanded", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [
        makeHome({ id: "h1", app_id: "a-steam", app_name: "Steam", bytes_used: 100 }),
        makeHome({ id: "h2", app_id: null, app_name: null, host_id: null, host_name: null, bytes_used: 250 }),
      ],
      next_cursor: null,
    } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("alice")).toBeTruthy());
    fireEvent.click(screen.getByLabelText("Expand row"));

    const expanded = screen.getByText("Steam").closest("table")!;
    expect(within(expanded).getByText("Active")).toBeTruthy();
    expect(within(expanded).getByText("Host deleted")).toBeTruthy();
    // Appears twice for this row: the Host column's sub-line, and the State
    // chip (an app-orphaned home's state is also literally "App deleted").
    expect(within(expanded).getAllByText("App deleted").length).toBeGreaterThan(0);
  });

  it("buckets homes with no linked user under a clearly-labeled group", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [makeHome({ id: "h1", user_id: null, username: null, bytes_used: 42 })],
      next_cursor: null,
    } as never);
    renderPage();

    // Both the group's User cell and its State chip read "No linked user".
    await waitFor(() => expect(screen.getAllByText("No linked user").length).toBeGreaterThan(0));
  });

  it("deletes a home from its expanded row via the row menu, after confirming", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [makeHome({ id: "h1", bytes_used: 500 })],
      next_cursor: null,
    } as never);
    vi.mocked(adminApi.tombstoneHome).mockResolvedValue(undefined as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("alice")).toBeTruthy());
    fireEvent.click(screen.getByLabelText("Expand row"));
    fireEvent.click(screen.getByLabelText(/Actions for alice home/));
    fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));

    const dialog = await screen.findByRole("dialog", { name: "Delete managed home" });
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete" }));

    await waitFor(() => expect(adminApi.tombstoneHome).toHaveBeenCalledWith("token", "h1"));
  });

  it("filters by user or host via the toolbar search", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [
        makeHome({ id: "h1", user_id: "u-alice", username: "alice", bytes_used: 100 }),
        makeHome({ id: "h2", user_id: "u-bob", username: "bob", host_name: "node-2", bytes_used: 200 }),
      ],
      next_cursor: null,
    } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("alice")).toBeTruthy());
    expect(screen.getByText("bob")).toBeTruthy();

    fireEvent.change(screen.getByPlaceholderText("Filter by user or host"), { target: { value: "bob" } });
    expect(screen.queryByText("alice")).toBeNull();
    expect(screen.getByText("bob")).toBeTruthy();
  });

  it("filters by provider via the toolbar select", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [
        makeHome({ id: "h1", user_id: "u-alice", username: "alice", provider: "local", bytes_used: 100 }),
        makeHome({ id: "h2", user_id: "u-bob", username: "bob", provider: "auto", bytes_used: 200 }),
      ],
      next_cursor: null,
    } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("alice")).toBeTruthy());
    fireEvent.change(screen.getByLabelText("Filter by provider"), { target: { value: "auto" } });
    expect(screen.queryByText("alice")).toBeNull();
    expect(screen.getByText("bob")).toBeTruthy();
  });

  it("offers no storage-provider control, and points at where the root is set", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({ items: [], next_cursor: null } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText(/storage root/i)).toBeTruthy());
    // Only the provider filter select exists — nothing that writes settings.
    expect(screen.queryByRole("combobox", { name: /new homes use/i })).toBeNull();
    expect(screen.getByText(/Fleet › Hosts › Settings/)).toBeTruthy();
  });

  it("never renders the removed legacy-volume banner or escape hatch, even for a legacy-provider home", async () => {
    // A home can still legitimately carry the pre-#473 "volume" value in its
    // own `provider` column (old data) — the Provider cell honestly labels
    // it "Volume"; what must not come back is the removed banner/button.
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [makeHome({ id: "h1", provider: "volume" })],
      next_cursor: null,
    } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("alice")).toBeTruthy());
    expect(screen.queryByText(/Legacy/i)).toBeNull();
    expect(screen.queryByRole("button", { name: /use host storage roots/i })).toBeNull();
  });

  it("reclaim pending runs the home.gc job once per host with a pending home", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [
        makeHome({ id: "h1", user_id: "u-alice", username: "alice", host_id: "h-lab", gc_after: "2026-02-01T00:00:00Z", bytes_used: 100 }),
        makeHome({ id: "h2", user_id: "u-bob", username: "bob", host_id: "h-lab", gc_after: "2026-02-01T00:00:00Z", bytes_used: 200 }),
        makeHome({ id: "h3", user_id: "u-carl", username: "carl", host_id: "h-node2", gc_after: "2026-02-01T00:00:00Z", bytes_used: 50 }),
        makeHome({ id: "h4", user_id: "u-dana", username: "dana", bytes_used: 300 }),
      ],
      next_cursor: null,
    } as never);
    vi.mocked(adminApi.runJobNow).mockResolvedValue({
      run_id: "run-1",
      state: "pending",
      scheduled_for: "2026-08-29T00:00:00Z",
    } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("Reclaim pending")).toBeTruthy());
    fireEvent.click(screen.getByText("Reclaim pending"));

    // Two distinct hosts have a pending home (h-lab, h-node2).
    const dialog = await screen.findByRole("dialog", { name: "Reclaim pending homes" });
    expect(within(dialog).getByText(/Runs the cleanup job now on 2 hosts/)).toBeTruthy();
    fireEvent.click(within(dialog).getByRole("button", { name: "Reclaim" }));

    await waitFor(() => expect(adminApi.runJobNow).toHaveBeenCalledTimes(2));
    expect(adminApi.runJobNow).toHaveBeenCalledWith("token", "home.gc", { host_id: "h-lab" });
    expect(adminApi.runJobNow).toHaveBeenCalledWith("token", "home.gc", { host_id: "h-node2" });
    expect(adminApi.tombstoneHome).not.toHaveBeenCalled();
  });

  it("disables Reclaim pending, with a hint, when nothing is pending", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [makeHome({ id: "h1", bytes_used: 100 })],
      next_cursor: null,
    } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("Reclaim pending")).toBeTruthy());
    const btn = screen.getByText("Reclaim pending").closest("button")!;
    expect(btn).toBeDisabled();
    expect(btn.title).toMatch(/No homes are pending cleanup/);
  });

  it("reports a partial failure when queuing the cleanup job on some hosts fails", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [
        makeHome({ id: "h1", host_id: "h-lab", gc_after: "2026-02-01T00:00:00Z" }),
        makeHome({ id: "h2", host_id: "h-node2", gc_after: "2026-02-01T00:00:00Z" }),
      ],
      next_cursor: null,
    } as never);
    vi.mocked(adminApi.runJobNow)
      .mockResolvedValueOnce({ run_id: "run-1", state: "pending", scheduled_for: "2026-08-29T00:00:00Z" } as never)
      .mockRejectedValueOnce(new ApiError(409, "job_already_running", "conflict"));
    renderPage();

    await waitFor(() => expect(screen.getByText("Reclaim pending")).toBeTruthy());
    fireEvent.click(screen.getByText("Reclaim pending"));
    const dialog = await screen.findByRole("dialog", { name: "Reclaim pending homes" });
    fireEvent.click(within(dialog).getByRole("button", { name: "Reclaim" }));

    await waitFor(() => expect(adminApi.runJobNow).toHaveBeenCalledTimes(2));
    await waitFor(() =>
      expect(addToastMock).toHaveBeenCalledWith(
        expect.objectContaining({ variant: "danger", title: expect.stringContaining("Queued cleanup on 1 of 2 hosts") }),
      ),
    );
  });

  it("opens no hosts read of its own — the allocated figure rides on the fleet poll", async () => {
    vi.mocked(adminApi.listAdminHomes).mockResolvedValue({
      items: [makeHome({ id: "h1" })],
      next_cursor: null,
    } as never);
    renderPage();

    await waitFor(() => expect(screen.getByText("alice")).toBeTruthy());
    expect(adminApi.listHosts).not.toHaveBeenCalled();
    expect(screen.queryByRole("alert")).toBeNull();
  });
});
