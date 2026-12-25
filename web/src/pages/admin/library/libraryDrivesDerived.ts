// Pure derivations for the Library drives section: state, field checks and the
// copy for each refusal.

import { ApiError } from "../../../api/client";
import type { LibraryDrive, LibraryDriveSubject } from "../../../api/libraryDrives";
import type { Host } from "../../../api/types";
import type { ChipVariant } from "../../../components/Chip";

export interface DriveState {
  label: string;
  variant: ChipVariant;
  /** What the state means for a launch, when that is not plain from the label. */
  detail?: string;
}

/** `supported: false` covers a disconnected host too, so the host's own status
 *  decides which of the two to name; unknown names both. */
export function driveState(drive: LibraryDrive, hostStatus: Host["status"] | undefined): DriveState {
  if (!drive.enabled) return { label: "Disabled", variant: "neutral" };
  if (drive.supported) return { label: "Enabled", variant: "success" };
  if (hostStatus === "offline") return { label: "Host offline", variant: "warning" };
  if (hostStatus === "online") {
    return {
      label: "Not supported",
      variant: "danger",
      detail: "Update this host's agent. Launches with this drive fail until then.",
    };
  }
  return {
    label: "Unavailable",
    variant: "warning",
    detail: "The host is not connected, or its agent does not support library drives.",
  };
}

export function assignedText(subjects: LibraryDriveSubject[]): string {
  if (subjects.some((s) => s.subject_type === "all")) return "Everyone";
  if (subjects.length === 0) return "Nobody yet";
  if (subjects.length > 3) return `${subjects.length} users`;
  return subjects.map((s) => s.subject_username).join(", ");
}

// The two path patterns are openapi.yaml's LibraryDriveHostPath and
// LibraryDriveContainerPath, copied so a typo is caught beside its field. The
// server and the agent both check again.
const HOST_PATH =
  /^(?!\/(proc|sys|dev|boot|etc|root|run|var\/run|var\/lib\/(docker|containerd|containers|kubelet|rancher)|lib\/modules|usr\/lib\/modules)(\/|$))(?!\/var$)(?![\s\S]*\/\.{1,2}(\/|$))(\/[^/\x00-\x1F\x7F:,\\]+)+$/;
const CONTAINER_PATH =
  /^(?!\/(proc|sys|dev|run|tmp|etc|usr|bin|sbin|lib|lib32|lib64|libx32|boot|root|var|host-usr|opt\/quasar)(\/|$))(?!\/opt$)(?![\s\S]*\/\.{1,2}(\/|$))(\/[A-Za-z0-9._-]+)+$/;
const MAX_NAME = 64;

export interface DriveForm {
  name: string;
  hostId: string;
  hostPath: string;
  containerPath: string;
}

export function driveFormErrors(form: DriveForm): Partial<Record<keyof DriveForm, string>> {
  const errs: Partial<Record<keyof DriveForm, string>> = {};
  const name = form.name.trim();
  if (!name) errs.name = "Name is required";
  else if ([...name].length > MAX_NAME) errs.name = `Use at most ${MAX_NAME} characters`;
  if (!form.hostId) errs.hostId = "Choose a host";
  if (!HOST_PATH.test(form.hostPath)) {
    errs.hostPath =
      "Enter a full path such as /mnt/disks/games: no trailing slash, no colon, comma or backslash, and not a system directory";
  }
  if (!CONTAINER_PATH.test(form.containerPath)) {
    errs.containerPath =
      "Enter a full path such as /mnt/games: letters, digits, dot, dash and underscore only, and not a system directory";
  }
  return errs;
}

function messageOf(e: unknown): string {
  return e instanceof ApiError ? e.message.replace(/\.?$/, ".") : "Could not reach the control plane.";
}

/** `conflict` carries every refusal of a declare, and only its message says
 *  which one, so the copy quotes it. */
export function declareErrorCopy(e: unknown): string {
  if (e instanceof ApiError) {
    if (e.code === "conflict") {
      return `Not added: ${messageOf(e)} If a session on this host still uses the directory, stop it and try again.`;
    }
    if (e.code === "not_found") return "Not added: the host or the Steam app no longer exists.";
  }
  return `Not added: ${messageOf(e)}`;
}

export function releaseErrorCopy(e: unknown): { title: string; body: string } {
  const title = "The directory was not released";
  if (e instanceof ApiError && e.code === "conflict") {
    return {
      title,
      body: `${messageOf(e)} A session that used the drive may still be shutting down. Try again when it has stopped.`,
    };
  }
  return { title, body: messageOf(e) };
}

/** Single-quoted for a POSIX shell: a drive's path may hold spaces, `$` or quotes. */
export function markerCommand(hostPath: string): string {
  return `sudo touch '${`${hostPath}/.quasar-library-drive`.replace(/'/g, `'\\''`)}'`;
}
