// Add drawer for a library drive. The app, the host and both paths are final once the drive exists.

import { useEffect, useRef, useState } from "react";
import { createLibraryDrive } from "../../../api/admin";
import type { AdminApp, Host, LibraryDrive } from "../../../api/types";
import { useAuth } from "../../../auth/context";
import { Button } from "../../../components/Button";
import { Drawer } from "../../../components/Drawer";
import { SelectField, TextField } from "../../../components/TextField";
import { useToast } from "../../../components/Toast";
import { LibraryDriveAliases } from "./LibraryDriveAliases";
import {
  driveFormErrors,
  parseAliases,
  refusalOf,
  type DriveField,
  type DriveFieldErrors,
  type DriveForm,
} from "./libraryDrivesDerived";

interface LibraryDriveDrawerProps {
  /** The Steam provider apps, never empty: Add is disabled without one. */
  apps: AdminApp[];
  hosts: Host[];
  hostsError: string | null;
  onClose: () => void;
  onAdded: (drive: LibraryDrive) => void;
}

export function LibraryDriveDrawer({ apps, hosts, hostsError, onClose, onAdded }: LibraryDriveDrawerProps) {
  const { token } = useAuth();
  const { addToast } = useToast();
  const [form, setForm] = useState<DriveForm>({
    name: "",
    appId: apps[0]?.id ?? "",
    hostId: "",
    hostPath: "",
    containerPath: "",
    aliases: "",
  });
  const [confirmed, setConfirmed] = useState(false);
  const [fieldErrors, setFieldErrors] = useState<DriveFieldErrors>({});
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  // Closed before the answer came: the refusal has no field left to show it.
  const openRef = useRef(true);
  useEffect(() => {
    openRef.current = true;
    return () => {
      openRef.current = false;
    };
  }, []);

  const set = (key: DriveField, value: string) => {
    setForm((f) => ({ ...f, [key]: value }));
    setFieldErrors((e) => ({ ...e, [key]: undefined }));
  };

  const aliases = parseAliases(form.aliases);

  async function submit() {
    if (!token) return;
    setError(null);
    const errs = driveFormErrors(form, confirmed);
    setFieldErrors(errs);
    if (Object.keys(errs).length > 0) return;

    setSaving(true);
    try {
      onAdded(
        await createLibraryDrive(token, {
          name: form.name.trim(),
          app_id: form.appId,
          host_id: form.hostId,
          host_path: form.hostPath,
          aliases,
          container_path: form.containerPath,
          enabled: true,
        }),
      );
    } catch (e: unknown) {
      const refusal = refusalOf(e, "add", aliases);
      if (!openRef.current) addToast({ variant: "danger", title: refusal.text });
      else if (refusal.field) setFieldErrors({ [refusal.field]: refusal.text });
      else setError(refusal.text);
    } finally {
      setSaving(false);
    }
  }

  const fieldError = (key: DriveField) =>
    fieldErrors[key] && (
      <p className="apps-field-err" id={`library-drive-${key}-error`} role="alert">
        {fieldErrors[key]}
      </p>
    );
  const invalid = (key: DriveField) => ({
    "aria-invalid": !!fieldErrors[key],
    "aria-describedby": fieldErrors[key] ? `library-drive-${key}-error` : undefined,
  });

  return (
    <Drawer
      open
      onClose={onClose}
      title="Add library drive"
      width="min(760px, 94vw)"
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
          <h4>Before you add it</h4>
          <p>All of this must be true on the host. You get the commands once the drive is added.</p>
        </div>
        <div className="fs-fields">
          <ul className="sec t-sm m0">
            <li>The disk is mounted and the directory exists on it.</li>
            <li>
              For the host&rsquo;s first drive: no session runs there or is still shutting down, a
              parked one included. Quasar cannot check every mount of a session that is already running.
            </li>
            <li>The directory belongs to the user Steam runs as, and nobody else can write to it.</li>
            <li>
              It holds a marker file named <code className="mono">.quasar-library-drive</code>, so Quasar can tell a
              mounted disk from an empty mount point.
            </li>
            <li>
              The host lists it in <code className="mono">QUASAR_APP_MOUNT_ALLOW</code> with{" "}
              <code className="mono">:rw</code>.
            </li>
          </ul>
          <div className="note warn">
            <div>
              <b>The host&rsquo;s agent must support library drives.</b> If it does not, no new sessions start on that
              host, for anyone, until you update the agent, or retire the drive and release its directory.
            </div>
          </div>
        </div>
      </div>

      <div className="fsec">
        <div className="fs-label">
          <h4>Drive</h4>
          <p>One directory on one host.</p>
        </div>
        <div className="fs-fields">
          <div>
            <TextField
              label="Name"
              id="library-drive-name"
              value={form.name}
              onChange={(e) => set("name", e.target.value)}
              placeholder="Games HDD"
              {...invalid("name")}
            />
            {fieldError("name")}
          </div>
          {apps.length > 1 && (
            <SelectField
              label="Steam app"
              id="library-drive-app"
              value={form.appId}
              onChange={(e) => set("appId", e.target.value)}
            >
              {apps.map((a) => (
                <option key={a.id} value={a.id}>{a.name}</option>
              ))}
            </SelectField>
          )}
          <div>
            <SelectField
              label="Host"
              id="library-drive-host"
              value={form.hostId}
              onChange={(e) => set("hostId", e.target.value)}
              {...invalid("hostId")}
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
          <p>
            <strong>You cannot change the host, the directory or the path in the session later.</strong> The name and
            the aliases can change. No app or preset can mount the directory or an alias while it is a drive.
          </p>
          <p>
            <strong>List every alias.</strong> An app that mounts a path you left out gives everyone who uses that app
            every user&rsquo;s folder.
          </p>
        </div>
        <div className="fs-fields">
          <div>
            <TextField
              label="Directory on the host"
              id="library-drive-host-path"
              mono
              value={form.hostPath}
              onChange={(e) => set("hostPath", e.target.value)}
              placeholder="/mnt/disks/games"
              hint="Its real path, not a symlink."
              {...invalid("hostPath")}
            />
            {fieldError("hostPath")}
          </div>
          <LibraryDriveAliases
            id="library-drive-aliases"
            hostPath={form.hostPath}
            value={form.aliases}
            onChange={(value) => {
              set("aliases", value);
              setConfirmed(false);
            }}
            added={aliases}
            confirmed={confirmed}
            onConfirm={setConfirmed}
            error={fieldErrors.aliases}
          />
          <div>
            <TextField
              label="Path in the session"
              id="library-drive-container-path"
              mono
              value={form.containerPath}
              onChange={(e) => set("containerPath", e.target.value)}
              placeholder="/mnt/games"
              hint="Where Steam sees the user's folder."
              {...invalid("containerPath")}
            />
            {fieldError("containerPath")}
          </div>
        </div>
      </div>

      {error && <p className="form-error mt4" role="alert">{error}</p>}
    </Drawer>
  );
}
