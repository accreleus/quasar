// Query-string building for the UI v3 admin filters. These helpers are the only
// place a filter becomes a URL, and the rule they encode is that an absent
// filter is an absent parameter — an empty one is a value the server would have
// to interpret.

import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./client")>();
  return { ...actual, apiFetch: vi.fn() };
});

import { ApiError, apiFetch } from "./client";
import * as adminApi from "./admin";
import { MAX_CURSOR_PAGES, PartialLoadError } from "./paginate";

const mockFetch = vi.mocked(apiFetch);

beforeEach(() => {
  mockFetch.mockReset();
  mockFetch.mockResolvedValue(undefined as never);
});

/** The path the client asked for. */
function calledPath(): string {
  return mockFetch.mock.calls[0][0] as string;
}

describe("listAllSessions", () => {
  it("sends ?state= when asked", async () => {
    await adminApi.listAllSessions("tok", undefined, { state: "active" });
    expect(calledPath()).toBe("/admin/sessions?state=active");
  });

  it("sends no query at all with no arguments — the pre-amendment request", async () => {
    await adminApi.listAllSessions("tok");
    expect(calledPath()).toBe("/admin/sessions");
  });

  it("keeps the existing cursor call site working, and composes with state", async () => {
    await adminApi.listAllSessions("tok", "100");
    expect(calledPath()).toBe("/admin/sessions?cursor=100");

    mockFetch.mockReset();
    mockFetch.mockResolvedValue(undefined as never);
    await adminApi.listAllSessions("tok", "100", { state: "failed", limit: 25 });
    expect(calledPath()).toBe("/admin/sessions?cursor=100&state=failed&limit=25");
  });
});

describe("listAllAdminApps & listAdminApps", () => {
  it("follows next_cursor across 3 pages (120 apps) in order", async () => {
    const all = Array.from({ length: 120 }, (_, i) => ({ id: `app-${i}` }));
    mockFetch
      .mockResolvedValueOnce({ items: all.slice(0, 50), next_cursor: "50" } as never)
      .mockResolvedValueOnce({ items: all.slice(50, 100), next_cursor: "100" } as never)
      .mockResolvedValueOnce({ items: all.slice(100, 120), next_cursor: null } as never);
    const res = await adminApi.listAdminApps("tok");
    expect(res.next_cursor).toBeNull();
    expect(res.items.map((a) => a.id)).toEqual(all.map((a) => a.id));
    expect(mockFetch.mock.calls.map((c) => c[0])).toEqual([
      "/admin/apps",
      "/admin/apps?cursor=50",
      "/admin/apps?cursor=100",
    ]);
  });

  it("listAllAdminApps follows next_cursor, deduplicates, stops on repeat, caps, and keeps partial data on page-2 error", async () => {
    mockFetch
      .mockResolvedValueOnce({ items: [{ id: "a" }, { id: "b" }], next_cursor: "50" } as never)
      .mockResolvedValueOnce({ items: [{ id: "b" }, { id: "c" }], next_cursor: "50" } as never);
    const apps = await adminApi.listAllAdminApps("tok");
    expect(apps.map((a) => a.id)).toEqual(["a", "b", "c"]);
    expect(mockFetch.mock.calls.map((c) => c[0])).toEqual(["/admin/apps", "/admin/apps?cursor=50"]);

    mockFetch.mockReset();
    const cause = new ApiError(500, "internal", "boom");
    mockFetch
      .mockResolvedValueOnce({ items: [{ id: "a" }], next_cursor: "50" } as never)
      .mockRejectedValueOnce(cause);
    const err = await adminApi.listAllAdminApps("tok").catch((e: unknown) => e);
    expect(err).toBeInstanceOf(PartialLoadError);
    expect((err as PartialLoadError<Array<{ id: string }>>).data.map((a) => a.id)).toEqual(["a"]);
    expect((err as PartialLoadError).cause).toBe(cause);

    mockFetch.mockReset();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    let n = 0;
    mockFetch.mockImplementation(async () => ({ items: [{ id: `a-${++n}` }], next_cursor: String(n) }) as never);
    const capped = await adminApi.listAllAdminApps("tok");
    expect(capped).toHaveLength(MAX_CURSOR_PAGES);
    expect(warn).toHaveBeenCalledTimes(1);
    warn.mockRestore();
  });

  it("listAdminApps with an explicit cursor fetches only that single page", async () => {
    mockFetch.mockResolvedValueOnce({ items: [{ id: "a" }], next_cursor: "100" } as never);
    const page = await adminApi.listAdminApps("tok", "50");
    expect(page.next_cursor).toBe("100");
    expect(mockFetch.mock.calls.map((c) => c[0])).toEqual(["/admin/apps?cursor=50"]);
  });
});

