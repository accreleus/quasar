// The Library drives section: each action, each state of a host, and each refusal
// the contract names (control-api.md §Library drives).

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import * as adminApi from "../../../api/admin";
import { ApiError } from "../../../api/client";
import type { AdminApp, AdminUser, Host, LibraryDrive, RetiredLibraryDrive } from "../../../api/types";
import { ToastProvider } from "../../../components/Toast";
import { LibraryDrives } from "./LibraryDrives";
import { driveFormErrors, hostCommands, refusalOf, type DriveWrite } from "./libraryDrivesDerived";

vi.mock("../../../auth/context", () => ({ useAuth: () => ({ token: "tok" }) }));
vi.mock("../../../api/admin");

const api = vi.mocked(adminApi);

const steam = (id: string, name: string) =>
  ({ id, name, library_provider: "steam", parent_app_id: null }) as unknown as AdminApp;
const STEAM = steam("steam", "Steam");

function drive(over: Partial<LibraryDrive> = {}): LibraryDrive {
  return {
    id: "d1",
    name: "Games HDD",
    app_id: "steam",
    app_name: "Steam",
    host_id: "h1",
    host_node_name: "gpu-host-01",
    host_path: "/mnt/disks/games",
    container_path: "/mnt/games",
    enabled: true,
    supported: true,
    subjects: [],
    created_at: "2026-12-25T00:00:00Z",
    updated_at: "2026-12-25T00:00:00Z",
    ...over,
  };
}

const RETIRED: RetiredLibraryDrive = {
  id: "r1",
  name: "Old HDD",
  host_id: "h1",
  host_node_name: "gpu-host-01",
  host_path: "/mnt/disks/old",
  retired_at: "2026-12-25T00:00:00Z",
};

const ALICE = { subject_type: "user", subject_id: "u1", subject_username: "alice" } as const;
const EVERYONE = { subject_type: "all", subject_id: null, subject_username: null } as const;

const host = (over: Partial<Host> = {}) =>
  ({ id: "h1", node_name: "gpu-host-01", status: "online", ...over }) as unknown as Host;
const user = (id: string, username: string) => ({ id, username }) as unknown as AdminUser;
const conflict = (reason: string, message = "server text") =>
  new ApiError(409, "conflict", message, undefined, undefined, undefined, reason);

function list(items: LibraryDrive[] = [], retired: RetiredLibraryDrive[] = []) {
  api.listLibraryDrives.mockResolvedValue({ items, retired });
}

function renderSection(steamApps: AdminApp[] = [STEAM]) {
  return render(
    <ToastProvider>
      <LibraryDrives steamApps={steamApps} />
    </ToastProvider>,
  );
}

const rowOf = async (text: string) => (await screen.findByText(text)).closest("tr")!;

async function openMenuItem(driveName: string, item: string) {
  fireEvent.click(await screen.findByRole("button", { name: `Actions for ${driveName}` }));
  fireEvent.click(screen.getByRole("menuitem", { name: item }));
}

/** A confirm button repeats its dialog's title, so it is looked up inside the dialog. */
function press(name: string) {
  fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name }));
}

beforeEach(() => {
  vi.resetAllMocks();
  list();
  api.listAllHosts.mockResolvedValue([host()]);
  api.listUsers.mockResolvedValue({ items: [user("u1", "alice"), user("u2", "bob")], next_cursor: null });
});

