// Fleet › Storage: managed-home oversight, grouped by user with a per-home
// expand (control-api.md AdminHome / storage.home.tombstone). "Delete" is the
// label; "tombstone" stays the identifier vocabulary (#386) — do not rename
// either to match the other.
//
// Provider is not admin-configurable here: `auto` and `local` resolve
// identically and `volume` was removed outright (#473) — there is nothing
// left to choose, so the toolbar's right slot is a read-only hint instead of
// a control.
//
// "Reclaim pending" does not re-tombstone: TombstoneHome sets
// `gc_after = now()` unconditionally, so calling it again on an
// already-pending home would push its 24h grace period further out instead
// of reclaiming it sooner. It runs the `home.gc` job (host-scoped, adopted —
// see cmd/quasar-control/app.go) now, once per host that has a pending home.

import { useMemo, useState } from "react";
import * as adminApi from "../../../api/admin";
import { ApiError } from "../../../api/client";
import type { AdminHome, AdminHomeClaim, AdminHomeClaimsResponse, AdminHomesResponse, StorageProvider } from "../../../api/types";
import { useAuth } from "../../../auth/context";
import { ActionsMenu, type ActionsMenuItem } from "../../../components/ActionsMenu";
import { Bar } from "../../../components/Bar";
import { Button } from "../../../components/Button";
import { Chip } from "../../../components/Chip";
import { IconSearch } from "../../../components/icons";
import { Modal } from "../../../components/Modal";
import { ResourceStates } from "../../../components/ResourceStates";
import { Table, type TableColumn } from "../../../components/Table";
import { Checkbox } from "../../../components/TextField";
import { useToast } from "../../../components/Toast";
import { bytes, bytesFromMb } from "../../../lib/format/bytes";
import { useFleetContext } from "../../../lib/fleet/FleetContext";
import { relativeTime } from "../../../lib/format/relativeTime";
import { useAdminAction } from "../../../lib/resource/action";
import { rethrowPartialData, useResource } from "../../../lib/resource/react";
import { useSectionHead } from "../../../components/shell/sectionHead";
import { runNowErrorMessage } from "./jobsFormat";
import {
  distinctHostCount,
  distinctProviders,
  groupHomesByUser,
  homeState,
  isAppOrphaned,
  isHostOrphaned,
  NO_USER_KEY,
  type StorageUserGroup,
} from "./storageGroups";
import "../../../styles/admin/fleet.css";

const HOME_GC_JOB_ID = "home.gc";

const CLAIM_REASONS: Record<string, string> = {
  legacy_location_uncertain: "Recorded locations disagree",
  claim_owner_missing: "Claimed host was deleted",
  location_mismatch: "Recorded location differs from claim",
  gc_pending: "Home pending confirmed cleanup",
};

const PROVIDER_LABELS: Partial<Record<StorageProvider, string>> = {
  auto: "Automatic",
  local: "Local directory",
};

function providerLabel(value: string): string {
  const known = PROVIDER_LABELS[value as StorageProvider];
  if (known) return known;
  return value.length === 0 ? "—" : value[0].toUpperCase() + value.slice(1);
}

function releaseFailure(e: unknown): string {
  if (e instanceof ApiError && e.code === "conflict") {
    return "This claim changed since the page loaded. Close this and check it again.";
  }
  if (e instanceof ApiError && e.code === "home_in_use") {
    return "A session or home operation is using this claim. Stop it first.";
  }
  return e instanceof ApiError ? e.message : "Release failed.";
}

