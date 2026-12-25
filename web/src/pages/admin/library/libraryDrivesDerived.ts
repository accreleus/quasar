// Pure derivations for the Library drives section: a host's state, the field
// checks, the copy for each refusal, and the commands to run on the host.

import { ApiError } from "../../../api/client";
import type { Host, LibraryDrive } from "../../../api/types";

export interface HostIssue {
  text: string;
  tone: "tone-warning" | "tone-danger";
}

/** `supported: false` covers a host that is not connected too, so the host's own
 *  status decides which of the two to name; any other status names both. */
export function hostIssue(supported: boolean | undefined, status: Host["status"] | undefined): HostIssue | null {
  if (supported !== false) return null;
  if (status === "offline") return { text: "offline", tone: "tone-warning" };
  if (status === "online") return { text: "agent does not support drives", tone: "tone-danger" };
  return { text: "not connected, or its agent does not support drives", tone: "tone-warning" };
}

export function assignedText(subjects: LibraryDrive["subjects"]): string {
  if (subjects.some((s) => s.subject_type === "all")) return "Everyone";
  if (subjects.length === 0) return "Nobody yet";
  if (subjects.length > 3) return `${subjects.length} users`;
  return subjects.map((s) => s.subject_username).join(", ");
}

// openapi.yaml's LibraryDriveHostPath and LibraryDriveContainerPath patterns, copied so a typo is
// caught beside its field. The server and the agent both check again.
const HOST_PATH =
  /^(?!\/(proc|sys|dev|boot|etc|root|run|var\/run|var\/lib\/(docker|containerd|containers|kubelet|rancher)|lib\/modules|usr\/lib\/modules)(\/|$))(?!\/var$)(?![\s\S]*\/\.{1,2}(\/|$))(\/[^/\x00-\x1F\x7F:,\\]+)+$/;
const CONTAINER_PATH =
  /^(?!\/(proc|sys|dev|run|tmp|etc|usr|bin|sbin|lib|lib32|lib64|libx32|boot|root|var|host-usr|opt\/quasar)(\/|$))(?!\/opt$)(?![\s\S]*\/\.{1,2}(\/|$))(\/[A-Za-z0-9._-]+)+$/;
const MAX_NAME = 64;

export interface DriveForm {
  name: string;
  appId: string;
  hostId: string;
  hostPath: string;
  containerPath: string;
}

export type DriveField = keyof DriveForm;
export type DriveFieldErrors = Partial<Record<DriveField, string>>;

/** Takes the trimmed name: the server refuses outer white space rather than trimming it. */
export function driveNameError(name: string): string | undefined {
  if (!name) return "Enter a name";
  if ([...name].length > MAX_NAME) return `Use at most ${MAX_NAME} characters`;
  return undefined;
}

export function driveFormErrors(form: DriveForm): DriveFieldErrors {
  const errs: DriveFieldErrors = {};
  const nameError = driveNameError(form.name.trim());
  if (nameError) errs.name = nameError;
  if (!form.hostId) errs.hostId = "Choose a host";
  if (!HOST_PATH.test(form.hostPath)) {
    errs.hostPath =
      "Enter a full path such as /mnt/disks/games: no slash at the end, no colon, comma or backslash, and not a system directory";
  } else if (/\s$/.test(form.hostPath)) {
    // The agent trims each QUASAR_APP_MOUNT_ALLOW entry, so it could never allow this path.
    errs.hostPath = "The path ends with a space. Remove it, or rename the directory";
  }
  if (!CONTAINER_PATH.test(form.containerPath)) {
    errs.containerPath =
      "Enter a full path such as /mnt/games: letters, digits, dot, dash and underscore only, and not a system directory";
  }
  return errs;
}

export interface Refusal {
  text: string;
  /** The form field the refusal is about; none when it is about the drive as a whole. */
  field?: DriveField;
}

