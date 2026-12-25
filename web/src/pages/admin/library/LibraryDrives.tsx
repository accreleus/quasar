// Library ▸ Sources ▸ Library drives: host directories an admin offers to chosen
// users as a further place to install games. semantics: control-api.md §Library drives

import { useState } from "react";
import * as adminApi from "../../../api/admin";
import { ApiError } from "../../../api/client";
import type {
  AdminApp,
  Host,
  LibraryDrive,
  LibraryDriveList,
  LibraryDrivePatch,
  RetiredLibraryDrive,
} from "../../../api/types";
import { ActionsMenu, type ActionsMenuEntry } from "../../../components/ActionsMenu";
import { Button } from "../../../components/Button";
import { Chip } from "../../../components/Chip";
import { IconPlus } from "../../../components/icons";
import { ResourceStates } from "../../../components/ResourceStates";
import { Table, type TableColumn } from "../../../components/Table";
import { useAdminAction } from "../../../lib/resource/action";
import { useResource } from "../../../lib/resource/react";
import { LibraryDriveDrawer } from "./LibraryDriveDrawer";
import {
  AssignDriveModal,
  FoldersModal,
  HostSetupModal,
  ReleaseDriveModal,
  RenameDriveModal,
  RetireDriveModal,
} from "./LibraryDriveModals";
import { assignedText, hostIssue, refusalOf } from "./libraryDrivesDerived";

type Row = { retired: false; drive: LibraryDrive } | { retired: true; drive: RetiredLibraryDrive };

type Dialog =
  | { kind: "add" }
  | { kind: "setup" | "assign" | "rename" | "retire"; drive: LibraryDrive }
  | { kind: "folders"; drive: LibraryDrive | RetiredLibraryDrive }
  | { kind: "release"; drive: RetiredLibraryDrive };

