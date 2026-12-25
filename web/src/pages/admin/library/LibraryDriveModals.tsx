// The Library drives section's dialogs: host setup, assignment, delete, release.

import { useState } from "react";
import * as adminApi from "../../../api/admin";
import { ApiError } from "../../../api/client";
import {
  listLibraryDriveFolders,
  setLibraryDriveAssignments,
  type LibraryDrive,
  type LibraryDriveFolder,
  type RetiredLibraryDrive,
} from "../../../api/libraryDrives";
import type { AdminUser, AdminUsersResponse } from "../../../api/types";
import { useAuth } from "../../../auth/context";
import { Button } from "../../../components/Button";
import { CopyableCommand } from "../../../components/CopyableCommand";
import { Modal } from "../../../components/Modal";
import { ResourceStates } from "../../../components/ResourceStates";
import { SegmentedControl } from "../../../components/SegmentedControl";
import { SelectField } from "../../../components/TextField";
import { useAdminAction } from "../../../lib/resource/action";
import { rethrowPartialData, useResource } from "../../../lib/resource/react";
import { markerCommand } from "./libraryDrivesDerived";
import "../../../styles/admin/editor.css";

/** What only the host's operator can do. Until it is done, every launch that
 *  carries the drive fails (agent-api.md, `library_drives`). */
export function HostSetupModal({ drive, onClose }: { drive: LibraryDrive; onClose: () => void }) {
  return (
    <Modal
      open
      onClose={onClose}
      title="Host setup"
      maxWidth={560}
      footer={<Button variant="ghost" onClick={onClose}>Close</Button>}
    >
      <p className="sec">
        Do this once on <strong>{drive.host_node_name}</strong>. Until it is done, Steam does not start for
        users of <strong>{drive.name}</strong>.
      </p>
      <p className="hint mt4">
        The directory must belong to the user Steam runs as, and nobody else may write to it.
      </p>
      <CopyableCommand
        label="With the disk mounted, create the marker file that tells Quasar the disk is there"
        text={markerCommand(drive.host_path)}
      />
      <CopyableCommand
        label="Add this entry to QUASAR_APP_MOUNT_ALLOW on the host, and keep the entries it already has"
        text={`${drive.host_path}:rw`}
      />
    </Modal>
  );
}

interface AssignDriveModalProps {
  drive: LibraryDrive;
  onClose: () => void;
  onSaved: () => void;
}

export function AssignDriveModal({ drive, onClose, onSaved }: AssignDriveModalProps) {
  const { token } = useAuth();
  const [everyone, setEveryone] = useState(drive.subjects.some((s) => s.subject_type === "all"));
  // Kept, and sent, under Everyone too: the PUT replaces the whole set, so
  // dropping them here would unassign them without the admin asking.
  const [chosen, setChosen] = useState(
    drive.subjects.flatMap((s) =>
      s.subject_type === "user" ? [{ id: s.subject_id, username: s.subject_username }] : [],
    ),
  );
  const [picked, setPicked] = useState("");

  const users = useResource<AdminUser[]>({
    label: "users",
    initialData: [],
    fetch: async (ctx) => {
      try {
        return (await adminApi.listUsers(ctx.token, undefined, ctx.signal)).items;
      } catch (err) {
        rethrowPartialData<AdminUsersResponse, AdminUser[]>(err, (r) => r.items);
      }
    },
  });
  const pickable = (users.data ?? []).filter((u) => !chosen.some((c) => c.id === u.id));

  const save = useAdminAction(
    async () => {
      if (!token) throw new Error("not signed in");
      await setLibraryDriveAssignments(token, drive.id, [
        ...(everyone ? [{ subject_type: "all" as const }] : []),
        ...chosen.map((c) => ({ subject_type: "user" as const, subject_id: c.id })),
      ]);
    },
    {
      success: `"${drive.name}" assignments saved. They apply from each user's next launch.`,
      failure: (e) => ({
        title: "Could not save the assignments",
        body:
          e instanceof ApiError && e.status === 404
            ? "The drive or one of these users no longer exists. Close this and open it again."
            : e instanceof ApiError
              ? e.message
              : undefined,
      }),
      onSuccess: onSaved,
    },
  );
  const busy = save.pending != null;

  return (
    <Modal
      open
      onClose={onClose}
      title="Assign users"
      maxWidth={560}
      footer={
        <>
          <Button variant="ghost" onClick={onClose}>Cancel</Button>
          <Button variant="primary" disabled={busy} onClick={() => void save.run()}>
            {busy ? "Saving…" : "Save"}
          </Button>
        </>
      }
    >
      <p className="sec mb4">
        Who gets a folder on <strong>{drive.name}</strong>. A user you remove keeps their files, and gets the
        same folder back if you add them again.
      </p>
      <SegmentedControl
        aria-label="Assigned to"
        value={everyone ? "everyone" : "specific"}
        onChange={(v) => setEveryone(v === "everyone")}
        disabled={busy}
        options={[
          { value: "everyone", label: "Everyone" },
          { value: "specific", label: "Specific users" },
        ]}
      />
      <div className="field mt4">
        <span className="label">Specific users</span>
        {everyone && (
          <span className="hint">
            Everyone already has this drive. These matter only if you switch back to specific users.
          </span>
        )}
        <div className="ae-list">
          {chosen.length === 0 ? (
            <span className="hint">No users chosen.</span>
          ) : (
            chosen.map((c) => (
              <div key={c.id} className="ae-item">
                <div className="ae-item-t">{c.username}</div>
                <Button
                  variant="ghost"
                  size="sm"
                  aria-label={`Remove ${c.username}`}
                  disabled={busy}
                  onClick={() => setChosen((all) => all.filter((x) => x.id !== c.id))}
                >
                  Remove
                </Button>
              </div>
            ))
          )}
        </div>
      </div>
      <ResourceStates loading={users.loading} error={users.errorMessage} />
      <div className="rowflex ae-add-user mt4">
        <div className="grow">
          <SelectField
            label="Add a user"
            id="library-drive-user"
            value={picked}
            onChange={(e) => setPicked(e.target.value)}
            disabled={busy || pickable.length === 0}
          >
            <option value="">Choose a user</option>
            {pickable.map((u) => (
              <option key={u.id} value={u.id}>{u.username}</option>
            ))}
          </SelectField>
        </div>
        <Button
          disabled={busy || !picked}
          onClick={() => {
            const user = pickable.find((u) => u.id === picked);
            if (user) setChosen((all) => [...all, { id: user.id, username: user.username }]);
            setPicked("");
          }}
        >
          Add user
        </Button>
      </div>
    </Modal>
  );
}

