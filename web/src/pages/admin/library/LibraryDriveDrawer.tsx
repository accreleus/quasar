// Add drawer for a library drive. Everything it asks for but the name is fixed
// once the drive exists.

import { useState } from "react";
import { createLibraryDrive, type LibraryDrive } from "../../../api/libraryDrives";
import type { Host } from "../../../api/types";
import { useAuth } from "../../../auth/context";
import { Button } from "../../../components/Button";
import { Drawer } from "../../../components/Drawer";
import { SelectField, TextField } from "../../../components/TextField";
import { declareErrorCopy, driveFormErrors, type DriveForm } from "./libraryDrivesDerived";

interface LibraryDriveDrawerProps {
  appId: string;
  hosts: Host[];
  hostsError: string | null;
  onClose: () => void;
  onAdded: (drive: LibraryDrive) => void;
}

const WIDE_DRAWER = 760;

export function LibraryDriveDrawer({ appId, hosts, hostsError, onClose, onAdded }: LibraryDriveDrawerProps) {
  const { token } = useAuth();
  const [form, setForm] = useState<DriveForm>({ name: "", hostId: "", hostPath: "", containerPath: "" });
  const [fieldErrors, setFieldErrors] = useState<Partial<Record<keyof DriveForm, string>>>({});
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  const set = (key: keyof DriveForm, value: string) => {
    setForm((f) => ({ ...f, [key]: value }));
    setFieldErrors((e) => ({ ...e, [key]: undefined }));
  };

  async function submit() {
    if (!token) return;
    setError(null);
    const errs = driveFormErrors(form);
    setFieldErrors(errs);
    if (Object.keys(errs).length > 0) return;

    setSaving(true);
    try {
      onAdded(
        await createLibraryDrive(token, {
          name: form.name.trim(),
          app_id: appId,
          host_id: form.hostId,
          host_path: form.hostPath,
          container_path: form.containerPath,
        }),
      );
    } catch (e: unknown) {
      setError(declareErrorCopy(e));
    } finally {
      setSaving(false);
    }
  }

  const fieldError = (key: keyof DriveForm) =>
    fieldErrors[key] && (
      <p className="apps-field-err" role="alert">
        {fieldErrors[key]}
      </p>
    );

  return (
    <Drawer
      open
      onClose={onClose}
      title="Add library drive"
      width={WIDE_DRAWER}
      footer={
        <>
          <span className="grow" />
          <Button variant="ghost" onClick={onClose}>Cancel</Button>
          <Button variant="primary" onClick={() => void submit()} disabled={saving}>
            {saving ? "Adding…" : "Add drive"}
          </Button>
        </>
      }
    >
      <div className="fsec">
        <div className="fs-label">
          <h4>Drive</h4>
          <p>One directory on one host. Only the name can change later.</p>
        </div>
        <div className="fs-fields">
          <div>
            <TextField
              label="Name"
              id="library-drive-name"
              value={form.name}
              onChange={(e) => set("name", e.target.value)}
              placeholder="Games HDD"
              aria-invalid={!!fieldErrors.name}
            />
            {fieldError("name")}
          </div>
          <div>
            <SelectField
              label="Host"
              id="library-drive-host"
              value={form.hostId}
              onChange={(e) => set("hostId", e.target.value)}
              aria-invalid={!!fieldErrors.hostId}
            >
              <option value="">Choose a host</option>
              {hosts.map((h) => (
                <option key={h.id} value={h.id}>
                  {h.status === "offline" ? `${h.node_name} (offline)` : h.node_name}
                </option>
              ))}
            </SelectField>
            {fieldError("hostId")}
            {hostsError && <p className="form-error" role="alert">{hostsError}</p>}
          </div>
        </div>
      </div>

      <div className="fsec">
        <div className="fs-label">
          <h4>Paths</h4>
          <p>No app or preset may mount the host directory while it is a drive.</p>
        </div>
        <div className="fs-fields">
          <div>
            <TextField
              label="Host directory"
              id="library-drive-host-path"
              mono
              value={form.hostPath}
              onChange={(e) => set("hostPath", e.target.value)}
              placeholder="/mnt/disks/games"
              hint="The directory's real path on the host, not a symlink."
              aria-invalid={!!fieldErrors.hostPath}
            />
            {fieldError("hostPath")}
          </div>
          <div>
            <TextField
              label="Path in the session"
              id="library-drive-container-path"
              mono
              value={form.containerPath}
              onChange={(e) => set("containerPath", e.target.value)}
              placeholder="/mnt/games"
              hint="Where Steam sees the user's folder."
              aria-invalid={!!fieldErrors.containerPath}
            />
            {fieldError("containerPath")}
          </div>
        </div>
      </div>

      {error && <p className="form-error mt4" role="alert">{error}</p>}
    </Drawer>
  );
}