describe("listUsers", () => {
  it("follows next_cursor across 3 pages (120 users) and deduplicates", async () => {
    const all = Array.from({ length: 120 }, (_, i) => ({ id: `u-${i}` }));
    mockFetch
      .mockResolvedValueOnce({ items: all.slice(0, 50), next_cursor: "50" } as never)
      .mockResolvedValueOnce({ items: [all[49], ...all.slice(50, 100)], next_cursor: "100" } as never)
      .mockResolvedValueOnce({ items: all.slice(100, 120), next_cursor: null } as never);
    const res = await adminApi.listUsers("tok");
    expect(res.next_cursor).toBeNull();
    expect(res.items.map((u) => u.id)).toEqual(all.map((u) => u.id));
    expect(mockFetch.mock.calls.map((c) => c[0])).toEqual([
      "/users",
      "/users?cursor=50",
      "/users?cursor=100",
    ]);
  });

  it("stops on repeated cursor and throws PartialLoadError on page-2 failure", async () => {
    mockFetch
      .mockResolvedValueOnce({ items: [{ id: "u-1" }], next_cursor: "50" } as never)
      .mockResolvedValueOnce({ items: [{ id: "u-2" }], next_cursor: "50" } as never);
    const res = await adminApi.listUsers("tok");
    expect(res.items.map((u) => u.id)).toEqual(["u-1", "u-2"]);

    mockFetch.mockReset();
    const cause = new ApiError(500, "internal", "users page 2 failed");
    mockFetch
      .mockResolvedValueOnce({ items: [{ id: "u-1" }], next_cursor: "50" } as never)
      .mockRejectedValueOnce(cause);
    const err = await adminApi.listUsers("tok").catch((e: unknown) => e);
    expect(err).toBeInstanceOf(PartialLoadError);
    expect((err as PartialLoadError<{ items: Array<{ id: string }> }>).data.items.map((u) => u.id)).toEqual(["u-1"]);
    expect((err as PartialLoadError).cause).toBe(cause);
  });
});

describe("listAdminHomes", () => {
  it("follows next_cursor across 3 pages (120 homes) while preserving filters", async () => {
    const all = Array.from({ length: 120 }, (_, i) => ({ id: `h-${i}` }));
    mockFetch
      .mockResolvedValueOnce({ items: all.slice(0, 50), next_cursor: "50" } as never)
      .mockResolvedValueOnce({ items: [all[49], ...all.slice(50, 100)], next_cursor: "100" } as never)
      .mockResolvedValueOnce({ items: all.slice(100, 120), next_cursor: null } as never);
    const res = await adminApi.listAdminHomes("tok", { userId: "u1", pendingGc: true });
    expect(res.next_cursor).toBeNull();
    expect(res.items.map((h) => h.id)).toEqual(all.map((h) => h.id));
    expect(mockFetch.mock.calls.map((c) => c[0])).toEqual([
      "/admin/storage/homes?user_id=u1&pending_gc=true",
      "/admin/storage/homes?user_id=u1&pending_gc=true&cursor=50",
      "/admin/storage/homes?user_id=u1&pending_gc=true&cursor=100",
    ]);
  });

  it("stops on repeated cursor and throws PartialLoadError on page-2 failure", async () => {
    mockFetch
      .mockResolvedValueOnce({ items: [{ id: "h-1" }], next_cursor: "50" } as never)
      .mockResolvedValueOnce({ items: [{ id: "h-2" }], next_cursor: "50" } as never);
    const res = await adminApi.listAdminHomes("tok");
    expect(res.items.map((h) => h.id)).toEqual(["h-1", "h-2"]);

    mockFetch.mockReset();
    const cause = new ApiError(500, "internal", "homes page 2 failed");
    mockFetch
      .mockResolvedValueOnce({ items: [{ id: "h-1" }], next_cursor: "50" } as never)
      .mockRejectedValueOnce(cause);
    const err = await adminApi.listAdminHomes("tok").catch((e: unknown) => e);
    expect(err).toBeInstanceOf(PartialLoadError);
    expect((err as PartialLoadError<{ items: Array<{ id: string }> }>).data.items.map((h) => h.id)).toEqual(["h-1"]);
    expect((err as PartialLoadError).cause).toBe(cause);
  });
});

