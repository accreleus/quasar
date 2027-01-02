/**
 * `/admin/fleet/releases` — what this instance is running, what has been
 * published, and why each target can or cannot take it (control-api.md
 * §"Platform releases").
 *
 * Laid out to design_handoff_v3/screens/releases-v3.html: the update banner and
 * the release feed on the left, a rail of fact cards (installed, targets,
 * channel, apply history) on the right. The release body is parsed into rows by
 * lib/platform/releaseNotes.ts rather than dumped as markdown; the per-target
 * table, its manual recipes and its revert controls all survive behind the
 * targets card's "Per-host detail" disclosure.
 *
 * The per-host apply half is #116 (ApplyControls.tsx); fleet apply and revert
 * are #117/#118; developer apply is #360 (DeveloperApply.tsx).
 */

import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import * as adminApi from "../../../api/admin";
import type {
  InstanceSettings,
  Job,
  JobsResponse,
  PlatformApplyAttempt,
  PlatformApplyAttemptsResponse,
  PlatformHostIdentity,
  PlatformRelease,
  PlatformReleaseTarget,
  PlatformReleaseView,
  ReleaseChannel,
  SettingsResponse,
} from "../../../api/types";
import { useAuth } from "../../../auth/context";
import { Bar } from "../../../components/Bar";
import { Button } from "../../../components/Button";
import { Card } from "../../../components/Card";
import { Chip } from "../../../components/Chip";
import { CopyableCommand } from "../../../components/CopyableCommand";
import { Markdown } from "../../../components/Markdown";
import { ResourceStates } from "../../../components/ResourceStates";
import { SegmentedControl } from "../../../components/SegmentedControl";
import { Table, type TableColumn } from "../../../components/Table";
import { TextField } from "../../../components/TextField";
import { IconChevronDown, IconDownload, IconRefresh } from "../../../components/icons";
import { useSectionHead } from "../../../components/shell/sectionHead";
import { relativeTime } from "../../../lib/format/relativeTime";
import { clockTime } from "../../../lib/format/clockTime";
import { ThisMachineBlock } from "./ThisMachine";
import { isOwnedMachine, thisMachine, type MachineReport } from "./machineReport";
import { manualUpdatePath } from "../../../lib/platform/manualUpdate";
import {
  parseReleaseNotes,
  releaseCountsLine,
  type NoteEntry,
} from "../../../lib/platform/releaseNotes";
import { useAdminAction } from "../../../lib/resource/action";
import { useResource } from "../../../lib/resource/react";
import {
  ApplyConfirmModal,
  ApplyHistory,
  AttemptProgress,
  attemptForTarget,
  useHostSessionCounts,
} from "./ApplyControls";
import { DeveloperApplyCard } from "./DeveloperApply";
import { ControlPlaneRestarting, FleetApplyButton, FleetRunPanel, LastRunPanel } from "./FleetApply";
import {
  failedMigration,
  failedMigrationStatus,
  ownedControlPlane,
  refusedDump,
  restoreCardFor,
} from "./migratingUpdate";
import { RefusedBanner, RestoreCard } from "./MigratingUpdateCards";
import { blockingChecks, holdoutText, unknownChecks } from "./preflight";
import {
  FailedAttemptPanel,
  RevertConfirmModal,
  releaseForDigest,
  useRevertStates,
} from "./RevertControls";
import {
  commitsMatch,
  faultText,
  hasUpdate,
  olderEdgeCandidate,
  preflightCheckText,
  prefixed,
  releaseLabel,
  shortCommit,
  stamp,
} from "./releasesCopy";
import "../../../styles/admin/fleet.css";

/** The detection job's id, and what "Check now" runs. Server twin:
 *  internal/platform.DetectJobID. */
const DETECT_JOB_ID = "platform.release_detect";

const CHANNEL_OPTIONS: { value: ReleaseChannel; label: string }[] = [
  { value: "stable", label: "Stable" },
  { value: "beta", label: "Beta" },
  { value: "preview", label: "Preview" },
  { value: "edge", label: "Edge (test builds)" },
];

type ReleaseCheck = NonNullable<InstanceSettings["release_check"]>;
const CHECK_OPTIONS: { value: ReleaseCheck; label: string }[] = [
  { value: "daily", label: "Daily" },
  { value: "weekly", label: "Weekly" },
];
const DAY_SECS = 86400;
/** The setting that owns the detection period (amendment 48); a job locked by
 *  anything else is under an environment override the choice cannot beat. */
const CHECK_OWNER = "instance_settings.release_check";

/** A detection period in words: "every day", "every 6 hours". */
function everyWords(secs: number): string {
  const [n, unit] =
    secs % DAY_SECS === 0
      ? [secs / DAY_SECS, "day"]
      : secs % 3600 === 0
        ? [secs / 3600, "hour"]
        : secs % 60 === 0
          ? [secs / 60, "minute"]
          : [secs, "second"];
  return n === 1 ? `every ${unit}` : `every ${n} ${unit}s`;
}

function when(iso: string | null | undefined): string {
  return iso ? relativeTime(iso) : "—";
}

/** "Mon 02:00 UTC" — the detection job's next scheduled run. */
function nextCheckLabel(iso: string): string | null {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return null;
  const day = new Intl.DateTimeFormat("en-GB", { weekday: "short", timeZone: "UTC" }).format(d);
  const time = new Intl.DateTimeFormat("en-GB", {
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
    timeZone: "UTC",
  }).format(d);
  return `${day} ${time} UTC`;
}