// The `reason` words of a 409 (control-api.md §Library drives, "Admin routes"). A word missing
// here falls back to the server's message, so a newer server's refusal still says something.
const WRITE_REFUSALS = new Map<string, Refusal>([
  ["name_taken", { field: "name", text: "This app already has a drive with this name on this host. Choose another name." }],
  [
    "container_path_taken",
    { field: "containerPath", text: "Another drive on this host already uses this path in the session, or one inside or around it. Choose another path." },
  ],
  [
    "container_path_collides",
    { field: "containerPath", text: "In the session, this path overlaps the Steam home or a mount of the Steam app or its runtime preset. One of the two has to be somewhere else." },
  ],
  [
    "overlaps_root",
    { field: "hostPath", text: "This directory is, contains or is inside another drive's directory on this host. A retired drive counts until you release it." },
  ],
  [
    "overlaps_mount",
    { field: "hostPath", text: "An app or a runtime preset already mounts this directory, or one inside or around it. Remove that mount first, or choose another directory." },
  ],
  [
    "overlaps_home",
    { field: "hostPath", text: "Users' homes are stored in this directory, or in one inside or around it. Choose another directory." },
  ],
  ["in_use", { field: "hostPath", text: "A session on this host may still be using this directory." }],
  ["too_many_roots", { text: "This host already has 64 drive directories, retired ones included. Release a retired one first." }],
  ["too_many_enabled", { text: "This app already has 4 drives turned on for this host. Turn one off first." }],
]);

const RELEASE_REFUSALS = new Map<string, Refusal>([
  ["in_use", { text: "A session that used this drive may still be running or shutting down." }],
  ["not_retired", { text: "This drive is not retired. Retire it first, then release its directory." }],
]);

export type DriveWrite = "add" | "change" | "assign" | "release";

const NOT_FOUND: Record<DriveWrite, string> = {
  add: "The host or the Steam app no longer exists.",
  change: "This drive no longer exists. Another admin may have retired it.",
  assign: "The drive or one of these users no longer exists. Close this and open it again.",
  release: "This directory was already released.",
};

const withStop = (message: string) => message.trim().replace(/\.?$/, ".");
const sentence = (message: string) => withStop(message.charAt(0).toUpperCase() + message.slice(1));

export function refusalOf(e: unknown, write: DriveWrite): Refusal {
  if (!(e instanceof ApiError)) {
    return { text: "The control plane did not answer. Reload the page to see whether the change was made." };
  }
  const known = e.reason ? (write === "release" ? RELEASE_REFUSALS : WRITE_REFUSALS).get(e.reason) : undefined;
  if (known) {
    // Only the message says whether waiting clears it.
    return e.reason === "in_use" ? { ...known, text: `${known.text} ${sentence(e.message)}` } : known;
  }
  if (e.status === 404) return { text: NOT_FOUND[write] };
  if (e.code === "validation_failed") {
    return { text: `The control plane did not accept this: ${withStop(e.message)}` };
  }
  return { text: sentence(e.message) };
}

/** One word for a POSIX shell. A drive's path may hold spaces, `$` and quotes. */
function shellQuote(word: string): string {
  return `'${word.replace(/'/g, `'\\''`)}'`;
}

/** What the host's operator runs before a session can use the drive (agent-api.md, `library_drives`). */
export function hostCommands(hostPath: string) {
  const dir = shellQuote(hostPath);
  return {
    owner: `sudo chown 1000:1000 ${dir} && sudo chmod go-w ${dir}`,
    marker: `sudo touch ${shellQuote(`${hostPath}/.quasar-library-drive`)}`,
    showAllowed: "docker exec quasar-node-agent printenv QUASAR_APP_MOUNT_ALLOW",
    allow: `docker exec -it quasar-recovery quasar-recovery reconfigure --yes ${shellQuote(`QUASAR_APP_MOUNT_ALLOW=${hostPath}:rw`)}`,
  };
}