describe("listHosts & listAllHosts", () => {
  it("follows next_cursor across 3 pages (120 hosts) and deduplicates", async () => {
    const all = Array.from({ length: 120 }, (_, i) => ({ id: `host-${i}` }));
    mockFetch
      .mockResolvedValueOnce({ items: all.slice(0, 50), next_cursor: "50" } as never)
      .mockResolvedValueOnce({ items: [all[49], ...all.slice(50, 100)], next_cursor: "100" } as never)
      .mockResolvedValueOnce({ items: all.slice(100, 120), next_cursor: null } as never);
    const res = await adminApi.listHosts("tok");
    expect(res.next_cursor).toBeNull();
    expect(res.items.map((h) => h.id)).toEqual(all.map((h) => h.id));
    expect(mockFetch.mock.calls.map((c) => c[0])).toEqual([
      "/hosts",
      "/hosts?cursor=50",
      "/hosts?cursor=100",
    ]);
  });

  it("listAllHosts stops on repeated cursor and throws PartialLoadError on page-2 failure", async () => {
    mockFetch
      .mockResolvedValueOnce({ items: [{ id: "host-1" }], next_cursor: "50" } as never)
      .mockResolvedValueOnce({ items: [{ id: "host-2" }], next_cursor: "50" } as never);
    const hosts = await adminApi.listAllHosts("tok");
    expect(hosts.map((h) => h.id)).toEqual(["host-1", "host-2"]);

    mockFetch.mockReset();
    const cause = new ApiError(500, "internal", "hosts page 2 failed");
    mockFetch
      .mockResolvedValueOnce({ items: [{ id: "host-1" }], next_cursor: "50" } as never)
      .mockRejectedValueOnce(cause);
    const err = await adminApi.listAllHosts("tok").catch((e: unknown) => e);
    expect(err).toBeInstanceOf(PartialLoadError);
    expect((err as PartialLoadError<Array<{ id: string }>>).data.map((h) => h.id)).toEqual(["host-1"]);
    expect((err as PartialLoadError).cause).toBe(cause);
  });
});

describe("listAdminActivity", () => {
  it("encodes every filter and omits the undefined ones", async () => {
    await adminApi.listAdminActivity("tok", {
      action: "user.",
      since: "2026-08-01T00:00:00Z",
      q: "devon",
    });
    const url = new URL(calledPath(), "https://example.test");
    expect(url.pathname).toBe("/admin/activity");
    expect(url.searchParams.get("action")).toBe("user.");
    expect(url.searchParams.get("since")).toBe("2026-08-01T00:00:00Z");
    expect(url.searchParams.get("q")).toBe("devon");
    expect(url.searchParams.has("cursor")).toBe(false);
    expect(url.searchParams.has("actor_user_id")).toBe(false);
    expect(url.searchParams.has("target_type")).toBe(false);
  });

  it("maps the camelCase options onto the wire's snake_case names", async () => {
    await adminApi.listAdminActivity("tok", {
      actorUserId: "11111111-1111-4111-8111-111111111111",
      targetType: "session",
    });
    const url = new URL(calledPath(), "https://example.test");
    expect(url.searchParams.get("actor_user_id")).toBe("11111111-1111-4111-8111-111111111111");
    expect(url.searchParams.get("target_type")).toBe("session");
  });

  it("pages through the cursor field, as Audit.tsx passes it", async () => {
    await adminApi.listAdminActivity("tok", { cursor: 412 });
    expect(calledPath()).toBe("/admin/activity?cursor=412");
  });

  it("sends no query with no arguments", async () => {
    await adminApi.listAdminActivity("tok");
    expect(calledPath()).toBe("/admin/activity");
  });

  it("escapes a value that would otherwise break the query string", async () => {
    await adminApi.listAdminActivity("tok", { q: "a&b=c d" });
    const url = new URL(calledPath(), "https://example.test");
    expect(url.searchParams.get("q")).toBe("a&b=c d");
  });
});