/** The detection job, read from the jobs list because the release view carries
 *  no schedule: it feeds the head's "next check" fragment and the check
 *  choice's effective value. A failed or empty read yields no job and each
 *  caller omits its part rather than inventing a cadence. */
function useDetectJob() {
  const res = useResource<JobsResponse>({
    label: "jobs",
    fetch: ({ token, signal }) => adminApi.listJobs(token, signal),
  });
  return { job: res.data?.items?.find((j) => j.id === DETECT_JOB_ID), refresh: res.refresh };
}

function gh(repo: string, path: string): string | null {
  return repo ? `https://github.com/${repo}/${path}` : null;
}

/** A rail card: an eyebrow label over its facts. */
function RailCard({ title, children }: { title: string; children: ReactNode }) {
  return (
    <Card className="card-pad">
      <div className="eyebrow">{title}</div>
      <div className="mt3">{children}</div>
    </Card>
  );
}

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="rel-fact">
      <span>{label}</span>
      <span>{children}</span>
    </div>
  );
}

export function ReleasesTab() {
  const { token } = useAuth();
  const res = useResource<PlatformReleaseView>({
    label: "platform releases",
    fetch: ({ token: t, signal }) => adminApi.getPlatformReleases(t, signal),
    // Only while something is in flight: an idle Releases page has nothing to
    // animate, and the read is not free.
    pollMs: (view) => (view.active_apply ? 3000 : undefined),
  });
  const view = res.data;
  const { job, refresh: refreshJob } = useDetectJob();
  const nextCheck = job?.enabled && job.next_run_at ? nextCheckLabel(job.next_run_at) : null;
  // Bumped on every apply, so the history reloads without polling it too.
  const [applied, setApplied] = useState(0);
  // The apply history, read once here: the rail lists it, and the banner reads its newest
  // control-plane attempt for a refused dump or a failed migration (#364).
  const history = useResource<PlatformApplyAttemptsResponse>(
    {
      label: "apply history",
      fetch: ({ token: t, signal }) => adminApi.listPlatformAttempts(t, { limit: 50 }, signal),
    },
    [applied],
  );
  // An attempt that settles while the view polls changes the history too.
  const activeKey = (view?.active_apply?.attempts ?? []).map((a) => `${a.id}:${a.state}`).join(",") +
    `|${view?.active_apply?.run?.id ?? ""}`;
  const lastActiveKey = useRef(activeKey);
  const refreshHistory = history.refresh;
  useEffect(() => {
    if (lastActiveKey.current === activeKey) return;
    lastActiveKey.current = activeKey;
    void refreshHistory({ silent: true });
  }, [activeKey, refreshHistory]);
  const attempts = history.data?.attempts ?? [];

  // "Check now" is the jobs run-now action: this page's read never triggers
  // detection (control-api.md).
  const check = useAdminAction(async () => adminApi.runJobNow(token ?? "", DETECT_JOB_ID), {
    success: "Checking for new releases…",
    failure: "Could not start the release check.",
    onSuccess: () => void res.refresh(),
  });

  useSectionHead({
    sub: view
      ? `${view.channel} channel · last checked ${when(view.checked_at)}` +
        (nextCheck ? ` · next check ${nextCheck}` : "")
      : undefined,
    actions: (
      <>
        <Button variant="ghost" onClick={() => void check.run()} disabled={check.pending != null}>
          <IconRefresh /> Check now
        </Button>
        {view && (
          <FleetApplyButton
            view={view}
            onStarted={() => void res.refresh()}
            onRecheck={() => res.refresh()}
          >
            <IconDownload /> Update Quasar
          </FleetApplyButton>
        )}
      </>
    ),
  });

  const run = view?.active_apply?.run ?? null;
  const cpTarget = view?.targets.find((t) => t.kind === "control_plane");
  const cpAttempt = cpTarget ? attemptForTarget(view?.active_apply?.attempts, cpTarget) : undefined;
  // A run's first target restarts the process serving this page, so a load
  // error while the run is active is the update working, not a fault to report.
  const restarting =
    run != null &&
    (cpAttempt?.state === "recreating" ||
      cpAttempt?.state === "pending" ||
      res.errorMessage != null);

  return (
    <>
      <ResourceStates loading={res.loading} error={run ? null : res.errorMessage} />
      {restarting && <ControlPlaneRestarting />}
      {view && (
        <>
          {run ? (
            <Card className="card-pad mb4">
              <div className="eyebrow">Fleet update</div>
              <div className="mt3">
                <FleetRunPanel
                  run={run}
                  targets={view.targets}
                  onChanged={() => void res.refresh()}
                />
              </div>
            </Card>
          ) : (
            <>
              <AttentionBanner view={view} attempts={attempts} />
              <LastRunPanel
                key={applied}
                targets={view.targets}
                onChanged={() => {
                  setApplied((n) => n + 1);
                  void res.refresh();
                }}
              />
            </>
          )}
          <div className="split rel-split">
            <div>
              <ReleaseFeed view={view} />
            </div>
            <div className="rel-rail">
              <InstalledCard view={view} updatedAt={res.updatedAt ?? null} />
              <TargetsCard
                view={view}
                refreshKey={applied}
                onApplied={() => {
                  setApplied((n) => n + 1);
                  void res.refresh();
                }}
              />
              <ChannelCard
                view={view}
                job={job}
                onSaved={() => {
                  void res.refresh();
                  void refreshJob();
                }}
              />
              <NotificationsCard view={view} onSaved={() => void res.refresh()} />
              <RailCard title="Apply history">
                <ApplyHistory
                  loading={history.loading}
                  error={history.errorMessage}
                  attempts={history.data?.attempts}
                  statusFor={(a) => {
                    const failed = failedMigration(a, view);
                    return failed ? failedMigrationStatus(failed) : null;
                  }}
                />
              </RailCard>
              <FaultsCard view={view} />
              <DeveloperApplyCard
                view={view}
                onApplied={() => {
                  setApplied((n) => n + 1);
                  void res.refresh();
                }}
              />
            </div>
          </div>
        </>
      )}
    </>
  );
}

