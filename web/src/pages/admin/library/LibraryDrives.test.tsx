// The Library drives section against the amendment 116 draft: each state a drive
// can be in, and each refusal the draft defines for the writes the page makes.

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import * as adminApi from "../../../api/admin";
import { ApiError } from "../../../api/client";
import * as drivesApi from "../../../api/libraryDrives";
import type { LibraryDrive, RetiredLibraryDrive } from "../../../api/libraryDrives";
import type { AdminApp, AdminUser, Host } from "../../../api/types";
import { ToastProvider } from "../../../components/Toast";
import { LibraryDrives } from "./LibraryDrives";
import { driveFormErrors, markerCommand } from "./libraryDrivesDerived";

vi.mock("../../../auth/context", () => ({ useAuth: () => ({ token: "tok" }) }));
vi.mock("../../../api/admin");
vi.mock("../../../api/libraryDrives");

const admin = vi.mocked(adminApi);
const api = vi.mocked(drivesApi);

const STEAM = { id: "steam", name: "Steam", library_provider: "steam", parent_app_id: null } as AdminApp;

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

const host = (over: Partial<Host> = {}) => ({ id: "h1", node_name: "gpu-host-01", status: "online", ...over }) as Host;
const user = (id: string, username: string) => ({ id, username }) as AdminUser;

function list(items: LibraryDrive[] = [], retired: RetiredLibraryDrive[] = []) {
  api.listLibraryDrives.mockResolvedValue({ items, retired });
}

function renderSection(steamApp: AdminApp | null = STEAM) {
  return render(
    <ToastProvider>
      <LibraryDrives steamApp={steamApp} />
    </ToastProvider>,
  );
}

async function openMenuItem(driveName: string, item: string) {
  fireEvent.click(await screen.findByRole("button", { name: `Actions for ${driveName}` }));
  fireEvent.click(screen.getByRole("menuitem", { name: item }));
}

/** The confirm button repeats the dialog's title, so it is looked up inside it. */
function confirm(name: string) {
  fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name }));
}

beforeEach(() => {
  vi.resetAllMocks();
  list();
  admin.listAllHosts.mockResolvedValue([host()]);
  admin.listUsers.mockResolvedValue({ items: [user("u1", "alice"), user("u2", "bob")], next_cursor: null });
});