export function LibraryDrives({ steamApps }: { steamApps: AdminApp[] }) {
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const close = () => setDialog(null);

  const drives = useResource<LibraryDriveList>({
    label: "library drives",
    fetch: (ctx) => adminApi.listLibraryDrives(ctx.token, ctx.signal),
  });
  const hosts = useResource<Host[]>({
    label: "hosts",
    initialData: [],
    fetch: (ctx) => adminApi.listAllHosts(ctx.token, ctx.signal),
  });

  const reload = () => {
    void drives.refresh();
    void hosts.refresh();
  };
  const closeAndReload = () => {
    close();
    reload();
  };
  /** Another admin got there first: the open dialog is about a drive that is gone. */
  const onFailure = (e: unknown) => {
    if (e instanceof ApiError && e.status === 404) closeAndReload();
  };

  const change = useAdminAction(
    (drive: LibraryDrive, patch: LibraryDrivePatch) =>
      drives.mutate((ctx) => adminApi.updateLibraryDrive(ctx.token, drive.id, patch)),
    {
      success: (saved, _drive, patch) => {
        if (patch.enabled === undefined) return `Renamed to "${saved.name}"`;
        return patch.enabled
          ? `"${saved.name}" turned on`
          : { title: `"${saved.name}" turned off`, body: "New sessions start without it. Running ones keep it." };
      },
      failure: (e, drive) => ({ title: `"${drive.name}" was not changed`, body: refusalOf(e, "change").text }),
      onSuccess: closeAndReload,
      onFailure,
    },
  );

  const retire = useAdminAction(
    (drive: LibraryDrive) => drives.mutate((ctx) => adminApi.retireLibraryDrive(ctx.token, drive.id)),
    {
      success: (_r, drive) => ({
        title: `"${drive.name}" retired`,
        body: "Its directory stays reserved until you release it.",
      }),
      failure: (e, drive) => ({ title: `"${drive.name}" was not retired`, body: refusalOf(e, "change").text }),
      onSuccess: closeAndReload,
      onFailure,
    },
  );

  const release = useAdminAction(
    (drive: RetiredLibraryDrive) =>
      drives.mutate((ctx) => adminApi.releaseLibraryDrive(ctx.token, drive.id)),
    {
      success: (_r, drive) => `${drive.host_path} released`,
      failure: (e) => ({ title: "The directory was not released", body: refusalOf(e, "release").text }),
      onSuccess: closeAndReload,
      onFailure,
    },
  );

  function actionsFor(row: Row): ActionsMenuEntry[] {
    const folders = {
      key: "folders",
      label: "Show folders",
      onClick: () => setDialog({ kind: "folders", drive: row.drive }),
    };
    if (row.retired) {
      const { drive } = row;
      return [
        folders,
        { key: "sep", separator: true },
        {
          key: "release",
          label: "Release directory",
          variant: "danger",
          onClick: () => setDialog({ kind: "release", drive }),
        },
      ];
    }
    const { drive } = row;
    return [
      { key: "assign", label: "Assign users", onClick: () => setDialog({ kind: "assign", drive }) },
      folders,
      { key: "setup", label: "Host commands", onClick: () => setDialog({ kind: "setup", drive }) },
      { key: "rename", label: "Rename", onClick: () => setDialog({ kind: "rename", drive }) },
      {
        key: "enabled",
        label: drive.enabled ? "Turn off" : "Turn on",
        disabled: change.pending != null,
        onClick: () => void change.run(drive, { enabled: !drive.enabled }),
      },
      { key: "sep", separator: true },
      {
        key: "retire",
        label: "Retire drive",
        variant: "danger",
        onClick: () => setDialog({ kind: "retire", drive }),
      },
    ];
  }

  const items = drives.data?.items ?? [];
  const retired = drives.data?.retired ?? [];
  const rows: Row[] = [
    ...items.map((drive): Row => ({ retired: false, drive })),
    ...retired.map((drive): Row => ({ retired: true, drive })),
  ];

  const statusOf = new Map((hosts.data ?? []).map((h) => [h.id, h.status]));
  // A retired drive carries no `supported`; another drive of its host may.
  const supportedOf = new Map(items.map((d) => [d.host_id, d.supported]));
  const issueOf = (hostId: string) => hostIssue(supportedOf.get(hostId), statusOf.get(hostId));
  const blockedHosts = [
    ...new Set(
      items.filter((d) => !d.supported && statusOf.get(d.host_id) === "online").map((d) => d.host_node_name),
    ),
  ];

  const columns: TableColumn<Row>[] = [
    {
      key: "name",
      header: "Drive",
      render: (row) => (
        <div className="stack">
          <span className="primary">{row.drive.name}</span>
          {!row.retired && <span className="sub">{row.drive.app_name}</span>}
        </div>
      ),
    },
    {
      key: "host",
      header: "Host",
      render: ({ drive }) => {
        const issue = issueOf(drive.host_id);
        return (
          <div className="stack">
            <span>{drive.host_node_name}</span>
            {issue && <span className={`sub ${issue.tone}`}>{issue.text}</span>}
          </div>
        );
      },
    },
    {
      key: "path",
      header: "Directory",
      render: (row) => (
        <div className="stack">
          <span className="mono">{row.drive.host_path}</span>
          {!row.retired && (
            <span className="sub">
              <span className="mono">{row.drive.container_path}</span> in the session
            </span>
          )}
        </div>
      ),
    },
    {
      key: "assigned",
      header: "Assigned to",
      render: (row) => (row.retired ? "—" : assignedText(row.drive.subjects)),
    },
    {
      key: "state",
      header: "State",
      render: (row) =>
        row.retired ? (
          <Chip>Retired</Chip>
        ) : row.drive.enabled ? (
          <Chip variant="success">On</Chip>
        ) : (
          <Chip>Off</Chip>
        ),
    },
    {
      key: "menu",
      header: <span className="sr-only">Actions</span>,
      align: "right",
      render: (row) => <ActionsMenu label={`Actions for ${row.drive.name}`} items={actionsFor(row)} />,
    },
  ];

  return (
    <>
      <div className="eyebrow lib-sources-head">Library drives</div>
      <div className="card mb6">
        <div className="panel-head">
          <div className="hint">
            {steamApps.length > 0
              ? "A second disk for Steam games. Each user you assign gets their own folder on it, beside their home. Games installed there show in Steam but get no tile in Quasar yet."
              : "To add a drive, first set Library provider to Steam on your Steam app."}
          </div>
          <div className="acts">
            <Button size="sm" disabled={steamApps.length === 0} onClick={() => setDialog({ kind: "add" })}>
              <IconPlus /> Add drive
            </Button>
          </div>
        </div>
        {(drives.loading || drives.errorMessage || rows.length === 0) && (
          <div className="card-pad">
            <ResourceStates
              loading={drives.loading}
              error={drives.errorMessage}
              isEmpty={rows.length === 0}
              empty="No library drives yet."
            />
          </div>
        )}
        {(blockedHosts.length > 0 || retired.length > 0) && (
          <div className="card-pad col gap3">
            {blockedHosts.length > 0 && (
              <div className="note warn">
                <div>
                  <b>No new sessions start on {blockedHosts.join(", ")}, for anyone.</b> A drive&rsquo;s directory
                  is reserved there and the host&rsquo;s agent does not support library drives. Update the agent, or
                  retire the drive and release its directory. Turning the drive off does not help.
                </div>
              </div>
            )}
            {retired.length > 0 && (
              <div className="note">
                <div>
                  A retired drive&rsquo;s directory stays reserved until you release it. Until then, no app or new
                  drive can use it, and its host takes new sessions only while its agent supports library drives.
                </div>
              </div>
            )}
          </div>
        )}
        {rows.length > 0 && <Table<Row> columns={columns} rows={rows} rowKey={(row) => row.drive.id} />}
      </div>

      {dialog?.kind === "add" && (
        <LibraryDriveDrawer
          apps={steamApps}
          hosts={hosts.data ?? []}
          hostsError={hosts.errorMessage}
          onClose={close}
          onAdded={(drive) => {
            setDialog({ kind: "setup", drive });
            reload();
          }}
        />
      )}
      {dialog?.kind === "setup" && (
        <HostSetupModal
          drive={dialog.drive}
          onAssign={() => setDialog({ kind: "assign", drive: dialog.drive })}
          onClose={close}
        />
      )}
      {dialog?.kind === "assign" && (
        <AssignDriveModal drive={dialog.drive} onClose={close} onSaved={closeAndReload} />
      )}
      {dialog?.kind === "rename" && (
        <RenameDriveModal
          drive={dialog.drive}
          pending={change.pending != null}
          onConfirm={(name) => void change.run(dialog.drive, { name })}
          onClose={close}
        />
      )}
      {dialog?.kind === "folders" && <FoldersModal drive={dialog.drive} onClose={close} />}
      {dialog?.kind === "retire" && (
        <RetireDriveModal
          drive={dialog.drive}
          pending={retire.pending != null}
          onConfirm={() => void retire.run(dialog.drive)}
          onClose={close}
        />
      )}
      {dialog?.kind === "release" && (
        <ReleaseDriveModal
          drive={dialog.drive}
          pending={release.pending != null}
          onConfirm={() => void release.run(dialog.drive)}
          onClose={close}
        />
      )}
    </>
  );
}