/** What sits above the split: after a failed migrating control-plane update the restore
 *  card, after a refused dump the refusal, and otherwise the update banner (rh06
 *  restore-*.png, update-refused.png). */
function AttentionBanner({
  view,
  attempts,
}: {
  view: PlatformReleaseView;
  attempts: PlatformApplyAttempt[];
}) {
  const restore = restoreCardFor(attempts, view);
  if (restore) return <RestoreCard view={view} failed={restore} />;
  const refused = refusedDump(attempts, view);
  if (refused) return <RefusedBanner view={view} refused={refused} />;
  return <UpdateBanner view={view} />;
}

/** The banner above the split: the version step this instance can take, or the
 *  note that there is none. */
function UpdateBanner({ view }: { view: PlatformReleaseView }) {
  const newest = view.available[0];
  // With nothing listed there is nothing to be up to date WITH; the feed's own
  // empty card is the whole answer.
  if (!newest) return null;
  if (!hasUpdate(view)) {
    if (olderEdgeCandidate(view, newest)) {
      return <p className="note mb4"><strong>Older than installed.</strong> The detected edge build predates this control plane. No control-plane update is available.</p>;
    }
    return (
      <p className="note mb4">
        <strong>Up to date.</strong> {prefixed(releaseLabel(newest))} is the newest release on the{" "}
        {view.channel} channel.
      </p>
    );
  }

  const installed = view.installed.control_plane;
  const from = installed.version || shortCommit(installed.source_commit);
  const behind = view.available.filter((r) => !commitsMatch(installed.source_commit, r.source_commit))
    .length;
  const counts = releaseCountsLine(parseReleaseNotes(newest.notes, view.source_repo ?? "").counts);

  return (
    <Card className="card-pad mb4 rel-update">
      <div className="rel-update-main">
        <div className="eyebrow">Update available</div>
        <div className="rowflex mt3 rel-baseline">
          <span className="rel-version">
            {prefixed(from)} <span className="rel-arrow">→</span> {prefixed(releaseLabel(newest))}
          </span>
          {newest.migrates && <Chip variant="warning">Changes the database</Chip>}
          {newest.prerelease && <Chip variant="warning">Pre-release</Chip>}
        </div>
        <div className="hint mt2">
          Published {stamp(newest.built_at)}
          {counts && ` · ${counts}`} · {behind} release{behind === 1 ? "" : "s"} behind
        </div>
      </div>
      <div className="hint rel-update-why">
        <UpdateWhy view={view} migrates={newest.migrates ?? true} />
      </div>
    </Card>
  );
}

/** Whether any machine of this instance is Quasar-owned: then every update moves that
 *  machine's recovery actor first (ADR 0008). */
function ownedFleet(view: PlatformReleaseView): boolean {
  return (
    isOwnedMachine(view.installed.control_plane) ||
    view.installed.hosts.some((h) => h.install_mode === "owned")
  );
}

/** The banner's account of what the update does to sessions. */
function UpdateWhy({ view, migrates }: { view: PlatformReleaseView; migrates: boolean }) {
  const order =
    "Updating moves the control plane first, then each eligible host in sequence, stopping at the first failure.";
  if (!migrates) {
    return (
      <>
        {order} This release does not change the database, so live sessions keep streaming while
        the control plane restarts. Each host&rsquo;s sessions end when that host is updated.
      </>
    );
  }
  // An owned control plane takes a migration behind a way back (#364): Quasar's own
  // database is dumped first; the operator's own needs their confirmed backup.
  if (ownedControlPlane(view)) {
    const mode = view.installed.control_plane.database_mode;
    const first =
      mode === "owned"
        ? "Quasar dumps its database before the control plane moves"
        : mode === "external"
          ? "Quasar needs your confirmation that you have a current backup of your own database before the control plane moves"
          : "before the control plane moves, Quasar dumps its own database, or needs your confirmation of a backup of yours";
    return (
      <>
        This release changes the database, so it is never applied unattended. The update waits
        for every session to end, and {first}. Each host&rsquo;s sessions end when that host is
        updated.
      </>
    );
  }
  return (
    <>
      {order} This release changes the database, so it is never applied unattended, and the
      update waits for every session to end before the control plane moves.
    </>
  );
}