interface ConfirmProps<T> {
  drive: T;
  pending: boolean;
  onConfirm: () => void;
  onClose: () => void;
}

export function DeleteDriveModal({ drive, pending, onConfirm, onClose }: ConfirmProps<LibraryDrive>) {
  return (
    <Modal
      open
      onClose={onClose}
      title="Delete library drive"
      footer={
        <>
          <Button variant="ghost" onClick={onClose}>Cancel</Button>
          <Button variant="danger" disabled={pending} onClick={onConfirm}>
            {pending ? "Deleting…" : "Delete drive"}
          </Button>
        </>
      }
    >
      <p className="sec">
        New sessions start without <strong>{drive.name}</strong>, and its assignments are removed. This cannot
        be undone. Running sessions keep it until they end, and no file on the host is touched.
      </p>
      <p className="muted mt3 t-sm">
        <span className="mono">{drive.host_path}</span> stays reserved, so nothing else can mount it, until you
        release it from this list.
      </p>
    </Modal>
  );
}

/** Lists the folders first: a release forgets whose each is, and nothing else
 *  pairs a folder's random name with a user. */
export function ReleaseDriveModal({ drive, pending, onConfirm, onClose }: ConfirmProps<RetiredLibraryDrive>) {
  const folders = useResource<LibraryDriveFolder[]>(
    {
      label: "the drive's folders",
      fetch: async (ctx) => (await listLibraryDriveFolders(ctx.token, drive.id, ctx.signal)).items,
    },
    [drive.id],
  );

  return (
    <Modal
      open
      onClose={onClose}
      title="Release directory"
      maxWidth={560}
      footer={
        <>
          <Button variant="ghost" onClick={onClose}>Cancel</Button>
          <Button variant="danger" disabled={pending} onClick={onConfirm}>
            {pending ? "Releasing…" : "Release directory"}
          </Button>
        </>
      }
    >
      <p className="sec">
        Quasar forgets <span className="mono">{drive.host_path}</span> on{" "}
        <strong>{drive.host_node_name}</strong>. Apps may mount it again, and the files on it are yours to keep
        or delete.
      </p>
      <div className="note warn mt4">
        <div>
          <b>Quasar also forgets whose folder is whose.</b> Copy this list first if you need it. This cannot be
          undone.
        </div>
      </div>
      <div className="mt4">
        <ResourceStates
          loading={folders.loading}
          error={folders.errorMessage}
          isEmpty={folders.data?.length === 0}
          empty="No folders were made on this drive."
        />
        <div className="ae-list">
          {(folders.data ?? []).map((f) => (
            <div key={f.folder} className="ae-item">
              <div>
                <div className="ae-item-t">{f.username ?? "Deleted user"}</div>
                <div className="ae-item-m mono">
                  {f.folder}
                  {f.detached_at && " · may not exist on the host"}
                </div>
              </div>
            </div>
          ))}
        </div>
      </div>
    </Modal>
  );
}
