// The Library drives section's dialogs.

import { useState } from "react";
import * as adminApi from "../../../api/admin";
import type {
  AdminUser,
  AdminUsersResponse,
  LibraryDrive,
  LibraryDriveFolder,
  RetiredLibraryDrive,
} from "../../../api/types";
import { useAuth } from "../../../auth/context";
import { Button } from "../../../components/Button";
import { CopyableCommand } from "../../../components/CopyableCommand";
import { Modal } from "../../../components/Modal";
import { ResourceStates } from "../../../components/ResourceStates";
import { SegmentedControl } from "../../../components/SegmentedControl";
import { SelectField, TextField } from "../../../components/TextField";
import { useAdminAction } from "../../../lib/resource/action";
import { rethrowPartialData, useResource } from "../../../lib/resource/react";
import { driveNameError, hostCommands, refusalOf } from "./libraryDrivesDerived";
import "../../../styles/admin/editor.css";

const WIDE_MODAL = 640;

interface HostSetupModalProps {
  drive: LibraryDrive;
  onAssign: () => void;
  onClose: () => void;
}

export function HostSetupModal({ drive, onAssign, onClose }: HostSetupModalProps) {
  const commands = hostCommands(drive.host_path);
  return (
    <Modal
      open
      onClose={onClose}
      title="Set up the host"
      maxWidth={WIDE_MODAL}
      footer={
        <>
          <Button variant="ghost" onClick={onClose}>Close</Button>
          <Button onClick={onAssign}>Assign users</Button>
        </>
      }
    >
      <p className="sec">
        Do this once on <strong>{drive.host_node_name}</strong>, with the disk mounted. Until it is done, Steam does not
        start there for the users who have <strong>{drive.name}</strong>.
      </p>
      <div className="mt4">
        <CopyableCommand
          label="1. Give the directory to the user Steam runs as, and stop others writing to it. That user is 1000:1000 unless you set QUASAR_APP_PUID and QUASAR_APP_PGID on the host, or PUID and PGID on the Steam app."
          text={commands.owner}
        />
      </div>
      <div className="mt4">
        <CopyableCommand label="2. Create the marker file." text={commands.marker} />
      </div>
      <div className="mt4">
        <CopyableCommand label="3. See which directories the host allows today. It prints nothing if there are none." text={commands.showAllowed} />
      </div>
      <div className="mt4">
        <CopyableCommand
          label="4. Allow this directory. The command replaces the whole list, so first add the entries from step 3 to it, separated by commas."
          text={commands.allow}
        />
      </div>
      <div className="note warn mt4">
        <div>
          <b>Step 4 restarts the host&rsquo;s agent, which ends the sessions on that host.</b> On a Compose install, set{" "}
          <code className="mono">QUASAR_APP_MOUNT_ALLOW</code> in <code className="mono">deploy/.env</code> instead.
        </div>
      </div>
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
      return adminApi.setLibraryDriveAssignments(token, drive.id, [
        ...(everyone ? [{ subject_type: "all" as const }] : []),
        ...chosen.map((c) => ({ subject_type: "user" as const, subject_id: c.id })),
      ]);
    },
    {
      success: {
        title: `Assignments of "${drive.name}" saved`,
        body: "They apply from each user's next launch.",
      },
      failure: (e) => ({ title: "The assignments were not saved", body: refusalOf(e, "assign").text }),
      onSuccess: onSaved,
    },
  );
  const busy = save.pending != null;

  return (
    <Modal
      open
      onClose={onClose}
      title="Assign users"
      maxWidth={WIDE_MODAL}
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
        Who gets a folder on <strong>{drive.name}</strong>. A user you remove keeps their files, and gets the same
        folder back if you add them again.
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

interface RenameDriveModalProps {
  drive: LibraryDrive;
  pending: boolean;
  onConfirm: (name: string) => void;
  onClose: () => void;
}

export function RenameDriveModal({ drive, pending, onConfirm, onClose }: RenameDriveModalProps) {
  const [name, setName] = useState(drive.name);
  const trimmed = name.trim();
  const error = driveNameError(trimmed);
  return (
    <Modal
      open
      onClose={onClose}
      title="Rename library drive"
      footer={
        <>
          <Button variant="ghost" onClick={onClose}>Cancel</Button>
          <Button variant="primary" disabled={pending || !!error || trimmed === drive.name} onClick={() => onConfirm(trimmed)}>
            {pending ? "Saving…" : "Save"}
          </Button>
        </>
      }
    >
      <TextField
        label="Name"
        id="library-drive-rename"
        value={name}
        onChange={(e) => setName(e.target.value)}
        aria-invalid={!!error}
        aria-describedby={error ? "library-drive-rename-error" : undefined}
      />
      {error && <p className="apps-field-err" id="library-drive-rename-error" role="alert">{error}</p>}
      <p className="hint mt3">The host and the paths cannot change. For other paths, add another drive.</p>
    </Modal>
  );
}

function DriveFolders({ driveId }: { driveId: string }) {
  const folders = useResource<LibraryDriveFolder[]>(
    {
      label: "the drive's folders",
      fetch: async (ctx) => (await adminApi.listLibraryDriveFolders(ctx.token, driveId, ctx.signal)).items,
    },
    [driveId],
  );
  return (
    <>
      <ResourceStates
        loading={folders.loading}
        error={folders.errorMessage}
        isEmpty={folders.data?.length === 0}
        empty="No folders yet. A user's folder is made at their first launch with the drive."
      />
      <div className="ae-list">
        {(folders.data ?? []).map((f) => (
          <div key={f.folder} className="ae-item">
            <div>
              <div className="ae-item-t">{f.username ?? "Deleted user"}</div>
              <div className="ae-item-m">
                <span className="mono">{f.folder}</span>
                {f.detached_at && " · no longer used, and may not exist on the host"}
              </div>
            </div>
          </div>
        ))}
      </div>
    </>
  );
}

export function FoldersModal({
  drive,
  onClose,
}: {
  drive: LibraryDrive | RetiredLibraryDrive;
  onClose: () => void;
}) {
  return (
    <Modal
      open
      onClose={onClose}
      title="Folders"
      maxWidth={WIDE_MODAL}
      footer={<Button variant="ghost" onClick={onClose}>Close</Button>}
    >
      <p className="sec mb4">
        Whose folder is whose in <span className="mono">{drive.host_path}</span> on{" "}
        <strong>{drive.host_node_name}</strong>. Folder names are random, and only this list says whose each one is.
      </p>
      <DriveFolders driveId={drive.id} />
    </Modal>
  );
}

interface ConfirmProps<T> {
  drive: T;
  pending: boolean;
  onConfirm: () => void;
  onClose: () => void;
}

export function RetireDriveModal({ drive, pending, onConfirm, onClose }: ConfirmProps<LibraryDrive>) {
  return (
    <Modal
      open
      onClose={onClose}
      title="Retire library drive"
      footer={
        <>
          <Button variant="ghost" onClick={onClose}>Cancel</Button>
          <Button variant="danger" disabled={pending} onClick={onConfirm}>
            {pending ? "Retiring…" : "Retire drive"}
          </Button>
        </>
      }
    >
      <p className="sec">
        New sessions start without <strong>{drive.name}</strong>, and its assignments are removed. This cannot be
        undone. Running sessions keep the drive until they end. No file on the host is touched.
      </p>
      <p className="muted mt3 t-sm">
        <span className="mono">{drive.host_path}</span> stays reserved, so no app or new drive can use it, until you
        release it from this list.
      </p>
    </Modal>
  );
}

/** Lists the folders first: a release forgets whose each is, and nothing else says. */
export function ReleaseDriveModal({ drive, pending, onConfirm, onClose }: ConfirmProps<RetiredLibraryDrive>) {
  return (
    <Modal
      open
      onClose={onClose}
      title="Release directory"
      maxWidth={WIDE_MODAL}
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
        Quasar forgets <span className="mono">{drive.host_path}</span> on <strong>{drive.host_node_name}</strong>. Apps
        and new drives can use the directory again. No file on the host is touched: what is there is yours to keep, move
        or delete.
      </p>
      <div className="note warn mt4 mb4">
        <div>
          <b>Quasar also forgets whose folder is whose.</b> Copy this list first if you need it. This cannot be undone.
        </div>
      </div>
      <DriveFolders driveId={drive.id} />
    </Modal>
  );
}