function ReleaseFeed({ view }: { view: PlatformReleaseView }) {
  const repo = view.source_repo ?? "";
  const installedCommit = view.installed.control_plane.source_commit;
  const releasesUrl = gh(repo, "releases");

  return (
    <>
      {view.available.length === 0 ? (
        view.held_back ? (
          <Card className="card-pad mb4">
            <p className="muted">
              The newest release on the {view.held_back.channel} channel is held back: its schema{" "}
              <span className="mono">{view.held_back.schema_version}</span> is below the installed
              control plane&rsquo;s schema{" "}
              <span className="mono">{view.installed.control_plane.schema_version}</span>, so it is
              not offered.
            </p>
          </Card>
        ) : (
          <Card className="card-pad mb4">
            <p className="muted">
              Nothing newer than this control plane has been detected on the {view.channel} channel.
            </p>
          </Card>
        )
      ) : (
        view.available.map((release, i) => (
          <ReleaseCard
            key={release.id}
            release={release}
            repo={repo}
            latest={i === 0}
            older={olderEdgeCandidate(view, release)}
            installed={commitsMatch(installedCommit, release.source_commit)}
          />
        ))
      )}
      <p className="hint rel-notes-src">
        {view.channel === "preview" ? (
          "Commit lists come from the preview build’s manifest in the image registry. "
        ) : (
          <>
            Notes are sanitised from{" "}
            {releasesUrl ? (
              <a href={releasesUrl} target="_blank" rel="noreferrer noopener">
                GitHub Releases
              </a>
            ) : (
              "GitHub Releases"
            )}
            {repo && ` on ${repo}`}.{" "}
          </>
        )}
        Each machine’s recovery actor applies images by digest, never by tag.
      </p>
    </>
  );
}

function ReleaseCard({
  release,
  repo,
  latest,
  older,
  installed,
}: {
  release: PlatformRelease;
  repo: string;
  latest: boolean;
  older: boolean;
  installed: boolean;
}) {
  // An edge or preview build has no version and no notes: the title IS the
  // commit, and the compare link stands in for the notes (control-api.md
  // §Platform releases, amendment 48).
  const edge = release.channel === "edge" || release.channel === "preview";
  const { entries, counts } = parseReleaseNotes(release.notes, repo);
  const countsLine = releaseCountsLine(counts);
  const newCommits = previewNewCommits(release);
  const commitUrl = gh(repo, `commit/${release.source_commit}`);
  const releaseUrl = release.version ? gh(repo, `releases/tag/v${release.version}`) : null;

  return (
    <Card className="mb4">
      <div className="panel-head rel-card-head">
        <div>
          <div className="rowflex center">
            <span className="rel-card-title">{prefixed(releaseLabel(release))}</span>
            {older ? <Chip variant="neutral">Older than installed</Chip> : latest && <Chip variant="accent">Latest</Chip>}
            {installed && (
              <Chip variant="success" dot>
                Installed
              </Chip>
            )}
            {release.prerelease && <Chip variant="warning">Pre-release</Chip>}
          </div>
          <div className="hint mt2">
            {stamp(release.built_at)}
            {!edge && (
              <>
                {" · "}
                {commitUrl ? (
                  <a className="mono" href={commitUrl} target="_blank" rel="noreferrer noopener">
                    {shortCommit(release.source_commit)}
                  </a>
                ) : (
                  <span className="mono">{shortCommit(release.source_commit)}</span>
                )}
              </>
            )}
            {countsLine && ` · ${countsLine}`} · schema {release.schema_version}
          </div>
        </div>
        <div className="acts">
          {releaseUrl && (
            <a
              className="btn btn-sm btn-ghost"
              href={releaseUrl}
              target="_blank"
              rel="noreferrer noopener"
            >
              View on GitHub
            </a>
          )}
        </div>
      </div>
      {entries.length > 0 ? (
        entries.map((entry, i) => <NoteRow key={`${entry.tag}-${i}`} entry={entry} />)
      ) : !older && newCommits.length > 0 ? (
        <NewCommits commits={newCommits} />
      ) : (
        <div className="card-pad">
          <NoNotes release={release} edge={edge} />
        </div>
      )}
    </Card>
  );
}

/** One changelog bullet: tag, title, issue chips, and the detail behind a
 *  disclosure. */
function NoteRow({ entry }: { entry: NoteEntry }) {
  return (
    <details className="rel-e">
      <summary>
        <span className={`rel-c ${entry.tone}`}>{entry.tag}</span>
        <span className="rel-t">{entry.title}</span>
        {entry.issues.map((issue) =>
          issue.url ? (
            <a
              key={issue.number}
              className="rel-ref"
              href={issue.url}
              target="_blank"
              rel="noreferrer noopener"
              onClick={(e) => e.stopPropagation()}
            >
              #{issue.number}
            </a>
          ) : (
            <span key={issue.number} className="rel-ref muted">
              #{issue.number}
            </span>
          ),
        )}
        <span className="rel-x" aria-hidden="true">
          <IconChevronDown />
        </span>
      </summary>
      {entry.detail && (
        <div className="rel-b">
          <Markdown>{entry.detail}</Markdown>
        </div>
      )}
    </details>
  );
}

/** The commits of a preview offer that the installed build does not run: the
 *  first `new_commit_count` entries of its manifest's list, which the server
 *  counts so a client cannot disagree (control-api.md, amendment 48). */
function previewNewCommits(release: PlatformRelease): { commit: string; subject: string }[] {
  const manifest = release.manifest;
  const commits = manifest && "commits" in manifest ? manifest.commits : undefined;
  return commits?.slice(0, release.new_commit_count ?? 0) ?? [];
}

/** A preview build's commit list: short commit and subject, one line per
 *  landing. The subject is upstream text, rendered as plain text. */