describe("list", () => {
  it("shows a drive with its host, both paths, who has it and its state", async () => {
    list([
      drive({ subjects: [{ subject_type: "user", subject_id: "u1", subject_username: "alice" }] }),
      drive({ id: "d2", name: "Shared SSD", enabled: false, subjects: [{ subject_type: "all", subject_id: null, subject_username: null }] }),
    ]);
    renderSection();

    const first = (await screen.findByText("Games HDD")).closest("tr")!;
    expect(first).toHaveTextContent("gpu-host-01");
    expect(first).toHaveTextContent("/mnt/disks/games");
    expect(first).toHaveTextContent("/mnt/games in the session");
    expect(first).toHaveTextContent("alice");
    expect(within(first).getByText("Enabled")).toBeInTheDocument();
    const second = screen.getByText("Shared SSD").closest("tr")!;
    expect(second).toHaveTextContent("Everyone");
    expect(within(second).getByText("Disabled")).toBeInTheDocument();
  });

  it("shows the empty state, and no table", async () => {
    renderSection();
    expect(await screen.findByText("No library drives yet.")).toBeInTheDocument();
    expect(screen.queryByRole("table")).toBeNull();
  });

  it("shows a load error instead of the empty state", async () => {
    api.listLibraryDrives.mockRejectedValue(new ApiError(500, "internal", "could not reach the database"));
    renderSection();
    expect(await screen.findByRole("alert")).toHaveTextContent("could not reach the database");
    expect(screen.queryByText("No library drives yet.")).toBeNull();
  });

  it("offers no Add while no app is the Steam provider", async () => {
    renderSection(null);
    expect(await screen.findByText(/first set Library provider to Steam/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add drive" })).toBeDisabled();
  });
});

describe("a host that does not support drives", () => {
  it("says the agent needs an update when the host is online", async () => {
    list([drive({ supported: false })]);
    renderSection();
    expect(await screen.findByText("Not supported")).toHaveClass("chip-danger");
    expect(screen.getByText(/Update this host's agent/)).toBeInTheDocument();
  });

  it("says the host is offline, not that its agent is too old", async () => {
    admin.listAllHosts.mockResolvedValue([host({ status: "offline" })]);
    list([drive({ supported: false })]);
    renderSection();
    expect(await screen.findByText("Host offline")).toBeInTheDocument();
    expect(screen.queryByText("Not supported")).toBeNull();
  });

  it("names both causes when the host's status is unknown", async () => {
    admin.listAllHosts.mockRejectedValue(new ApiError(500, "internal", "boom"));
    list([drive({ supported: false })]);
    renderSection();
    expect(await screen.findByText("Unavailable")).toBeInTheDocument();
    expect(screen.getByText(/not connected, or its agent does not support/)).toBeInTheDocument();
  });
});

describe("declare", () => {
  async function fillForm() {
    // The host option arrives with its own read.
    await waitFor(() => expect(admin.listAllHosts).toHaveBeenCalled());
    fireEvent.click(await screen.findByRole("button", { name: "Add drive" }));
    const dialog = screen.getByRole("dialog");
    await within(dialog).findByRole("option", { name: "gpu-host-01" });
    fireEvent.change(within(dialog).getByLabelText("Name"), { target: { value: " Games HDD " } });
    fireEvent.change(within(dialog).getByLabelText("Host"), { target: { value: "h1" } });
    fireEvent.change(within(dialog).getByLabelText("Host directory"), { target: { value: "/mnt/disks/games" } });
    fireEvent.change(within(dialog).getByLabelText("Path in the session"), { target: { value: "/mnt/games" } });
  }

  it("creates the drive, then shows what to do on the host", async () => {
    api.createLibraryDrive.mockResolvedValue(drive());
    renderSection();
    await fillForm();
    confirm("Add drive");

    expect(await screen.findByRole("dialog", { name: "Host setup" })).toHaveTextContent("/mnt/disks/games:rw");
    expect(api.createLibraryDrive).toHaveBeenCalledWith("tok", {
      name: "Games HDD",
      app_id: "steam",
      host_id: "h1",
      host_path: "/mnt/disks/games",
      container_path: "/mnt/games",
    });
    await waitFor(() => expect(api.listLibraryDrives).toHaveBeenCalledTimes(2));
  });

  it("marks each empty field and sends nothing", async () => {
    renderSection();
    fireEvent.click(await screen.findByRole("button", { name: "Add drive" }));
    confirm("Add drive");

    expect(await screen.findByText("Name is required")).toBeInTheDocument();
    expect(screen.getByText("Choose a host")).toBeInTheDocument();
    expect(screen.getByLabelText("Host directory")).toHaveAttribute("aria-invalid", "true");
    expect(screen.getByLabelText("Path in the session")).toHaveAttribute("aria-invalid", "true");
    expect(api.createLibraryDrive).not.toHaveBeenCalled();
  });

  it.each([
    [400, "validation_failed", "host_path breaks path rule 4", /Not added: host_path breaks path rule 4\./],
    [404, "not_found", "no such host", /the host or the Steam app no longer exists/],
    [
      409,
      "conflict",
      "a session on this host still uses the directory",
      /Not added: a session on this host still uses the directory\. .*stop it and try again/,
    ],
    [500, "internal", "database is down", /Not added: database is down\./],
  ])("keeps the form open and explains a %i %s", async (status, code, message, copy) => {
    api.createLibraryDrive.mockRejectedValue(new ApiError(status, code, message));
    renderSection();
    await fillForm();
    confirm("Add drive");

    expect(await within(screen.getByRole("dialog")).findByRole("alert")).toHaveTextContent(copy);
    expect(screen.getByLabelText("Host directory")).toHaveValue("/mnt/disks/games");
  });
});

describe("field checks", () => {
  const ok = { name: "Games", hostId: "h1", hostPath: "/mnt/disks/games", containerPath: "/mnt/games" };

  it.each([
    "/mnt/disks/games",
    "/mnt/my games",
    "/var/games",
    "/procfs",
  ])("accepts host directory %s", (hostPath) => {
    expect(driveFormErrors({ ...ok, hostPath })).toEqual({});
  });

  it.each(["", "/", "mnt/games", "/mnt/games/", "/mnt//games", "/mnt/../games", "/mnt/a:b", "/mnt/a,b", "/proc", "/etc/x", "/var", "/var/run"])(
    "refuses host directory %j",
    (hostPath) => {
      expect(driveFormErrors({ ...ok, hostPath }).hostPath).toBeDefined();
    },
  );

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

  it("quotes the path in the command an operator pastes into a shell", () => {
    expect(markerCommand("/mnt/it's $(id)")).toBe("sudo touch '/mnt/it'\\''s $(id)/.quasar-library-drive'");
  });
});

describe("enable, assign", () => {
  it("disables a drive", async () => {
    list([drive()]);
    api.updateLibraryDrive.mockResolvedValue(drive({ enabled: false }));
    renderSection();
    await openMenuItem("Games HDD", "Disable drive");
    await waitFor(() => expect(api.updateLibraryDrive).toHaveBeenCalledWith("tok", "d1", { enabled: false }));
  });

  it("shows the server's reason when an enable is refused", async () => {
    list([drive({ enabled: false })]);
    api.updateLibraryDrive.mockRejectedValue(new ApiError(409, "conflict", "4 drives are already enabled"));
    renderSection();
    await openMenuItem("Games HDD", "Enable drive");
    expect(await screen.findByText("4 drives are already enabled")).toBeInTheDocument();
  });

  it("sends the whole set, keeping users chosen before a switch to Everyone", async () => {
    list([drive({ subjects: [{ subject_type: "user", subject_id: "u1", subject_username: "alice" }] })]);
    api.setLibraryDriveAssignments.mockResolvedValue(drive());
    renderSection();
    await openMenuItem("Games HDD", "Assign users");
    await screen.findByRole("option", { name: "bob" });
    fireEvent.change(screen.getByLabelText("Add a user"), { target: { value: "u2" } });
    confirm("Add user");
    fireEvent.click(screen.getByRole("tab", { name: "Everyone" }));
    confirm("Save");

    await waitFor(() =>
      expect(api.setLibraryDriveAssignments).toHaveBeenCalledWith("tok", "d1", [
        { subject_type: "all" },
        { subject_type: "user", subject_id: "u1" },
        { subject_type: "user", subject_id: "u2" },
      ]),
    );
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("keeps the dialog open when the assignment is refused", async () => {
    list([drive()]);
    api.setLibraryDriveAssignments.mockRejectedValue(new ApiError(404, "not_found", "no such user"));
    renderSection();
    await openMenuItem("Games HDD", "Assign users");
    confirm("Save");
    expect(await screen.findByText("Could not save the assignments")).toBeInTheDocument();
    expect(screen.getByRole("dialog", { name: "Assign users" })).toBeInTheDocument();
  });
});

describe("delete", () => {
  it("retires the drive, which then shows as a reserved directory", async () => {
    list([drive()]);
    api.deleteLibraryDrive.mockResolvedValue(undefined);
    renderSection();
    await openMenuItem("Games HDD", "Delete drive");
    list([], [{ ...RETIRED, id: "d1", name: "Games HDD" }]);
    confirm("Delete drive");

    expect(await screen.findByText("The directory is still reserved.")).toBeInTheDocument();
    expect(api.deleteLibraryDrive).toHaveBeenCalledWith("tok", "d1");
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("keeps the confirm open and shows the reason when the delete fails", async () => {
    list([drive()]);
    api.deleteLibraryDrive.mockRejectedValue(new ApiError(500, "internal", "database is down"));
    renderSection();
    await openMenuItem("Games HDD", "Delete drive");
    confirm("Delete drive");
    expect(await screen.findByText("database is down")).toBeInTheDocument();
    expect(screen.getByRole("dialog")).toBeInTheDocument();
  });

  it("closes and reloads when another admin already deleted it", async () => {
    list([drive()]);
    api.deleteLibraryDrive.mockRejectedValue(new ApiError(404, "not_found", "no such drive"));
    renderSection();
    await openMenuItem("Games HDD", "Delete drive");
    confirm("Delete drive");
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await waitFor(() => expect(api.listLibraryDrives).toHaveBeenCalledTimes(2));
  });
});

describe("release", () => {
  beforeEach(() => {
    list([], [RETIRED]);
    api.listLibraryDriveFolders.mockResolvedValue({
      items: [
        { folder: "f-1", user_id: "u1", username: "alice", created_at: "2026-12-25T00:00:00Z", detached_at: null },
        { folder: "f-2", user_id: null, username: null, created_at: "2026-12-25T00:00:00Z", detached_at: null },
      ],
    });
  });

  it("lists whose folder is whose before it forgets them", async () => {
    api.releaseLibraryDrive.mockResolvedValue(undefined);
    renderSection();
    await openMenuItem("Old HDD", "Release directory");
    expect(await screen.findByText("f-1")).toBeInTheDocument();
    expect(screen.getByText("alice")).toBeInTheDocument();
    expect(screen.getByText("Deleted user")).toBeInTheDocument();
    list();
    confirm("Release directory");

    expect(await screen.findByText("No library drives yet.")).toBeInTheDocument();
    expect(api.releaseLibraryDrive).toHaveBeenCalledWith("tok", "r1");
  });

  it("keeps the confirm open and says a session may still use it on a 409", async () => {
    api.releaseLibraryDrive.mockRejectedValue(new ApiError(409, "conflict", "a session still holds this drive"));
    renderSection();
    await openMenuItem("Old HDD", "Release directory");
    confirm("Release directory");
    expect(await screen.findByText("The directory was not released")).toBeInTheDocument();
    expect(screen.getByText(/a session still holds this drive\. .*Try again when it has stopped/)).toBeInTheDocument();
    expect(screen.getByRole("dialog")).toBeInTheDocument();
  });
});