export function StorageTab() {
  const { token } = useAuth();
  const { addToast } = useToast();

  const res = useResource({
    label: "storage",
    initialData: [] as AdminHome[],
    fetch: async (ctx): Promise<AdminHome[]> => {
      try {
        return (await adminApi.listAdminHomes(ctx.token, {}, ctx.signal)).items;
      } catch (e: unknown) {
        // P5-05 not yet merged on an older control plane — show empty, not an error.
        if (e instanceof ApiError && e.status === 404) return [];
        rethrowPartialData<AdminHomesResponse, AdminHome[]>(e, (r) => r.items);
      }
    },
  });
  const homes = res.data ?? [];
  const [claimCursors, setClaimCursors] = useState<string[]>([""]);
  const claimCursor = claimCursors[claimCursors.length - 1];
  const claimsRes = useResource<AdminHomeClaimsResponse & { unsupported?: boolean }>({
    label: "home ownership",
    initialData: { items: [], next_cursor: null },
    fetch: async (ctx) => {
      try {
        return await adminApi.listAdminHomeClaims(ctx.token, { limit: 100, cursor: claimCursor });
      } catch (e: unknown) {
        if (e instanceof ApiError && e.status === 404) return { items: [], next_cursor: null, unsupported: true };
        throw e;
      }
    },
  }, [claimCursor]);
  const claims = claimsRes.data;
  // Feeds the "allocated" KPI sub-line only, off the fleet poll above this page
  // (lib/fleet) rather than a second read that could disagree with it.
  const { hosts } = useFleetContext();

  const [query, setQuery] = useState("");
  const [providerFilter, setProviderFilter] = useState<string>("all");
  const [expandedKeys, setExpandedKeys] = useState<Set<string>>(new Set());
  const [tombstoning, setTombstoning] = useState<AdminHome | null>(null);
  const [tombstoneError, setTombstoneError] = useState<string | null>(null);
  const [tombstoneInFlight, setTombstoneInFlight] = useState(false);
  const [releasing, setReleasing] = useState<AdminHomeClaim | null>(null);
  const [releaseNote, setReleaseNote] = useState("");
  const [releaseChecked, setReleaseChecked] = useState(false);
  const [releaseError, setReleaseError] = useState<string | null>(null);
  const [reclaimOpen, setReclaimOpen] = useState(false);
  const [reclaiming, setReclaiming] = useState(false);

  // ── KPI strip (fleet-wide — unaffected by the toolbar filters below) ─────
  const totalBytes = useMemo(() => homes.reduce((s, h) => s + h.bytes_used, 0), [homes]);
  const hostsWithHomes = useMemo(() => distinctHostCount(homes), [homes]);
  const activeCount = useMemo(
    () => homes.filter((h) => h.user_id != null && !h.gc_after).length,
    [homes],
  );
  const pendingHomes = useMemo(() => homes.filter((h) => !!h.gc_after), [homes]);
  const pendingBytes = useMemo(() => pendingHomes.reduce((s, h) => s + h.bytes_used, 0), [pendingHomes]);
  const pendingHostIds = useMemo(
    () => Array.from(new Set(pendingHomes.filter((h) => h.host_id != null).map((h) => h.host_id!))),
    [pendingHomes],
  );
  const allocatedMb = useMemo(
    () => hosts.reduce((s, h) => s + (h.storage ?? []).reduce((ss, v) => ss + v.total_mb, 0), 0),
    [hosts],
  );

  // ── Toolbar filters ───────────────────────────────────────────────────
  const providerOptions = useMemo(() => distinctProviders(homes), [homes]);
  const filteredHomes = useMemo(() => {
    const q = query.trim().toLowerCase();
    return homes.filter((h) => {
      if (providerFilter !== "all" && h.provider !== providerFilter) return false;
      if (!q) return true;
      return (h.username ?? "").toLowerCase().includes(q) || (h.host_name ?? "").toLowerCase().includes(q);
    });
  }, [homes, query, providerFilter]);
  const groups = useMemo(() => groupHomesByUser(filteredHomes), [filteredHomes]);

  const toggleExpand = (key: string) => {
    setExpandedKeys((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  // ── Delete (tombstone) — single home ──────────────────────────────────
  const confirmTombstone = async () => {
    if (!token || !tombstoning) return;
    setTombstoneInFlight(true);
    setTombstoneError(null);
    try {
      await res.mutate((ctx) => adminApi.tombstoneHome(ctx.token, tombstoning.id));
      setTombstoning(null);
      await res.refresh({ silent: true });
      await claimsRes.refresh({ silent: true });
    } catch (e: unknown) {
      if (e instanceof ApiError && e.code === "home_in_use") {
        setTombstoneError("Cannot delete. A live session is currently using this home.");
      } else {
        setTombstoneError(e instanceof ApiError ? e.message : "Delete failed.");
      }
    } finally {
      setTombstoneInFlight(false);
    }
  };

  // ── Release a claim whose host is gone (amendment 15, #379) ────────────
  // The server decides releasability; the menu only offers it for the shape
  // it can accept (a conflict with no owner and no recorded host). A claim that
  // still has a hold needs the tick box too (#347).
  const showRelease = (c: AdminHomeClaim | null) => {
    setReleaseNote("");
    setReleaseChecked(false);
    setReleaseError(null);
    setReleasing(c);
  };
  const release = useAdminAction<[AdminHomeClaim, string], void>(
    (c, attestation) => claimsRes.mutate((ctx) => adminApi.releaseHomeClaim(ctx.token, {
      user_id: c.user_id,
      app_id: c.canonical_app_id,
      expected_state: c.state,
      expected_conflict_reason: c.conflict_reason!,
      ...(c.pending_home_operation && { expected_pending_home_operation: true as const }),
      attestation,
    })),
    {
      failure: releaseFailure,
      onSuccess: () => {
        showRelease(null);
        void claimsRes.refresh({ silent: true });
        void res.refresh({ silent: true });
      },
      onFailure: (e) => {
        setReleaseError(releaseFailure(e));
        // So that "check it again" shows the claim as it is now.
        if (e instanceof ApiError && e.code === "conflict") void claimsRes.refresh({ silent: true });
      },
    },
  );
  const releaseInFlight = release.pending != null;
  const releasable = (c: AdminHomeClaim) =>
    c.state === "conflict" && !c.host_id && c.recorded_host_ids.length === 0;

  // ── Reclaim pending — runs the home.gc job now, once per host that has a
  //    pending home (see the file banner for why this isn't tombstoneHome).
  const confirmReclaim = async () => {
    if (!token || pendingHostIds.length === 0) return;
    setReclaiming(true);
    const results = await Promise.allSettled(
      pendingHostIds.map((hostId) => adminApi.runJobNow(token, HOME_GC_JOB_ID, { host_id: hostId })),
    );
    const failed = results.filter((r): r is PromiseRejectedResult => r.status === "rejected");
    setReclaiming(false);
    setReclaimOpen(false);
    if (failed.length > 0) {
      const reason = failed[0].reason;
      const body =
        reason instanceof ApiError ? runNowErrorMessage(reason.code, reason.message) : "Could not queue the run.";
      addToast({
        variant: "danger",
        title: `Queued cleanup on ${results.length - failed.length} of ${results.length} host${results.length === 1 ? "" : "s"}`,
        body,
      });
    } else {
      addToast({ variant: "success", title: `Queued cleanup on ${results.length} host${results.length === 1 ? "" : "s"}` });
    }
  };

  const actionsForHome = (h: AdminHome): ActionsMenuItem[] => [
    {
      key: "delete",
      label: "Delete",
      variant: "danger",
      disabled: !!h.gc_after,
      onClick: () => { setTombstoneError(null); setTombstoning(h); },
    },
  ];

  const homeColumns: TableColumn<AdminHome>[] = [
    {
      key: "host",
      header: "Host",
      render: (h) => (
        <div className="qtable-stack">
          {isHostOrphaned(h) ? (
            <span className="sub tone-warning">Host deleted</span>
          ) : (
            <span>{h.host_name}</span>
          )}
          {isAppOrphaned(h) ? (
            <span className="sub">App deleted</span>
          ) : (
            <span className="sub">{h.app_name}</span>
          )}
          <span className="sub" title={h.id}>
            Last used {relativeTime(h.last_used_at)} · {h.id.slice(0, 8)}
          </span>
        </div>
      ),
    },
    {
      key: "provider",
      header: "Provider",
      render: (h) => <span className="sub">{providerLabel(h.provider)}</span>,
    },
    {
      key: "usage",
      header: "Usage",
      render: (h) => {
        const pct = totalBytes > 0 ? Math.round((h.bytes_used / totalBytes) * 100) : 0;
        return <Bar percent={pct} variant="grad" value={`${pct}%`} />;
      },
    },
    {
      key: "size",
      header: "Size",
      mobileLabel: "Size",
      align: "right",
      render: (h) => bytes(h.bytes_used),
    },
    {
      key: "state",
      header: "State",
      render: (h) => {
        const s = homeState(h);
        return <Chip variant={s.variant}>{s.label}</Chip>;
      },
    },
    {
      key: "actions",
      header: "",
      mobileLabel: "",
      render: (h) => (
        <div className="cell-actions">
          <ActionsMenu items={actionsForHome(h)} label={`Actions for ${h.username ?? "this"} home on ${h.host_name ?? "an unknown host"}`} />
        </div>
      ),
    },
  ];

  const groupColumns: TableColumn<StorageUserGroup>[] = [
    {
      key: "user",
      header: "User",
      render: (g) =>
        g.key === NO_USER_KEY ? (
          <div className="qtable-stack">
            <span>No linked user</span>
            <span className="sub">Owning account deleted, or never linked</span>
          </div>
        ) : (
          <span className="primary" title={g.userId ?? undefined}>{g.username ?? "—"}</span>
        ),
    },
    {
      key: "host",
      header: "Host",
      render: (g) => {
        const n = distinctHostCount(g.homes);
        if (n === 1) {
          const only = g.homes.find((h) => h.host_id != null);
          return <span className="sub">{only ? only.host_name : "Host deleted"}</span>;
        }
        return <span className="sub">{n} host{n === 1 ? "" : "s"}</span>;
      },
    },
    {
      key: "provider",
      header: "Provider",
      render: (g) => {
        const providers = distinctProviders(g.homes);
        return <span className="sub">{providers.length === 1 ? providerLabel(providers[0]) : "Mixed"}</span>;
      },
    },
    {
      key: "usage",
      header: "Usage",
      render: (g) => {
        const pct = totalBytes > 0 ? Math.round((g.totalBytes / totalBytes) * 100) : 0;
        return <Bar percent={pct} variant="grad" value={`${pct}%`} />;
      },
    },
    {
      key: "size",
      header: "Size",
      mobileLabel: "Size",
      align: "right",
      render: (g) => bytes(g.totalBytes),
    },
    {
      key: "state",
      header: "State",
      render: (g) => {
        const pending = g.homes.filter((h) => !!h.gc_after).length;
        if (pending > 0) return <Chip variant="warning">{pending} pending</Chip>;
        if (g.key === NO_USER_KEY) return <Chip variant="neutral">No linked user</Chip>;
        return <Chip variant="success">Active</Chip>;
      },
    },
    {
      key: "actions",
      header: "",
      mobileLabel: "",
      render: () => null,
    },
  ];

  const renderExpandedGroup = (g: StorageUserGroup) => (
    <Table columns={homeColumns} rows={g.homes} rowKey={(h) => h.id} />
  );

  const claimColumns: TableColumn<AdminHomeClaim>[] = [
    { key: "user", header: "User", render: (c) => <span className="primary" title={c.user_id}>{c.username ?? c.user_id.slice(0, 8)}</span> },
    { key: "app", header: "App", render: (c) => <span title={c.canonical_app_id}>{c.app_name ?? c.canonical_app_id.slice(0, 8)}</span> },
    { key: "owner", header: "Claimed host", render: (c) => <span title={c.host_id ?? undefined}>{c.host_name ?? (c.host_id ? c.host_id.slice(0, 8) : "Unknown")}</span> },
    { key: "state", header: "State", render: (c) => <Chip variant={c.state === "conflict" ? "warning" : c.state === "materialized" ? "success" : "neutral"}>{c.state}</Chip> },
    { key: "evidence", header: "Evidence", render: (c) => (
      <div className="qtable-stack">
        <span>{c.conflict_reason ? CLAIM_REASONS[c.conflict_reason] ?? c.conflict_reason : c.state === "materialized" ? "Running mount observed" : "Ownership reserved"}</span>
        {c.pending_home_operation && <span className="sub">Cleanup proof pending; this home remains protected</span>}
        {c.legacy_unprotected_dispatch && <span className="sub">Earlier dispatch lacked cleanup proof</span>}
        <span className="sub">Agent cleanup capability: {c.home_cleanup_capability ?? "unknown"}</span>
        <span className="sub">Recorded hosts: {c.recorded_host_ids.length ? c.recorded_host_ids.join(", ") : "none"}</span>
        {c.materialized_at && <span className="sub">Last mounted {relativeTime(c.materialized_at)}</span>}
      </div>
    ) },
    {
      key: "actions",
      header: "",
      mobileLabel: "",
      render: (c) => (
        <div className="cell-actions">
          <ActionsMenu
            items={[{
              key: "release",
              label: "Release claim",
              variant: "danger",
              disabled: !releasable(c),
              onClick: () => showRelease(c),
            }]}
            label={`Actions for ${c.username ?? "this user"}'s ${c.app_name ?? "app"} claim`}
          />
        </div>
      ),
    },
  ];

  // The head is the Fleet section's (../Fleet.tsx); this tab fills it in.
  useSectionHead({
    sub: `${homes.length} managed home${homes.length === 1 ? "" : "s"} · ${bytes(totalBytes)} provisioned`,
    actions: (
      <>
        <Button variant="ghost" onClick={() => { void res.refresh(); void claimsRes.refresh(); }}>Refresh</Button>
        <Button
          onClick={() => setReclaimOpen(true)}
          disabled={pendingHostIds.length === 0}
          title={
            pendingHostIds.length === 0
              ? pendingHomes.length === 0
                ? "No homes are pending cleanup."
                : "No known host for the homes pending cleanup."
              : undefined
          }
        >
          Reclaim pending
        </Button>
      </>
    ),
    counts: { storage: homes.length },
  });

  return (
    <section className="page">
      <ResourceStates loading={res.loading} error={res.errorMessage} />

      {!res.loading && (
        <>
          <div className="grid g4 mb5">
            <div className="card card-pad">
              <div className="eyebrow">Managed homes</div>
              <div className="kpi-val mt2">{homes.length}</div>
              <div className="kpi-meta">across {hostsWithHomes} host{hostsWithHomes === 1 ? "" : "s"}</div>
            </div>
            <div className="card card-pad">
              <div className="eyebrow">Total size</div>
              <div className="kpi-val mt2">{bytes(totalBytes)}</div>
              {allocatedMb > 0 && (
                <div className="kpi-meta">of {bytesFromMb(allocatedMb)} allocated</div>
              )}
            </div>
            <div className="card card-pad">
              <div className="eyebrow">Active</div>
              <div className="kpi-val mt2">{activeCount}</div>
              <div className="kpi-meta">attached to a user</div>
            </div>
            <div className="card card-pad">
              <div className="eyebrow">Pending cleanup</div>
              <div className="kpi-val mt2">{pendingHomes.length}</div>
              {pendingHomes.length > 0 && (
                <div className="kpi-meta">{bytes(pendingBytes)} reclaimable</div>
              )}
            </div>
          </div>

          <div className="toolbar">
            <div className="search">
              <IconSearch />
              <input
                placeholder="Filter by user or host"
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                aria-label="Filter by user or host"
              />
            </div>
            <select
              className="select"
              aria-label="Filter by provider"
              value={providerFilter}
              onChange={(e) => setProviderFilter(e.target.value)}
            >
              <option value="all">All providers</option>
              {providerOptions.map((p) => (
                <option key={p} value={p}>{providerLabel(p)}</option>
              ))}
            </select>
            <div className="right">
              <span className="hint">
                New homes are created as local directories under each host&rsquo;s storage root.
                Set the root under Fleet &rsaquo; Hosts &rsaquo; Settings.
              </span>
            </div>
          </div>

          <Table
            columns={groupColumns}
            rows={groups}
            rowKey={(g) => g.key}
            empty={
              query || providerFilter !== "all"
                ? "No homes match this filter."
                : "No managed homes yet. Enable “Managed home” on an app to start provisioning."
            }
            renderExpanded={renderExpandedGroup}
            isExpanded={(g) => expandedKeys.has(g.key)}
            onToggleExpand={(g) => toggleExpand(g.key)}
          />
          <div className="card mt5">
            <div className="panel-head">
              <span className="panel-title">Home ownership</span>
              <span className="hint">Claims can remain after a failed launch. Recorded hosts are bookkeeping, not proof of files.</span>
            </div>
            {claims?.unsupported ? (
              <p className="hint storage-pad">Ownership diagnosis is unavailable on this control plane.</p>
            ) : (
              <>
                <ResourceStates loading={claimsRes.loading} error={claimsRes.errorMessage} />
                {!claimsRes.loading && <Table columns={claimColumns} rows={claims?.items ?? []}
                  rowKey={(c) => `${c.user_id}:${c.canonical_app_id}`}
                  empty="No home ownership claims on this page." />}
                <div className="row gap3 storage-pad">
                  <Button variant="ghost" disabled={claimCursors.length === 1}
                    onClick={() => setClaimCursors((current) => current.slice(0, -1))}>Previous</Button>
                  <span className="hint">Page {claimCursors.length}</span>
                  <Button variant="ghost" disabled={!claims?.next_cursor}
                    onClick={() => { if (claims?.next_cursor) setClaimCursors((current) => [...current, claims.next_cursor!]); }}>Next</Button>
                </div>
              </>
            )}
          </div>
        </>
      )}

      <Modal
        open={!!tombstoning}
        onClose={() => { setTombstoning(null); setTombstoneError(null); }}
        title="Delete managed home"
        footer={
          <>
            <Button
              variant="ghost"
              onClick={() => { setTombstoning(null); setTombstoneError(null); }}
              disabled={tombstoneInFlight}
            >
              Cancel
            </Button>
            <Button
              variant="danger"
              onClick={() => void confirmTombstone()}
              disabled={tombstoneInFlight}
            >
              {tombstoneInFlight ? "Deleting…" : "Delete"}
            </Button>
          </>
        }
      >
        {tombstoning && (
          <div className="col gap4">
            <p className="sec">
              Mark this home for deletion. The GC janitor will reap the backing store.
            </p>
            <div className="panel col gap2 storage-pad storage-facts">
              <div className="row gap3">
                <span className="muted" style={{ minWidth: 64 }}>User</span>
                <span className="mono" title={tombstoning.user_id ?? undefined}>
                  {tombstoning.username ?? "No linked user"}
                </span>
              </div>
              <div className="row gap3">
                <span className="muted" style={{ minWidth: 64 }}>App</span>
                <span className="mono" title={tombstoning.app_id ?? undefined}>
                  {tombstoning.app_name ?? "App deleted"}
                </span>
              </div>
              <div className="row gap3">
                <span className="muted" style={{ minWidth: 64 }}>Size</span>
                <span className="mono">
                  {bytes(tombstoning.bytes_used)}
                </span>
              </div>
              {/* Full home id: names are neither unique nor rename-stable, so
                  the operator sees the exact row being destroyed. */}
              <div className="row gap3">
                <span className="muted" style={{ minWidth: 64 }}>Home</span>
                <span className="mono storage-id">
                  {tombstoning.id}
                </span>
              </div>
            </div>
            {tombstoneError && (
              <p className="form-error">
                {tombstoneError}
              </p>
            )}
          </div>
        )}
      </Modal>

      <Modal
        open={!!releasing}
        onClose={() => showRelease(null)}
        title="Release home claim"
        footer={
          <>
            <Button variant="ghost" onClick={() => showRelease(null)} disabled={releaseInFlight}>
              Cancel
            </Button>
            <Button
              variant="danger"
              onClick={() => {
                if (!releasing) return;
                setReleaseError(null);
                void release.run(releasing, releaseNote.trim());
              }}
              disabled={
                releaseInFlight || releaseNote.trim() === "" ||
                (releasing?.pending_home_operation === true && !releaseChecked)
              }
            >
              {releaseInFlight ? "Releasing…" : "Release"}
            </Button>
          </>
        }
      >
        {releasing && (
          <div className="col gap4">
            <p className="sec">
              The host that held this home is gone. Releasing lets {releasing.username ?? "this user"} launch
              {" "}{releasing.app_name ?? "this app"} again with a new home. No files are moved or deleted.
              If the machine comes back with the same storage root, the old home is picked up again.
            </p>
            {releasing.pending_home_operation && (
              <div className="note warn">
                The last session on this home never confirmed that it closed. Release only if that machine is off
                for good, or nothing on it still uses this home. The user starts with a new, empty home, unless the
                app runs on that machine again. If its storage root is on a network share that other hosts use too,
                those hosts reach the same files, and a container left running on it could still write to this home.
                The same goes for that machine itself if it is enrolled again.
                Quasar cannot check this for you: its record of what ran on that machine was removed with the host.
              </div>
            )}
            <label className="col gap2">
              <span className="muted">What did you check? (kept in the activity log)</span>
              <textarea
                className="input"
                aria-label="What did you check"
                rows={3}
                maxLength={500}
                value={releaseNote}
                onChange={(e) => setReleaseNote(e.target.value)}
                disabled={releaseInFlight}
                style={{ width: "100%" }}
              />
            </label>
            {releasing.pending_home_operation && (
              <Checkbox
                checked={releaseChecked}
                onChange={setReleaseChecked}
                disabled={releaseInFlight}
                label="I checked that nothing on that machine still uses this home."
              />
            )}
            {releaseError && (
              <p className="form-error" role="alert">
                {releaseError}
              </p>
            )}
          </div>
        )}
      </Modal>

      <Modal
        open={reclaimOpen}
        onClose={() => setReclaimOpen(false)}
        title="Reclaim pending homes"
        footer={
          <>
            <Button variant="ghost" onClick={() => setReclaimOpen(false)} disabled={reclaiming}>
              Cancel
            </Button>
            <Button variant="danger" onClick={() => void confirmReclaim()} disabled={reclaiming}>
              {reclaiming ? "Queuing…" : "Reclaim"}
            </Button>
          </>
        }
      >
        <p className="sec">
          Runs the cleanup job now on {pendingHostIds.length} host{pendingHostIds.length === 1 ? "" : "s"}.
          Homes tombstoned less than 24 hours ago stay until their grace period ends.
        </p>
      </Modal>
    </section>
  );
}