function NewCommits({ commits }: { commits: { commit: string; subject: string }[] }) {
  return (
    <>
      <p className="hint rel-commits-head">
        {commits.length === 1 ? "1 commit" : `${commits.length} commits`} newer than the installed
        build
      </p>
      <ul className="rel-commits">
        {commits.map((c) => (
          <li key={c.commit} className="rel-e">
            <span className="rel-c">{shortCommit(c.commit)}</span>
            <span className="rel-t">{c.subject}</span>
          </li>
        ))}
      </ul>
    </>
  );
}

/** An edge build, or a stable release the workflow published with an empty
 *  body: the compare link stands in for the notes. */
function NoNotes({ release, edge }: { release: PlatformRelease; edge: boolean }) {
  if (release.compare_url) {
    return (
      <p className="muted">
        <a href={release.compare_url} target="_blank" rel="noreferrer noopener">
          {edge ? "Compare with the installed build" : "See the changes"}
        </a>
      </p>
    );
  }
  return (
    <p className="muted">
      {edge ? "A branch build publishes no notes." : "No notes were published with this release."}
    </p>
  );
}

export function InstalledCard({
  view,
  updatedAt,
}: {
  view: PlatformReleaseView;
  updatedAt: number | null;
}) {
  const cp = view.installed.control_plane;
  const hosts = view.installed.hosts;
  // The last report of this machine seen on this page, for when its recovery actor stops
  // answering (the identity then reads null, as for a machine that is not owned).
  const last = useRef<MachineReport | null>(null);
  const at = updatedAt ?? Date.now();
  const machine = thisMachine(cp, last.current, hosts, (t) =>
    clockTime(new Date(t).toISOString(), { seconds: false }),
  );
  useEffect(() => {
    if (isOwnedMachine(cp)) last.current = { identity: cp, at };
  }, [cp, at]);
  const repo = view.source_repo ?? "";
  const commitUrl = gh(repo, `commit/${cp.source_commit}`);
  const onCp = hosts.filter((h) => cp.version && h.agent_version === cp.version).length;
  const agentSpread =
    onCp === hosts.length
      ? `all on ${prefixed(cp.version)}`
      : `${onCp} on ${prefixed(cp.version)} · ${hosts.length - onCp} older`;

  return (
    <RailCard title="Installed">
      <Fact label="Control plane">
        <span className="num">{prefixed(cp.version)}</span>
      </Fact>
      <Fact label="Commit">
        {commitUrl ? (
          <a className="mono" href={commitUrl} target="_blank" rel="noreferrer noopener">
            {shortCommit(cp.source_commit)}
          </a>
        ) : (
          <span className="mono">{shortCommit(cp.source_commit)}</span>
        )}
      </Fact>
      <Fact label="Schema">
        <span className="num">{cp.schema_version}</span>
      </Fact>
      <Fact label="Node agents">
        {hosts.length === 0 ? (
          "none registered"
        ) : (
          <span className="rel-fact-sub">
            {hosts.length} host{hosts.length === 1 ? "" : "s"}
            {cp.version && <div className="hint rel-machine-hint">{agentSpread}</div>}
          </span>
        )}
      </Fact>
      <ThisMachineBlock machine={machine} now={at} />
      {view.last_error && (
        <p className="form-error mt3" role="alert">
          Last release check failed: {view.last_error}
        </p>
      )}
    </RailCard>
  );
}

function ChannelCard({
  view,
  job,
  onSaved,
}: {
  view: PlatformReleaseView;
  job: Job | undefined;
  onSaved: () => void;
}) {
  const { token } = useAuth();
  // A draft, so a half-typed branch is never a save.
  const [draft, setDraft] = useState<string | null>(null);
  const branch = draft ?? view.edge_branch;
  // The stored choice: null follows the channel. The job's interval is what
  // detection actually runs on, so it is what the control shows.
  const stored = useResource<SettingsResponse>({
    label: "release check",
    fetch: ({ token: t, signal }) => adminApi.getSettings(t, signal),
  });
  // Until the read lands (or if it fails) the stored choice is unknown, and
  // the hint claims nothing about it.
  const storedKnown = stored.data != null;
  const picked = stored.data?.settings?.release_check ?? null;
  const labelId = useId();
  const secs = job?.schedule.interval_secs;
  const check: ReleaseCheck | null =
    secs == null ? picked : secs === DAY_SECS ? "daily" : secs === 7 * DAY_SECS ? "weekly" : null;
  const lockedBy = job?.schedule.locked ? job.schedule.locked_by : null;
  const envLocked = lockedBy != null && lockedBy !== CHECK_OWNER;

  const save = useAdminAction(
    async (patch: {
      release_channel?: ReleaseChannel;
      release_edge_branch?: string;
      release_check?: ReleaseCheck | null;
    }) => adminApi.updateSettings(token ?? "", patch),
    {
      success: "Release settings saved.",
      failure: "Could not save the release settings.",
      onSuccess: () => {
        setDraft(null);
        void stored.refresh();
        onSaved();
      },
    },
  );

  return (
    <RailCard title="Channel">
      <div className="rel-channels">
        <SegmentedControl<ReleaseChannel>
          options={CHANNEL_OPTIONS}
          value={view.channel}
          activation="manual"
          aria-label="Release channel"
          disabled={save.pending != null}
          onChange={(value) => void save.run({ release_channel: value })}
        />
      </div>
      <p className="hint mt2">
        Stable follows tagged releases with notes; beta adds the pre-releases among them; preview
        offers every build of develop; edge follows a branch. Switching changes what is listed,
        never what is installed, and never starts a check.
      </p>
      {view.channel === "beta" && (
        <p className="hint mt2">
          Leaving beta never rolls this instance back: it stays on its pre-release until a stable
          release passes it.
        </p>
      )}
      <div className="mt3">
        <div id={labelId} className="label mb3">
          Check for releases
        </div>
        <SegmentedControl<ReleaseCheck>
          options={CHECK_OPTIONS}
          value={check}
          activation="manual"
          aria-labelledby={labelId}
          disabled={save.pending != null || envLocked}
          onChange={(value) => void save.run({ release_check: value })}
        />
        <ResourceStates loading={false} error={stored.errorMessage} />
        {(envLocked || storedKnown) && (
          <p className="hint mt2">
            {envLocked
              ? `${check == null && secs != null ? `Checks ${everyWords(secs)}, set` : "Set"} by ${lockedBy} on this install; this choice is ignored while it is set.`
              : picked
                ? "Your choice. Switching channel does not change it."
                : "Follows the channel: daily on Preview, weekly on the others."}
          </p>
        )}
        {storedKnown && picked && !envLocked && (
          <Button
            variant="ghost"
            className="mt2"
            disabled={save.pending != null}
            onClick={() => void save.run({ release_check: null })}
          >
            Follow the channel
          </Button>
        )}
      </div>
      <div className="mt3" style={{ opacity: view.channel === "edge" ? 1 : 0.6 }}>
        <TextField
          label="Edge branch"
          name="release_edge_branch"
          value={branch}
          mono
          onChange={(e) => setDraft(e.target.value)}
        />
        <Button
          variant="ghost"
          className="mt2"
          disabled={save.pending != null || branch === view.edge_branch || branch === ""}
          onClick={() => void save.run({ release_edge_branch: branch })}
        >
          Save branch
        </Button>
      </div>
    </RailCard>
  );
}

