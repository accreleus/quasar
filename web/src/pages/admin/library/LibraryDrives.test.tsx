// The Library drives section: each action, each state of a host, and each refusal
// the contract names (control-api.md §Library drives).

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import * as adminApi from "../../../api/admin";
import { ApiError } from "../../../api/client";
import type { AdminApp, AdminUser, Host, LibraryDrive, RetiredLibraryDrive } from "../../../api/types";
import { ToastProvider } from "../../../components/Toast";
import { LibraryDrives } from "./LibraryDrives";
import { aliasCommand, aliasError, driveFormErrors, hostCommands, parseAliases, refusalOf, type DriveWrite } from "./libraryDrivesDerived";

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
    aliases: [],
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
  aliases: [],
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

/** A promise the test settles itself, for an answer that comes late. */
function later<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const enter = (label: string, value: string) => fireEvent.change(screen.getByLabelText(label), { target: { value } });
const confirmAliases = () => fireEvent.click(screen.getByRole("checkbox", { name: /I looked at each new alias/ }));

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

  it("shows the aliases of a drive and of a retired one", async () => {
    list([drive({ aliases: ["/mnt/pool/games", "/srv/games"] })], [{ ...RETIRED, aliases: ["/mnt/pool/old"] }]);
    renderSection();
    expect(await rowOf("Games HDD")).toHaveTextContent("Aliases: /mnt/pool/games, /srv/games");
    expect(await rowOf("Old HDD")).toHaveTextContent("Aliases: /mnt/pool/old");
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

  it("names a host that has only retired drives left, and not one that has another drive", async () => {
    list([drive()], [RETIRED, { ...RETIRED, id: "r2", name: "Cold HDD", host_id: "h2", host_node_name: "gpu-host-02" }]);
    renderSection();
    const warning = await screen.findByText(/unless the host.s agent supports library drives/);
    expect(warning).toHaveTextContent(/^gpu-host-02: no new sessions start there, for anyone/);
  });

  it.each([
    [false, true],
    [true, false],
  ])("the host commands say that they do not fix it (supported: %s)", async (supported, warns) => {
    list([drive({ supported })]);
    renderSection();
    await openMenuItem("Games HDD", "Host commands");
    const dialog = screen.getByRole("dialog");
    await within(dialog).findByText(/Do this once on/);
    expect(within(dialog).queryByText(/The steps below do not/) !== null).toBe(warns);
    expect(within(dialog).queryByText("No new sessions start on gpu-host-01, for anyone") !== null).toBe(warns);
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
    expect(dialog).toHaveTextContent("You cannot change the host, the directory or the path in the session later.");
    expect(dialog).toHaveTextContent("no new sessions start on that host, for anyone");
  });

  it("creates the drive, then shows the host's commands with a copy button each", async () => {
    api.createLibraryDrive.mockResolvedValue(drive());
    renderSection();
    await fillForm();
    press("Add drive");

    const setup = await screen.findByRole("dialog", { name: "Set up the host" });
    expect(setup).toHaveTextContent("sudo touch '/mnt/disks/games/.quasar-library-drive'");
    expect(setup).toHaveTextContent("--dry-run 'QUASAR_APP_MOUNT_ALLOW=/mnt/disks/games:rw'");
    expect(within(setup).getAllByRole("button", { name: "Copy" })).toHaveLength(6);
    expect(api.createLibraryDrive).toHaveBeenCalledWith("tok", {
      name: "Games HDD",
      app_id: "steam",
      host_id: "h1",
      host_path: "/mnt/disks/games",
      aliases: [],
      container_path: "/mnt/games",
      enabled: true,
    });
    await waitFor(() => expect(api.listLibraryDrives).toHaveBeenCalledTimes(2));

    press("Assign users");
    expect(screen.getByRole("dialog", { name: "Assign users" })).toBeInTheDocument();
  });

  it("sends the aliases only once the admin says they looked at them", async () => {
    api.createLibraryDrive.mockResolvedValue(drive({ aliases: ["/mnt/pool/games", "/srv/games"] }));
    renderSection();
    await fillForm();
    enter("Aliases", "/mnt/pool/games\n\n/srv/games\n");
    expect(screen.getByRole("dialog")).toHaveTextContent("sudo ls -laH '/mnt/disks/games' '/mnt/pool/games' '/srv/games'");
    press("Add drive");
    expect(await screen.findByText(/then tick the box/)).toBeInTheDocument();
    expect(api.createLibraryDrive).not.toHaveBeenCalled();

    confirmAliases();
    press("Add drive");
    const setup = await screen.findByRole("dialog", { name: "Set up the host" });
    expect(setup).toHaveTextContent("Check the aliases");
    expect(api.createLibraryDrive).toHaveBeenCalledWith(
      "tok",
      expect.objectContaining({ aliases: ["/mnt/pool/games", "/srv/games"] }),
    );
  });

  it("asks again after the aliases change", async () => {
    renderSection();
    await fillForm();
    enter("Aliases", "/mnt/pool/games");
    confirmAliases();
    enter("Aliases", "/mnt/pool/other");
    press("Add drive");
    expect(await screen.findByText(/then tick the box/)).toBeInTheDocument();
    expect(api.createLibraryDrive).not.toHaveBeenCalled();
  });

  it("marks the aliases when the refusal is about one", async () => {
    api.createLibraryDrive.mockRejectedValue(
      conflict("overlaps_mount", 'alias "/mnt/pool/games" overlaps /mnt/pool, the source of a mount declared on the app "Desktop"'),
    );
    renderSection();
    await fillForm();
    enter("Aliases", "/mnt/pool/games");
    confirmAliases();
    press("Add drive");
    expect(await screen.findByText(/declared on the app "Desktop"/)).toBeInTheDocument();
    expect(screen.getByLabelText("Aliases")).toHaveAttribute("aria-invalid", "true");
    expect(screen.getByLabelText("Directory on the host")).toHaveAttribute("aria-invalid", "false");
  });

  it("still says a refusal that comes after the form was closed", async () => {
    const answer = later<LibraryDrive>();
    api.createLibraryDrive.mockReturnValue(answer.promise);
    renderSection();
    await fillForm();
    press("Add drive");
    press("Cancel");
    answer.reject(conflict("name_taken"));
    expect(await screen.findByText(/Choose another name/)).toBeInTheDocument();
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
    expect(await within(dialog).findByRole("alert")).toHaveTextContent(/already mounts this path/);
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
    expect(await within(screen.getByRole("dialog")).findByRole("alert")).toHaveTextContent(/can reserve 64 paths/);
  });
});