describe("list", () => {
  it("shows a drive's host, both paths, who has it, and whether it is on, off or retired", async () => {
    list(
      [drive({ subjects: [ALICE] }), drive({ id: "d2", name: "Shared SSD", enabled: false, subjects: [EVERYONE] })],
      [RETIRED],
    );
    renderSection();

    const first = await rowOf("Games HDD");
    expect(first).toHaveTextContent("gpu-host-01");
    expect(first).toHaveTextContent("/mnt/disks/games");
    expect(first).toHaveTextContent("/mnt/games in the session");
    expect(first).toHaveTextContent("alice");
    expect(within(first).getByText("On")).toBeInTheDocument();
    const second = await rowOf("Shared SSD");
    expect(second).toHaveTextContent("Everyone");
    expect(within(second).getByText("Off")).toBeInTheDocument();
    const third = await rowOf("Old HDD");
    expect(third).toHaveTextContent("/mnt/disks/old");
    expect(within(third).getByText("Retired")).toBeInTheDocument();
    expect(screen.getByText(/stays reserved until you release it/)).toBeInTheDocument();
  });

  it("shows the empty state and no table", async () => {
    renderSection();
    expect(await screen.findByText("No library drives yet.")).toBeInTheDocument();
    expect(screen.queryByRole("table")).toBeNull();
  });

  it("shows a load error instead of the empty state", async () => {
    api.listLibraryDrives.mockRejectedValue(new ApiError(500, "internal", "library drive request failed"));
    renderSection();
    expect(await screen.findByRole("alert")).toHaveTextContent("library drive request failed");
    expect(screen.queryByText("No library drives yet.")).toBeNull();
  });

  it("offers no Add while no app is a Steam provider", async () => {
    renderSection([]);
    expect(await screen.findByText(/first set Library provider to Steam/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add drive" })).toBeDisabled();
  });
});

describe("a host that does not support drives", () => {
  it("says so on the drive, and that nobody can start a session there", async () => {
    list([drive({ supported: false }), drive({ id: "d2", name: "Cold HDD", supported: false, enabled: false })]);
    renderSection();
    await waitFor(async () =>
      expect(within(await rowOf("Games HDD")).getByText("agent does not support drives")).toBeInTheDocument(),
    );
    expect(screen.getByText("No new sessions start on gpu-host-01, for anyone.")).toBeInTheDocument();
  });

  it("says the host is offline, not that its agent is too old", async () => {
    api.listAllHosts.mockResolvedValue([host({ status: "offline" })]);
    list([drive({ supported: false })]);
    renderSection();
    expect(await screen.findByText("offline")).toBeInTheDocument();
    expect(screen.queryByText(/for anyone/)).toBeNull();
  });

  it("names both causes when the host's status is unknown", async () => {
    api.listAllHosts.mockRejectedValue(new ApiError(500, "internal", "boom"));
    list([drive({ supported: false })]);
    renderSection();
    expect(await screen.findByText("not connected, or its agent does not support drives")).toBeInTheDocument();
  });

  it("says nothing about a host that supports them", async () => {
    list([drive()]);
    renderSection();
    await rowOf("Games HDD");
    expect(screen.queryByText(/not support/)).toBeNull();
  });
});

describe("add", () => {
  async function fillForm() {
    fireEvent.click(await screen.findByRole("button", { name: "Add drive" }));
    const dialog = screen.getByRole("dialog");
    // The host option arrives with its own read.
    await within(dialog).findByRole("option", { name: "gpu-host-01" });
    fireEvent.change(within(dialog).getByLabelText("Name"), { target: { value: " Games HDD " } });
    fireEvent.change(within(dialog).getByLabelText("Host"), { target: { value: "h1" } });
    fireEvent.change(within(dialog).getByLabelText("Directory on the host"), { target: { value: "/mnt/disks/games" } });
    fireEvent.change(within(dialog).getByLabelText("Path in the session"), { target: { value: "/mnt/games" } });
  }

  it("says before Save what the host needs and that the paths are final", async () => {
    renderSection();
    fireEvent.click(await screen.findByRole("button", { name: "Add drive" }));
    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveTextContent("belongs to the user Steam runs as, and nobody else can write to it");
    expect(dialog).toHaveTextContent(".quasar-library-drive");
    expect(dialog).toHaveTextContent("QUASAR_APP_MOUNT_ALLOW");
    expect(dialog).toHaveTextContent("You cannot change the host or the paths later.");
    expect(dialog).toHaveTextContent("no new sessions start on that host, for anyone");
  });

  it("creates the drive, then shows the host's commands with a copy button each", async () => {
    api.createLibraryDrive.mockResolvedValue(drive());
    renderSection();
    await fillForm();
    press("Add drive");

    const setup = await screen.findByRole("dialog", { name: "Set up the host" });
    expect(setup).toHaveTextContent("sudo touch '/mnt/disks/games/.quasar-library-drive'");
    expect(setup).toHaveTextContent("'QUASAR_APP_MOUNT_ALLOW=/mnt/disks/games:rw'");
    expect(within(setup).getAllByRole("button", { name: "Copy" })).toHaveLength(4);
    expect(api.createLibraryDrive).toHaveBeenCalledWith("tok", {
      name: "Games HDD",
      app_id: "steam",
      host_id: "h1",
      host_path: "/mnt/disks/games",
      container_path: "/mnt/games",
      enabled: true,
    });
    await waitFor(() => expect(api.listLibraryDrives).toHaveBeenCalledTimes(2));

    press("Assign users");
    expect(screen.getByRole("dialog", { name: "Assign users" })).toBeInTheDocument();
  });

  it("asks which Steam app only when there are several", async () => {
    api.createLibraryDrive.mockResolvedValue(drive());
    renderSection([STEAM, steam("steam-2", "Steam (kids)")]);
    await fillForm();
    fireEvent.change(screen.getByLabelText("Steam app"), { target: { value: "steam-2" } });
    press("Add drive");
    await waitFor(() =>
      expect(api.createLibraryDrive).toHaveBeenCalledWith("tok", expect.objectContaining({ app_id: "steam-2" })),
    );
  });

  it("marks each empty field and sends nothing", async () => {
    renderSection();
    fireEvent.click(await screen.findByRole("button", { name: "Add drive" }));
    expect(screen.queryByLabelText("Steam app")).toBeNull();
    press("Add drive");

    expect(await screen.findByText("Enter a name")).toBeInTheDocument();
    for (const label of ["Name", "Host", "Directory on the host", "Path in the session"]) {
      expect(screen.getByLabelText(label)).toHaveAttribute("aria-invalid", "true");
    }
    expect(api.createLibraryDrive).not.toHaveBeenCalled();
  });

  it("marks the field a refusal is about and keeps what was typed", async () => {
    api.createLibraryDrive.mockRejectedValue(conflict("overlaps_mount"));
    renderSection();
    await fillForm();
    press("Add drive");

    const dialog = screen.getByRole("dialog");
    expect(await within(dialog).findByRole("alert")).toHaveTextContent(/already mounts this directory/);
    const field = screen.getByLabelText("Directory on the host");
    expect(field).toHaveAttribute("aria-invalid", "true");
    expect(field).toHaveValue("/mnt/disks/games");
    expect(screen.getByLabelText("Name")).toHaveAttribute("aria-invalid", "false");
  });

  it("shows a refusal that is about no field", async () => {
    api.createLibraryDrive.mockRejectedValue(conflict("too_many_roots"));
    renderSection();
    await fillForm();
    press("Add drive");
    expect(await within(screen.getByRole("dialog")).findByRole("alert")).toHaveTextContent(/already has 64/);
  });
});

describe("refusals", () => {
  // The server's words for each reason, control-plane/internal/librarydrive/store.go.
  it.each<[DriveWrite, string, string, RegExp, string | undefined]>([
    ["add", "name_taken", "the app already has a drive with this name on this host", /Choose another name/, "name"],
    ["add", "container_path_taken", "container_path overlaps another drive", /Another drive on this host already uses/, "containerPath"],
    ["add", "container_path_collides", "container_path overlaps the app's home", /overlaps the Steam home or a mount/, "containerPath"],
    ["add", "overlaps_root", "host_path overlaps another library drive root", /A retired drive counts until you release it/, "hostPath"],
    ["add", "overlaps_mount", "host_path overlaps the source of a mount", /already mounts this directory/, "hostPath"],
    ["add", "overlaps_home", "host_path overlaps a managed home", /Users' homes are stored/, "hostPath"],
    ["add", "in_use", "a runtime may still be bound; retry later", /still be using this directory\. A runtime may still be bound; retry later\./, "hostPath"],
    ["add", "too_many_roots", "the host already has 64 reserved roots", /already has 64 drive directories/, undefined],
    ["add", "too_many_enabled", "the app already has 4 enabled drives", /already has 4 drives turned on/, undefined],
    ["change", "name_taken", "the app already has a drive with this name on this host", /Choose another name/, "name"],
    ["change", "container_path_collides", "container_path overlaps the app's home", /overlaps the Steam home or a mount/, "containerPath"],
    ["change", "too_many_enabled", "the app already has 4 enabled drives", /Turn one off first/, undefined],
    ["release", "in_use", "only its agent's proof clears this", /may still be running or shutting down\. Only its agent's proof clears this\./, undefined],
    ["release", "not_retired", "the drive is not retired; delete it first", /Retire it first/, undefined],
  ])("%s: %s has its own sentence", (write, reason, message, text, field) => {
    const refusal = refusalOf(conflict(reason, message), write);
    expect(refusal.text).toMatch(text);
    expect(refusal.field).toBe(field);
  });

  it("shows the server's message for a reason it does not know", () => {
    expect(refusalOf(conflict("from_a_newer_server", "the new rule"), "add")).toEqual({ text: "The new rule." });
    expect(refusalOf(conflict("constructor", "the new rule"), "add")).toEqual({ text: "The new rule." });
  });

  it.each<[DriveWrite, RegExp]>([
    ["add", /The host or the Steam app no longer exists/],
    ["change", /Another admin may have retired it/],
    ["assign", /one of these users no longer exists/],
    ["release", /already released/],
  ])("%s: explains a 404", (write, text) => {
    expect(refusalOf(new ApiError(404, "not_found", "no such library drive"), write).text).toMatch(text);
  });

  it("explains a 400 and a control plane that did not answer", () => {
    expect(refusalOf(new ApiError(400, "validation_failed", "host_path must start with /"), "add").text).toBe(
      "The control plane did not accept this: host_path must start with /.",
    );
    expect(refusalOf(new TypeError("Failed to fetch"), "add").text).toMatch(/did not answer/);
  });
});

describe("field checks", () => {
  const ok = { name: "Games", appId: "steam", hostId: "h1", hostPath: "/mnt/disks/games", containerPath: "/mnt/games" };

  it.each(["/mnt/disks/games", "/mnt/my games", "/mnt/it's", "/var/games", "/procfs"])("accepts directory %s", (hostPath) => {
    expect(driveFormErrors({ ...ok, hostPath })).toEqual({});
  });

  it.each([
    "", "/", "mnt/games", "/mnt/games/", "/mnt//games", "/mnt/../games", "/mnt/a:b", "/mnt/a,b", "/mnt/games ",
    "/proc", "/etc/x", "/var", "/var/run",
  ])("refuses directory %j", (hostPath) => {
    expect(driveFormErrors({ ...ok, hostPath }).hostPath).toBeDefined();
  });

  it.each(["/mnt/my games", "/usr/games", "/opt", "/opt/quasar/x", "/tmp", "/mnt/./games"])(
    "refuses session path %j",
    (containerPath) => {
      expect(driveFormErrors({ ...ok, containerPath }).containerPath).toBeDefined();
    },
  );

  it("counts a name in characters, not UTF-16 units", () => {
    expect(driveFormErrors({ ...ok, name: "🎮".repeat(64) }).name).toBeUndefined();
    expect(driveFormErrors({ ...ok, name: "🎮".repeat(65) }).name).toBeDefined();
  });
});

describe("host commands", () => {
  it("quotes a path with a quote, a space and a substitution for the shell", () => {
    const c = hostCommands("/mnt/it's $(id) x");
    expect(c.owner).toBe("sudo chown 1000:1000 '/mnt/it'\\''s $(id) x' && sudo chmod go-w '/mnt/it'\\''s $(id) x'");
    expect(c.marker).toBe("sudo touch '/mnt/it'\\''s $(id) x/.quasar-library-drive'");
    expect(c.allow).toBe(
      "docker exec -it quasar-recovery quasar-recovery reconfigure --yes 'QUASAR_APP_MOUNT_ALLOW=/mnt/it'\\''s $(id) x:rw'",
    );
  });
});

describe("rename, on and off", () => {
  it("renames a drive", async () => {
    list([drive()]);
    api.updateLibraryDrive.mockResolvedValue(drive({ name: "Big HDD" }));
    renderSection();
    await openMenuItem("Games HDD", "Rename");
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: " Big HDD " } });
    press("Save");
    await waitFor(() => expect(api.updateLibraryDrive).toHaveBeenCalledWith("tok", "d1", { name: "Big HDD" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("keeps the rename open and explains a taken name", async () => {
    list([drive()]);
    api.updateLibraryDrive.mockRejectedValue(conflict("name_taken"));
    renderSection();
    await openMenuItem("Games HDD", "Rename");
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Shared SSD" } });
    press("Save");
    expect(await screen.findByText(/Choose another name/)).toBeInTheDocument();
    expect(screen.getByLabelText("Name")).toHaveValue("Shared SSD");
  });

  it.each([
    ["Turn off", true, false],
    ["Turn on", false, true],
  ])("%s", async (item, before, after) => {
    list([drive({ enabled: before })]);
    api.updateLibraryDrive.mockResolvedValue(drive({ enabled: after }));
    renderSection();
    await openMenuItem("Games HDD", item);
    await waitFor(() => expect(api.updateLibraryDrive).toHaveBeenCalledWith("tok", "d1", { enabled: after }));
    await waitFor(() => expect(api.listLibraryDrives).toHaveBeenCalledTimes(2));
  });

  it("explains a refused turn-on", async () => {
    list([drive({ enabled: false })]);
    api.updateLibraryDrive.mockRejectedValue(conflict("too_many_enabled"));
    renderSection();
    await openMenuItem("Games HDD", "Turn on");
    expect(await screen.findByText(/already has 4 drives turned on/)).toBeInTheDocument();
  });
});

describe("assign", () => {
  it("sends the whole set, keeping users chosen before a switch to Everyone", async () => {
    list([drive({ subjects: [ALICE] })]);
    api.setLibraryDriveAssignments.mockResolvedValue(drive());
    renderSection();
    await openMenuItem("Games HDD", "Assign users");
    await screen.findByRole("option", { name: "bob" });
    fireEvent.change(screen.getByLabelText("Add a user"), { target: { value: "u2" } });
    press("Add user");
    fireEvent.click(screen.getByRole("tab", { name: "Everyone" }));
    press("Save");

    await waitFor(() =>
      expect(api.setLibraryDriveAssignments).toHaveBeenCalledWith("tok", "d1", [
        { subject_type: "all" },
        { subject_type: "user", subject_id: "u1" },
        { subject_type: "user", subject_id: "u2" },
      ]),
    );
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("removes a user", async () => {
    list([drive({ subjects: [ALICE] })]);
    api.setLibraryDriveAssignments.mockResolvedValue(drive());
    renderSection();
    await openMenuItem("Games HDD", "Assign users");
    press("Remove alice");
    press("Save");
    await waitFor(() => expect(api.setLibraryDriveAssignments).toHaveBeenCalledWith("tok", "d1", []));
  });

  it("keeps the dialog open when the assignment is refused", async () => {
    list([drive()]);
    api.setLibraryDriveAssignments.mockRejectedValue(new ApiError(404, "not_found", "no such library drive or user"));
    renderSection();
    await openMenuItem("Games HDD", "Assign users");
    press("Save");
    expect(await screen.findByText(/one of these users no longer exists/)).toBeInTheDocument();
    expect(screen.getByRole("dialog", { name: "Assign users" })).toBeInTheDocument();
  });
});

const FOLDERS = {
  items: [
    { folder: "f-1", user_id: "u1", username: "alice", created_at: "2026-12-25T00:00:00Z", detached_at: null },
    { folder: "f-2", user_id: "u1", username: "alice", created_at: "2026-12-25T00:00:00Z", detached_at: "2026-12-25T01:00:00Z" },
    { folder: "f-3", user_id: null, username: null, created_at: "2026-12-25T00:00:00Z", detached_at: null },
  ],
};

describe("folders", () => {
  it("says whose each folder is, and which are no longer used", async () => {
    list([drive()]);
    api.listLibraryDriveFolders.mockResolvedValue(FOLDERS);
    renderSection();
    await openMenuItem("Games HDD", "Show folders");
    const item = (folder: string) => screen.getByText(folder).closest(".ae-item");
    await screen.findByText("f-1");
    expect(item("f-1")).toHaveTextContent("alice");
    expect(item("f-1")).not.toHaveTextContent("no longer used");
    expect(item("f-2")).toHaveTextContent("no longer used");
    expect(item("f-3")).toHaveTextContent("Deleted user");
  });

  it("shows an empty list and a failed read differently", async () => {
    list([drive()]);
    api.listLibraryDriveFolders.mockResolvedValueOnce({ items: [] });
    renderSection();
    await openMenuItem("Games HDD", "Show folders");
    expect(await screen.findByText(/No folders yet/)).toBeInTheDocument();
    press("Close");

    api.listLibraryDriveFolders.mockRejectedValueOnce(new ApiError(500, "internal", "library drive request failed"));
    await openMenuItem("Games HDD", "Show folders");
    expect(await screen.findByRole("alert")).toHaveTextContent("library drive request failed");
    expect(screen.queryByText(/No folders yet/)).toBeNull();
  });
});

describe("retire", () => {
  it("says what it does, then shows the directory as retired", async () => {
    list([drive()]);
    api.retireLibraryDrive.mockResolvedValue(undefined);
    renderSection();
    await openMenuItem("Games HDD", "Retire drive");
    expect(screen.getByRole("dialog")).toHaveTextContent("No file on the host is touched");
    expect(screen.getByRole("dialog")).toHaveTextContent("stays reserved");
    list([], [{ ...RETIRED, id: "d1", name: "Games HDD" }]);
    press("Retire drive");

    expect(await screen.findByText("Retired")).toBeInTheDocument();
    expect(api.retireLibraryDrive).toHaveBeenCalledWith("tok", "d1");
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("keeps the confirm open and shows the reason when it fails", async () => {
    list([drive()]);
    api.retireLibraryDrive.mockRejectedValue(new ApiError(500, "internal", "library drive request failed"));
    renderSection();
    await openMenuItem("Games HDD", "Retire drive");
    press("Retire drive");
    expect(await screen.findByText("Library drive request failed.")).toBeInTheDocument();
    expect(screen.getByRole("dialog")).toBeInTheDocument();
  });

  it("closes and reloads when another admin already retired it", async () => {
    list([drive()]);
    api.retireLibraryDrive.mockRejectedValue(new ApiError(404, "not_found", "no such library drive"));
    renderSection();
    await openMenuItem("Games HDD", "Retire drive");
    press("Retire drive");
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await waitFor(() => expect(api.listLibraryDrives).toHaveBeenCalledTimes(2));
  });
});

describe("release", () => {
  beforeEach(() => {
    list([], [RETIRED]);
    api.listLibraryDriveFolders.mockResolvedValue(FOLDERS);
  });

  it("lists whose folder is whose before it forgets them", async () => {
    api.releaseLibraryDrive.mockResolvedValue(undefined);
    renderSection();
    await openMenuItem("Old HDD", "Release directory");
    expect(await screen.findByText("f-1")).toBeInTheDocument();
    expect(screen.getByRole("dialog")).toHaveTextContent("No file on the host is touched");
    expect(screen.getByRole("dialog")).toHaveTextContent("forgets whose folder is whose");
    list();
    press("Release directory");

    expect(await screen.findByText("No library drives yet.")).toBeInTheDocument();
    expect(api.releaseLibraryDrive).toHaveBeenCalledWith("tok", "r1");
  });

  it("keeps the confirm open and says a session may still use it", async () => {
    api.releaseLibraryDrive.mockRejectedValue(conflict("in_use", "a runtime may still hold the drive"));
    renderSection();
    await openMenuItem("Old HDD", "Release directory");
    press("Release directory");
    expect(await screen.findByText(/may still be running or shutting down\. A runtime may still hold the drive\./)).toBeInTheDocument();
    expect(screen.getByRole("dialog")).toBeInTheDocument();
  });
});