/** Where a release is announced outside the console (#123). No v3 mock covers
 *  this card, so it reuses the rail's existing primitives — RailCard, TextField,
 *  Button, Chip — and adds no styling of its own. */
function NotificationsCard({ view, onSaved }: { view: PlatformReleaseView; onSaved: () => void }) {
  const { token } = useAuth();
  const hook = view.release_webhook ?? null;
  // A draft, so a half-typed URL is never a save.
  const [draft, setDraft] = useState<string | null>(null);
  const [tested, setTested] = useState<string | null>(null);

  const save = useAdminAction(
    async (patch: { release_webhook_url?: string; release_webhook_enabled?: boolean }) =>
      adminApi.updateSettings(token ?? "", patch),
    {
      success: "Notification settings saved.",
      failure: "Could not save the notification settings.",
      onSuccess: () => {
        setDraft(null);
        setTested(null);
        onSaved();
      },
    },
  );

  // A refused delivery comes back 200 with ok:false, so the outcome is read off
  // the body rather than from a rejection.
  const test = useAdminAction(async () => adminApi.testReleaseWebhook(token ?? ""), {
    failure: "Could not send the test notification.",
    onSuccess: (res) => {
      setTested(
        res.delivery.ok
          ? `Delivered (${res.delivery.status_code ?? "2xx"}).`
          : `Not delivered: ${res.delivery.error ?? "the receiver refused it"}`,
      );
      onSaved();
    },
  });

  // A server that does not serve the notification surface renders no card at
  // all, rather than a control that would save nowhere. After the hooks: the
  // early return has to sit below them.
  if (!hook) return null;
  const url = draft ?? hook.url;
  const dirty = url !== hook.url;
  const busy = save.pending != null || test.pending != null;
  const last = hook.last_delivery;

  return (
    <RailCard title="Notifications">
      <TextField
        label="Webhook URL"
        name="release_webhook_url"
        value={url}
        mono
        placeholder="https://hooks.example.com/…"
        onChange={(e) => setDraft(e.target.value)}
      />
      <p className="hint mt2">
        One POST when a release this instance could take appears. Works with Slack, Discord, ntfy
        or your own endpoint. https only, and a private or loopback address is refused.
      </p>
      <div className="mt2 rowflex">
        <Button
          variant="ghost"
          disabled={busy || !dirty}
          onClick={() => void save.run({ release_webhook_url: url })}
        >
          {url === "" ? "Clear" : "Save URL"}
        </Button>
        <Button
          variant="ghost"
          disabled={busy || dirty || hook.url === ""}
          onClick={() => void test.run()}
        >
          Send test
        </Button>
      </div>
      <div className="mt3">
        <Button
          variant="ghost"
          disabled={busy || (hook.url === "" && !hook.enabled)}
          onClick={() => void save.run({ release_webhook_enabled: !hook.enabled })}
        >
          {hook.enabled ? "Turn notifications off" : "Turn notifications on"}
        </Button>
      </div>
      <div className="mt3">
        <Fact label="Status">
          {hook.enabled ? <Chip variant="success" dot>On</Chip> : <Chip variant="neutral">Off</Chip>}
        </Fact>
        <Fact label="Signing">{hook.secret_configured ? "signed" : "unsigned"}</Fact>
        {last && (
          <Fact label="Last sent">
            {last.status === "delivered" ? "delivered " : "failed "}
            {relativeTime(last.attempted_at)}
          </Fact>
        )}
      </div>
      {tested && <p className="hint mt2">{tested}</p>}
      {last?.status === "failed" && last.error && (
        <p className="form-error mt2" role="alert">
          Last notification failed: {last.error}
        </p>
      )}
    </RailCard>
  );
}