describe("refusals", () => {
  // The server's words for each reason, control-plane/internal/librarydrive/store.go.
  it.each<[DriveWrite, string, string, RegExp, string | undefined]>([
    ["add", "name_taken", "the app already has a drive with this name on this host", /Choose another name/, "name"],
    ["add", "container_path_taken", "container_path overlaps another drive", /Another drive of this app on this host already uses/, "containerPath"],
    ["add", "container_path_collides", "container_path overlaps the app's home", /overlaps the Steam home or a mount/, "containerPath"],
    ["add", "overlaps_root", "host_path overlaps another library drive root", /A retired drive counts until you release it/, "hostPath"],
    ["add", "overlaps_mount", "host_path overlaps /mnt/x, the source of a mount declared on the app \"Desktop\"", /already mounts this path.*Remove that mount first\. host_path overlaps \/mnt\/x/, "hostPath"],
    ["add", "overlaps_home", "host_path overlaps a managed home", /Users' homes are stored at this path/, "hostPath"],
    ["add", "in_use", "a runtime may still be bound; retry later", /still be using this path\. A runtime may still be bound; retry later\./, "hostPath"],
    ["add", "too_many_roots", "the host has 64 reserved names and this write adds 1", /can reserve 64 paths.*The host has 64 reserved names/, undefined],
    ["add", "mount_under_mount", "the app \"Desktop\" mounts /mnt/a/b, which is under /mnt/a", /inside another one mounted read-write.*The app "Desktop" mounts/, undefined],
    ["add", "mount_overlaps_homes", "the app \"Desktop\" mounts /mnt/homes", /where users' homes are stored.*The app "Desktop" mounts/, undefined],
    ["add", "too_many_enabled", "the app already has 4 enabled drives", /already has 4 drives turned on/, undefined],
    ["change", "name_taken", "the app already has a drive with this name on this host", /Choose another name/, "name"],
    ["change", "container_path_collides", "container_path overlaps the app's home", /overlaps the Steam home or a mount/, "containerPath"],
    ["change", "overlaps_root", "alias \"/mnt/a\" overlaps this drive's own host_path", /already reserves.*Alias "\/mnt\/a" overlaps/, "aliases"],
    ["change", "overlaps_mount", "alias \"/mnt/a\" overlaps /mnt, the source of a mount", /already mounts this path/, "aliases"],
    ["change", "overlaps_home", "alias \"/mnt/a\" overlaps the host's homes root /mnt", /Users' homes are stored at this path/, "aliases"],
    ["change", "in_use", "a runtime may still be bound; retry later", /still be using this path/, "aliases"],
    ["change", "too_many_roots", "the host has 64 reserved names and this write adds 1", /can reserve 64 paths/, undefined],
    ["change", "too_many_enabled", "the app already has 4 enabled drives", /Turn one off first/, undefined],
    ["release", "in_use", "only its agent's proof clears this", /may still be running or shutting down\. Only its agent's proof clears this\./, undefined],
    ["release", "not_retired", "the drive is not retired; delete it first", /Retire it first/, undefined],
  ])("%s: %s has its own sentence", (write, reason, message, text, field) => {
    const refusal = refusalOf(conflict(reason, message), write);
    expect(refusal.text).toMatch(text);
    expect(refusal.field).toBe(field);
  });

  it("marks the directory when an alias's text is only part of another path", () => {
    const refusal = refusalOf(conflict("overlaps_mount", "host_path overlaps /mnt/a, the source of a mount"), "add", ["/m"]);
    expect(refusal.field).toBe("hostPath");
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
  const ok = { name: "Games", appId: "steam", hostId: "h1", hostPath: "/mnt/disks/games", containerPath: "/mnt/games", aliases: "" };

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

  it("takes one alias per line and skips empty lines", () => {
    expect(parseAliases("/mnt/a b\n\n  \n/mnt/c")).toEqual(["/mnt/a b", "/mnt/c"]);
  });

  it.each([
    ["not a full path", ["mnt/a"], /cannot be used/],
    ["a system directory", ["/etc/x"], /cannot be used/],
    ["a space at the end", ["/mnt/a "], /ends with a space/],
    ["one listed twice", ["/mnt/a", "/mnt/a"], /listed twice/],
    ["more than 63", Array.from({ length: 64 }, (_, i) => `/mnt/${i}`), /at most 63/],
  ])("refuses aliases: %s", (_case, aliases, text) => {
    expect(aliasError(aliases, aliases, true)).toMatch(text);
  });

  it("asks nothing about aliases the drive already has", () => {
    expect(aliasError(["/mnt/a"], [], false)).toBeUndefined();
  });

  it("counts a name in characters, not UTF-16 units", () => {
    expect(driveFormErrors({ ...ok, name: "🎮".repeat(64) }).name).toBeUndefined();
    expect(driveFormErrors({ ...ok, name: "🎮".repeat(65) }).name).toBeDefined();
  });
});

describe("host commands", () => {
  it("quotes a path with a quote, a space and a substitution for the shell", () => {
    const c = hostCommands("/mnt/it's $(id) x");
    expect(c.owner).toBe("sudo chown USER:GROUP '/mnt/it'\\''s $(id) x' && sudo chmod go-w '/mnt/it'\\''s $(id) x'");
    expect(c.marker).toBe("sudo touch '/mnt/it'\\''s $(id) x/.quasar-library-drive'");
    expect(c.entry).toBe("/mnt/it's $(id) x:rw");
    expect(c.allow).toBe(
      "docker exec -it quasar-recovery quasar-recovery reconfigure --dry-run 'QUASAR_APP_MOUNT_ALLOW=/mnt/it'\\''s $(id) x:rw'",
    );
  });
});

describe("host commands dialog", () => {
  it("reads the app user from the host, and warns before the step that replaces the allow list", async () => {
    list([drive()]);
    renderSection();
    await openMenuItem("Games HDD", "Host commands");
    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveTextContent('"${QUASAR_APP_PUID:-1000}:${QUASAR_APP_PGID:-1000}"');
    expect(dialog).toHaveTextContent("It prints 1000:1000, the default, when the host sets neither");
    const warning = within(dialog).getByText(/replaces the host.s whole list and restarts its agent/);
    const entry = within(dialog).getByText("/mnt/disks/games:rw");
    expect(warning.compareDocumentPosition(entry) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(within(dialog).queryByText(/reconfigure --yes/)).toBeNull();
    expect(dialog).not.toHaveTextContent("Check the aliases");
  });

  it("quotes each alias in the command that lists them", () => {
    expect(aliasCommand("/mnt/a", ["/mnt/it's"])).toBe("sudo ls -laH '/mnt/a' '/mnt/it'\\''s'");
  });
});

describe("edit, on and off", () => {
  it("renames a drive", async () => {
    list([drive()]);
    api.updateLibraryDrive.mockResolvedValue(drive({ name: "Big HDD" }));
    renderSection();
    await openMenuItem("Games HDD", "Edit");
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: " Big HDD " } });
    press("Save");
    await waitFor(() => expect(api.updateLibraryDrive).toHaveBeenCalledWith("tok", "d1", { name: "Big HDD" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("keeps the dialog open and explains a taken name", async () => {
    list([drive()]);
    api.updateLibraryDrive.mockRejectedValue(conflict("name_taken"));
    renderSection();
    await openMenuItem("Games HDD", "Edit");
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Shared SSD" } });
    press("Save");
    expect(await screen.findByText(/Choose another name/)).toBeInTheDocument();
    expect(screen.getByLabelText("Name")).toHaveValue("Shared SSD");
  });

  it("adds and removes aliases, sending only what changed", async () => {
    list([drive({ aliases: ["/mnt/pool/games", "/srv/old"] })]);
    api.updateLibraryDrive.mockResolvedValue(drive());
    renderSection();
    await openMenuItem("Games HDD", "Edit");
    expect(screen.getByLabelText("Aliases")).toHaveValue("/mnt/pool/games\n/srv/old");
    enter("Aliases", "/mnt/pool/games\n/srv/games");
    expect(screen.getByRole("dialog")).toHaveTextContent("Quasar stops protecting /srv/old.");
    press("Save");
    expect(await screen.findByText(/then tick the box/)).toBeInTheDocument();
    expect(api.updateLibraryDrive).not.toHaveBeenCalled();

    confirmAliases();
    press("Save");
    await waitFor(() =>
      expect(api.updateLibraryDrive).toHaveBeenCalledWith("tok", "d1", {
        add_aliases: ["/srv/games"],
        remove_aliases: ["/srv/old"],
      }),
    );
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("removes an alias without asking for the check", async () => {
    list([drive({ aliases: ["/srv/old"] })]);
    api.updateLibraryDrive.mockResolvedValue(drive());
    renderSection();
    await openMenuItem("Games HDD", "Edit");
    enter("Aliases", "");
    press("Save");
    await waitFor(() =>
      expect(api.updateLibraryDrive).toHaveBeenCalledWith("tok", "d1", { remove_aliases: ["/srv/old"] }),
    );
  });

  it("marks the aliases when a new one is refused", async () => {
    list([drive()]);
    api.updateLibraryDrive.mockRejectedValue(conflict("overlaps_root", 'alias "/mnt/disks" overlaps this drive\'s own host_path'));
    renderSection();
    await openMenuItem("Games HDD", "Edit");
    enter("Aliases", "/mnt/disks");
    confirmAliases();
    press("Save");
    expect(await screen.findByText(/already reserves/)).toBeInTheDocument();
    expect(screen.getByLabelText("Aliases")).toHaveAttribute("aria-invalid", "true");
    expect(screen.getByLabelText("Name")).toHaveAttribute("aria-invalid", "false");
  });

  it("still says a refusal that comes after the dialog was closed", async () => {
    list([drive()]);
    const answer = later<LibraryDrive>();
    api.updateLibraryDrive.mockReturnValue(answer.promise);
    renderSection();
    await openMenuItem("Games HDD", "Edit");
    enter("Name", "Shared SSD");
    press("Save");
    press("Cancel");
    answer.reject(conflict("name_taken"));
    expect(await screen.findByText(/Choose another name/)).toBeInTheDocument();
  });

  it("says so and reloads the list when another admin already retired it", async () => {
    list([drive()]);
    api.updateLibraryDrive.mockRejectedValue(new ApiError(404, "not_found", "no such library drive"));
    renderSection();
    await openMenuItem("Games HDD", "Edit");
    enter("Name", "Big HDD");
    press("Save");
    expect(await screen.findByText(/Another admin may have retired it/)).toBeInTheDocument();
    await waitFor(() => expect(api.listLibraryDrives).toHaveBeenCalledTimes(2));
  });

  it("a late answer to Turn off leaves the add form and its text alone", async () => {
    list([drive()]);
    const answer = later<LibraryDrive>();
    api.updateLibraryDrive.mockReturnValue(answer.promise);
    renderSection();
    await openMenuItem("Games HDD", "Turn off");
    fireEvent.click(screen.getByRole("button", { name: "Add drive" }));
    enter("Name", "Second HDD");
    answer.resolve(drive({ enabled: false }));

    expect(await screen.findByText('"Games HDD" turned off')).toBeInTheDocument();
    await waitFor(() => expect(api.listLibraryDrives).toHaveBeenCalledTimes(2));
    expect(screen.getByLabelText("Name")).toHaveValue("Second HDD");
  });

  it("a late answer to Assign users closes no other dialog", async () => {
    list([drive()]);
    const answer = later<LibraryDrive>();
    api.setLibraryDriveAssignments.mockReturnValue(answer.promise);
    renderSection();
    await openMenuItem("Games HDD", "Assign users");
    press("Save");
    press("Cancel");
    await openMenuItem("Games HDD", "Edit");
    enter("Name", "Big HDD");
    answer.resolve(drive());

    await waitFor(() => expect(api.listLibraryDrives).toHaveBeenCalledTimes(2));
    expect(screen.getByLabelText("Name")).toHaveValue("Big HDD");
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
    { folder: "f-1", user_id: "u1", username: "alice", existing_library: null, created_at: "2026-12-25T00:00:00Z", detached_at: null },
    { folder: "f-2", user_id: "u1", username: "alice", existing_library: null, created_at: "2026-12-25T00:00:00Z", detached_at: "2026-12-25T01:00:00Z" },
    { folder: "f-3", user_id: null, username: null, existing_library: null, created_at: "2026-12-25T00:00:00Z", detached_at: null },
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
    expect(screen.getByRole("dialog")).toHaveTextContent("until you release the drive’s directory");
    expect(screen.getByRole("dialog")).toHaveTextContent("The aliases cannot change after this.");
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
    expect(screen.getByRole("dialog")).toHaveTextContent("gives its users new, empty folders");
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