describe("listInvites", () => {
  it("sends ?state=pending when asked and nothing otherwise", async () => {
    await adminApi.listInvites("tok", { state: "pending" });
    expect(calledPath()).toBe("/admin/invites?state=pending");

    mockFetch.mockReset();
    mockFetch.mockResolvedValue(undefined as never);
    await adminApi.listInvites("tok");
    expect(calledPath()).toBe("/admin/invites");
  });
});

describe("cancelling a paged read", () => {
  const reads: [string, (signal: AbortSignal) => Promise<unknown>][] = [
    ["listAdminApps", (s) => adminApi.listAdminApps("tok", undefined, s)],
    ["listAllAdminApps", (s) => adminApi.listAllAdminApps("tok", s)],
    ["listAllHosts", (s) => adminApi.listAllHosts("tok", s)],
    ["listHosts", (s) => adminApi.listHosts("tok", undefined, s)],
    ["listUsers", (s) => adminApi.listUsers("tok", undefined, s)],
    ["listAdminHomes", (s) => adminApi.listAdminHomes("tok", {}, s)],
  ];

  it.each(reads)("%s fetches no further page after an abort", async (_name, read) => {
    const ctrl = new AbortController();
    let page = 0;
    mockFetch.mockImplementation(async () => {
      if (++page === 1) ctrl.abort();
      return { items: [{ id: `row-${page}` }], next_cursor: page < 5 ? String(page) : null };
    });

    await expect(read(ctrl.signal)).rejects.toMatchObject({ name: "AbortError" });
    expect(mockFetch).toHaveBeenCalledTimes(1);
    expect(mockFetch.mock.calls[0][1]?.signal).toBe(ctrl.signal);
  });
});

describe("library drives", () => {
  const body = { name: "n", app_id: "a", host_id: "h", host_path: "/mnt/d", container_path: "/mnt/g", enabled: true };
  const base = "/admin/library-drives";
  const calls: [string, () => Promise<unknown>, string, Record<string, unknown>][] = [
    ["list", () => adminApi.listLibraryDrives("tok"), base, {}],
    ["create", () => adminApi.createLibraryDrive("tok", body), base, { method: "POST", body }],
    ["update", () => adminApi.updateLibraryDrive("tok", "d1", { enabled: false }), `${base}/d1`, { method: "PATCH", body: { enabled: false } }],
    ["retire", () => adminApi.retireLibraryDrive("tok", "d1"), `${base}/d1`, { method: "DELETE" }],
    ["release", () => adminApi.releaseLibraryDrive("tok", "d1"), `${base}/d1/release`, { method: "POST" }],
    [
      "assign",
      () => adminApi.setLibraryDriveAssignments("tok", "d1", [{ subject_type: "all" }]),
      `${base}/d1/assignments`,
      { method: "PUT", body: { subjects: [{ subject_type: "all" }] } },
    ],
    ["folders", () => adminApi.listLibraryDriveFolders("tok", "d1"), `${base}/d1/folders`, {}],
  ];

  it.each(calls)("%s asks the route the contract names", async (_name, call, path, options) => {
    await call();
    expect(mockFetch).toHaveBeenCalledWith(path, { ...options, token: "tok" });
  });
});