/** The manual path for one ineligible target, under the targets table: what
 *  this target is on, what it could be on, and the commands for ITS situation
 *  (lib/platform/manualUpdate.ts, which is where the wording lives). */
function ManualPath({
  target,
  identity,
  release,
}: {
  target: PlatformReleaseTarget;
  identity: PlatformHostIdentity | undefined;
  release: PlatformRelease | undefined;
}) {
  const path = manualUpdatePath({
    reason: target.reason ?? null,
    kind: target.kind,
    installMode: identity?.install_mode ?? null,
    // The Releases view carries no GPU vendor, so the redeploy profile stays
    // the doc's own placeholder rather than a guess.
    release: release ?? null,
  });
  if (!path) return null;

  const name = target.kind === "control_plane" ? "Control plane" : (target.node_name ?? "Host");
  const installed = identity?.source_commit;

  return (
    <div className="note" data-testid={`manual-${target.host_id ?? "control-plane"}`}>
      <div className="rowflex">
        <b>{name}</b>
        <span className="muted">
          {installed ? (
            <>
              on <span className="mono">{shortCommit(installed)}</span>
            </>
          ) : (
            "build unknown"
          )}
          {release && <> · release {releaseLabel(release)}</>}
        </span>
      </div>
      <p className="hint">{path.summary}</p>
      {path.commands.map((c) => (
        <CopyableCommand key={c.label} label={c.label} text={c.command} />
      ))}
    </div>
  );
}

/** A target's readiness for the newest listed release. `up_to_date` is not a
 *  fault: a current instance is ineligible for the release it is already on,
 *  and "not ready" reads as a fault on a healthy fleet. */
function TargetChip({ target, older = false }: { target: PlatformReleaseTarget; older?: boolean }) {
  if (target.eligible) {
    return (
      <Chip variant="success" dot>
        Ready
      </Chip>
    );
  }
  if (target.reason === "up_to_date") return <Chip variant="neutral">{older ? "Older than installed" : "Up to date"}</Chip>;
  if (target.reason === "preflight_blocked") return <Chip variant="danger">Blocked</Chip>;
  return <Chip variant="neutral">Not ready</Chip>;
}

/** The preflight checks a target fails, each with the fix its detail names,
 *  and the ones nobody could evaluate as a warning (amendment 9). Rendered
 *  under the per-host detail; no v3 mock covers it, so it is a plain note. */
function PreflightNote({ target }: { target: PlatformReleaseTarget }) {
  const failing = blockingChecks(target);
  const unknown = unknownChecks(target);
  if (failing.length === 0 && unknown.length === 0) return null;
  const name = target.kind === "control_plane" ? "Control plane" : (target.node_name ?? "Host");
  return (
    <div className="note" data-testid={`preflight-${target.host_id ?? "control-plane"}`}>
      <div className="rowflex">
        <b>{name}</b>
        <span className="muted">
          {failing.length > 0 ? "preflight check failed" : "preflight check not evaluated"}
          {target.preflight?.checked_at && <> · checked {when(target.preflight.checked_at)}</>}
        </span>
      </div>
      <ul className="release-faults">
        {failing.map((c) => (
          <li key={c.id}>
            <Chip variant="danger">{preflightCheckText(c.id)}</Chip> {c.detail}
          </li>
        ))}
        {failing.length === 0 &&
          unknown.map((c) => (
            <li key={c.id}>
              <Chip variant="warning">{preflightCheckText(c.id)}</Chip> {c.detail}
            </li>
          ))}
      </ul>
    </div>
  );
}

