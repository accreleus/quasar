// Library ▸ Sources ▸ Library drives: host directories an admin offers to chosen
// users as a further place to install games. Admin-gated by the server on every
// route (control-api.md §Library drives).

import { useState } from "react";
import * as adminApi from "../../../api/admin";
import { ApiError } from "../../../api/client";
import * as drivesApi from "../../../api/libraryDrives";
import type { LibraryDrive, LibraryDriveList, RetiredLibraryDrive } from "../../../api/libraryDrives";
import type { AdminApp, Host } from "../../../api/types";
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
  DeleteDriveModal,
  HostSetupModal,
  ReleaseDriveModal,
} from "./LibraryDriveModals";
import { assignedText, driveState, releaseErrorCopy } from "./libraryDrivesDerived";

type Row = { kind: "drive"; drive: LibraryDrive } | { kind: "retired"; drive: RetiredLibraryDrive };

type Dialog =
  | { kind: "add" }
  | { kind: "setup" | "assign" | "delete"; drive: LibraryDrive }
  | { kind: "release"; drive: RetiredLibraryDrive };

const isGone = (e: unknown) => e instanceof ApiError && e.status === 404;

export function LibraryDrives({ steamApp }: { steamApp: AdminApp | null }) {
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const close = () => setDialog(null);

  const drives = useResource<LibraryDriveList>({
    label: "library drives",
    fetch: (ctx) => drivesApi.listLibraryDrives(ctx.token, ctx.signal),
  });
  const hosts = useResource<Host[]>({
    label: "hosts",
    initialData: [],
    fetch: (ctx) => adminApi.listAllHosts(ctx.token, ctx.signal),
  });
  const hostStatus = new Map((hosts.data ?? []).map((h) => [h.id, h.status]));

  const reload = () => void drives.refresh();
  /** Another admin got there first: the open dialog is about a row that is gone. */
  const closeIfGone = (e: unknown) => {
    if (!isGone(e)) return;
    close();
    reload();
  };

  const setEnabled = useAdminAction(
    (drive: LibraryDrive, enabled: boolean) =>
      drives.mutate((ctx) => drivesApi.updateLibraryDrive(ctx.token, drive.id, { enabled })),
    {
      success: (_r, drive, enabled) =>
        enabled ? `"${drive.name}" enabled` : `"${drive.name}" disabled. New sessions start without it.`,
      failure: "Could not change the drive",
      onSuccess: reload,
      onFailure: closeIfGone,
    },
  );

  const del = useAdminAction(
    (drive: LibraryDrive) => drives.mutate((ctx) => drivesApi.deleteLibraryDrive(ctx.token, drive.id)),
    {
      success: (_r, drive) => `"${drive.name}" deleted. Its directory stays reserved until you release it.`,
      failure: "Could not delete the drive",
      onSuccess: () => {
        close();
        reload();
      },
      onFailure: closeIfGone,
    },
  );

  const release = useAdminAction(
    (drive: RetiredLibraryDrive) =>
      drives.mutate((ctx) => drivesApi.releaseLibraryDrive(ctx.token, drive.id)),
    {
      success: (_r, drive) => `${drive.host_path} released`,
      failure: releaseErrorCopy,
      onSuccess: () => {
        close();
        reload();
      },
      onFailure: closeIfGone,
    },
  );

  function actionsFor(row: Row): ActionsMenuEntry[] {
    if (row.kind === "retired") {
      const { drive } = row;
      return [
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
      { key: "setup", label: "Host setup", onClick: () => setDialog({ kind: "setup", drive }) },
      {
        key: "enabled",
        label: drive.enabled ? "Disable drive" : "Enable drive",
        disabled: setEnabled.pending != null,
        onClick: () => void setEnabled.run(drive, !drive.enabled),
      },
      { key: "sep", separator: true },
      {
        key: "delete",
        label: "Delete drive",
        variant: "danger",
        onClick: () => setDialog({ kind: "delete", drive }),
      },
    ];
  }

  const columns: TableColumn<Row>[] = [
    { key: "name", header: "Drive", render: ({ drive }) => <span className="primary">{drive.name}</span> },
    { key: "host", header: "Host", render: ({ drive }) => drive.host_node_name },
    {
      key: "path",
      header: "Directory",
      render: (row) => (
        <div className="stack">
          <span className="mono">{row.drive.host_path}</span>
          {row.kind === "drive" && <span className="sub">{row.drive.container_path} in the session</span>}
        </div>
      ),
    },
    {
      key: "assigned",
      header: "Assigned to",
      render: (row) => (row.kind === "drive" ? assignedText(row.drive.subjects) : "—"),
    },
    {
      key: "state",
      header: "State",
      render: (row) => {
        const state =
          row.kind === "drive"
            ? driveState(row.drive, hostStatus.get(row.drive.host_id))
            : ({ label: "Deleted", variant: "neutral", detail: "The directory is still reserved." } as const);
        return (
          <>
            <Chip variant={state.variant}>{state.label}</Chip>
            {state.detail && <div className="sub mt1">{state.detail}</div>}
          </>
        );
      },
    },
    {
      key: "menu",
      header: <span className="sr-only">Actions</span>,
      align: "right",
      render: (row) => <ActionsMenu label={`Actions for ${row.drive.name}`} items={actionsFor(row)} />,
    },
  ];

  const rows: Row[] = [
    ...(drives.data?.items ?? []).map((drive): Row => ({ kind: "drive", drive })),
    ...(drives.data?.retired ?? []).map((drive): Row => ({ kind: "retired", drive })),
  ];

  return (
    <>
      <div className="eyebrow lib-sources-head">Library drives</div>
      <div className="card mb6">
        <div className="panel-head">
          <div className="hint">
            {steamApp
              ? "A second disk for Steam games. Each assigned user gets their own folder on it, beside their home. Games there show in Steam, but get no tile in Quasar yet."
              : "To add a drive, first set Library provider to Steam on your Steam app."}
          </div>
          <div className="acts">
            <Button size="sm" disabled={!steamApp} onClick={() => setDialog({ kind: "add" })}>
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
        {rows.length > 0 && (
          <Table<Row> columns={columns} rows={rows} rowKey={(row) => row.drive.id} />
        )}
      </div>

      {dialog?.kind === "add" && steamApp && (
        <LibraryDriveDrawer
          appId={steamApp.id}
          hosts={hosts.data ?? []}
          hostsError={hosts.errorMessage}
          onClose={close}
          onAdded={(drive) => {
            setDialog({ kind: "setup", drive });
            reload();
          }}
        />
      )}
      {dialog?.kind === "setup" && <HostSetupModal drive={dialog.drive} onClose={close} />}
      {dialog?.kind === "assign" && (
        <AssignDriveModal
          drive={dialog.drive}
          onClose={close}
          onSaved={() => {
            close();
            reload();
          }}
        />
      )}
      {dialog?.kind === "delete" && (
        <DeleteDriveModal
          drive={dialog.drive}
          pending={del.pending != null}
          onConfirm={() => void del.run(dialog.drive)}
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