function TargetsCard({
  view,
  refreshKey,
  onApplied,
}: {
  view: PlatformReleaseView;
  refreshKey: number;
  onApplied: () => void;
}) {
  const [confirming, setConfirming] = useState<PlatformReleaseTarget | null>(null);
  const [reverting, setReverting] = useState<PlatformReleaseTarget | null>(null);
  const counts = useHostSessionCounts();
  // Derived from the history: a revert restores the digests of the host's last
  // succeeded attempt, and `targets` carries no signal for that.
  const reverts = useRevertStates(refreshKey);
  // Targets are evaluated against the newest listed release and nothing else.
  const newest = view.available[0];
  const attempts = view.active_apply?.attempts;

  const cp = view.targets.find((t) => t.kind === "control_plane");
  const hostTargets = view.targets.filter((t) => t.kind === "host");
  // Done is a host already on the evaluated release; an eligible host is still to update.
  const upToDate = hostTargets.filter((t) => t.reason === "up_to_date").length;
  const notDone = hostTargets.filter((t) => !t.eligible && t.reason !== "up_to_date");
  const holdouts = notDone.slice(0, 3);
  const moreHoldouts = notDone.length - holdouts.length;
  // Offered only the update (amendment 14 below_floor): never a revert.
  const belowFloor = new Set(view.installed.hosts.filter((h) => h.below_floor).map((h) => h.host_id));
  const mustUpdate = hostTargets.filter((t) => t.eligible && t.host_id && belowFloor.has(t.host_id));

  const columns: TableColumn<PlatformReleaseTarget>[] = [
    {
      key: "target",
      header: "Target",
      render: (t) => (t.kind === "control_plane" ? "Control plane" : t.node_name),
    },
    // Three columns, the reason under the state: the rail is 300 px, and a fourth
    // column pushed Revert out of it.
    {
      key: "state",
      header: "State",
      render: (t) => {
        const open = attemptForTarget(attempts, t);
        if (open) return <AttemptProgress attempt={open} />;
        const why = holdoutText(t);
        return (
          <span className="stack">
            <TargetChip target={t} older={t.kind === "control_plane" && olderEdgeCandidate(view, newest)} />
            {why && <span className="hint">{why}</span>}
          </span>
        );
      },
    },
    {
      key: "action",
      header: "",
      render: (t) => {
        // The control plane is #117's, and it is never revertible (ADR 0002).
        // An apply that has been sent cannot be forced or cancelled, so an open
        // attempt offers no second action.
        if (t.kind !== "host" || !t.host_id || attemptForTarget(attempts, t)) return null;
        const back = reverts.get(t.host_id);
        return (
          <span className="stack">
            {t.eligible && newest && (
              <Button variant="ghost" size="sm" onClick={() => setConfirming(t)}>
                Apply
              </Button>
            )}
            {back?.digest && !belowFloor.has(t.host_id) && (
              <Button variant="ghost" size="sm" onClick={() => setReverting(t)}>
                Revert
              </Button>
            )}
          </span>
        );
      },
    },
  ];

  return (
    <RailCard title="Targets">
      <p className="hint">
        {newest
          ? `Evaluated against ${prefixed(releaseLabel(newest))}. `
          : "Nothing is listed to evaluate against. "}
        Control plane goes first; hosts follow in sequence, cordoned during their apply.
        {ownedFleet(view) && " Each machine’s recovery actor is updated before its other services."}
      </p>
      <div className="mt3">
        <Fact label="Control plane">
          {cp ? <TargetChip target={cp} older={olderEdgeCandidate(view, newest)} /> : <span className="muted">—</span>}
        </Fact>
        <Fact label="Node agents">
          <span className="rowflex center">
            <span className="num">
              {upToDate}/{hostTargets.length}
            </span>
            <Bar
              percent={hostTargets.length ? (upToDate / hostTargets.length) * 100 : 0}
              variant={upToDate === hostTargets.length ? "success" : "warning"}
            />
          </span>
        </Fact>
      </div>
      {holdouts.length + mustUpdate.length > 0 && (
        <div className="mt2">
          {mustUpdate.map((t) => (
            <div className="rel-holdout" key={`floor-${t.host_id}`}>
              <span>{t.node_name}</span>
              <span className="hint">must update first · included</span>
            </div>
          ))}
          {holdouts.map((t) => (
            <div className="rel-holdout" key={t.host_id ?? "cp"}>
              <span>{t.node_name}</span>
              <span className="hint">{holdoutText(t)}</span>
            </div>
          ))}
          {moreHoldouts > 0 && <div className="hint">+{moreHoldouts} more not ready</div>}
        </div>
      )}

      <details className="rel-detail mt3">
        <summary>Per-host detail</summary>
        <Table
          columns={columns}
          rows={view.targets}
          rowKey={(t) => t.host_id ?? "control-plane"}
          empty="No targets."
        />
        {view.targets.map((t) => (
          <PreflightNote key={`preflight-${t.host_id ?? "control-plane"}`} target={t} />
        ))}
        {view.targets.map((t) => (
          <ManualPath
            key={t.host_id ?? "control-plane"}
            target={t}
            identity={view.installed.hosts.find((h) => h.host_id === t.host_id)}
            release={view.available[0]}
          />
        ))}
        {view.targets.map((t) => {
          const back = t.host_id ? reverts.get(t.host_id) : undefined;
          if (!back?.failed) return null;
          return (
            <FailedAttemptPanel
              key={`failed-${t.host_id}`}
              attempt={back.failed}
              state={back}
              onRevert={back.digest ? () => setReverting(t) : undefined}
            />
          );
        })}
      </details>

      {reverting?.host_id && reverts.get(reverting.host_id) && (
        <RevertConfirmModal
          hostId={reverting.host_id}
          nodeName={reverting.node_name ?? "this host"}
          state={reverts.get(reverting.host_id)!}
          release={releaseForDigest(view.available, reverts.get(reverting.host_id)?.digest ?? "")}
          liveSessions={counts ? (counts.get(reverting.host_id) ?? 0) : null}
          onClose={() => setReverting(null)}
          onReverted={onApplied}
        />
      )}
      {confirming && newest && (
        <ApplyConfirmModal
          release={newest}
          target={confirming}
          liveSessions={counts ? (counts.get(confirming.host_id ?? "") ?? 0) : null}
          onClose={() => setConfirming(null)}
          onApplied={onApplied}
        />
      )}
    </RailCard>
  );
}

function FaultsCard({ view }: { view: PlatformReleaseView }) {
  if (view.faults.length === 0) return null;
  return (
    <RailCard title="Needs attention">
      <ul className="release-faults">
        {view.faults.map((fault, i) => (
          <li key={`${fault.kind}-${fault.host_id ?? "instance"}-${i}`}>
            <Chip variant="warning">{faultText(fault.kind)}</Chip>{" "}
            {fault.node_name && <b>{fault.node_name}: </b>}
            {fault.detail}
          </li>
        ))}
      </ul>
    </RailCard>
  );
}
