// `GET /v1/apps` cursor pagination — listApps (#1823).

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiError } from "./client";
import { listApps } from "./library";
import { MAX_CURSOR_PAGES, PartialLoadError } from "./paginate";
import type { App, AppsResponse } from "./types";

const realFetch = globalThis.fetch;

beforeEach(() => {
  globalThis.fetch = vi.fn() as unknown as typeof fetch;
});

afterEach(() => {
  globalThis.fetch = realFetch;
  vi.restoreAllMocks();
});

const mockFetch = () => vi.mocked(globalThis.fetch);

function makeApp(index: number): App {
  return {
    id: `app-${String(index).padStart(4, "0")}`,
    name: `App ${index}`,
  } as App;
}

function jsonPage(items: App[], nextCursor: string | null): Response {
  return new Response(JSON.stringify({ items, next_cursor: nextCursor }), {
    status: 200,
    headers: { "Content-Type": "application/json" },
  });
}

describe("listApps", () => {
  it("follows next_cursor across 3 pages (120 apps) and returns every item in order", async () => {
    const all = Array.from({ length: 120 }, (_, i) => makeApp(i));
    mockFetch()
      .mockResolvedValueOnce(jsonPage(all.slice(0, 50), "50"))
      .mockResolvedValueOnce(jsonPage(all.slice(50, 100), "100"))
      .mockResolvedValueOnce(jsonPage(all.slice(100, 120), null));

    const res = await listApps("tok");

    expect(res.next_cursor).toBeNull();
    expect(res.items).toHaveLength(120);
    expect(res.items.map((a) => a.id)).toEqual(all.map((a) => a.id));
    expect(mockFetch().mock.calls.map((c) => c[0])).toEqual([
      "/v1/apps",
      "/v1/apps?cursor=50",
      "/v1/apps?cursor=100",
    ]);
    const headers = (mockFetch().mock.calls[0][1] as RequestInit).headers as Record<string, string>;
    expect(headers.Authorization).toBe("Bearer tok");
  });

  it("URL-encodes next_cursor values", async () => {
    mockFetch()
      .mockResolvedValueOnce(jsonPage([makeApp(1)], "a/b&c=1"))
      .mockResolvedValueOnce(jsonPage([makeApp(2)], null));

    const res = await listApps("tok");

    expect(res.items.map((a) => a.id)).toEqual(["app-0001", "app-0002"]);
    expect(mockFetch().mock.calls.map((c) => c[0])).toEqual([
      "/v1/apps",
      "/v1/apps?cursor=a%2Fb%26c%3D1",
    ]);
  });

  it("deduplicates apps that shift across page boundaries by id", async () => {
    mockFetch()
      .mockResolvedValueOnce(jsonPage([makeApp(1), makeApp(2), makeApp(3)], "3"))
      .mockResolvedValueOnce(jsonPage([makeApp(2), makeApp(3), makeApp(4)], null));

    const res = await listApps("tok");

    expect(res.items.map((a) => a.id)).toEqual([
      "app-0001",
      "app-0002",
      "app-0003",
      "app-0004",
    ]);
  });

  it("stops when the server returns a repeated cursor instead of looping", async () => {
    mockFetch()
      .mockResolvedValueOnce(jsonPage([makeApp(1)], "50"))
      .mockResolvedValueOnce(jsonPage([makeApp(2)], "50"));

    const res = await listApps("tok");

    expect(mockFetch()).toHaveBeenCalledTimes(2);
    expect(res.items.map((a) => a.id)).toEqual(["app-0001", "app-0002"]);
    expect(res.next_cursor).toBeNull();
  });

  it("stops on a multi-step cursor cycle", async () => {
    mockFetch()
      .mockResolvedValueOnce(jsonPage([makeApp(1)], "c1"))
      .mockResolvedValueOnce(jsonPage([makeApp(2)], "c2"))
      .mockResolvedValueOnce(jsonPage([makeApp(3)], "c1"));

    const res = await listApps("tok");

    expect(mockFetch()).toHaveBeenCalledTimes(3);
    expect(res.items.map((a) => a.id)).toEqual(["app-0001", "app-0002", "app-0003"]);
  });

  it("caps sequential fetches at MAX_CURSOR_PAGES, warns, and returns loaded items", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    let n = 0;
    mockFetch().mockImplementation(async () => {
      n++;
      return jsonPage([makeApp(n)], String(n * 50));
    });

    const res = await listApps("tok");

    expect(mockFetch()).toHaveBeenCalledTimes(MAX_CURSOR_PAGES);
    expect(res.items).toHaveLength(MAX_CURSOR_PAGES);
    expect(res.next_cursor).toBeNull();
    expect(warn).toHaveBeenCalledTimes(1);
    expect(warn.mock.calls[0][0]).toContain(String(MAX_CURSOR_PAGES));
  });

  it("throws the raw error when page 1 fails", async () => {
    mockFetch().mockResolvedValueOnce(
      new Response(JSON.stringify({ error: { code: "internal", message: "db down" } }), {
        status: 500,
      }),
    );

    const err = await listApps("tok").catch((e: unknown) => e);

    expect(err).toBeInstanceOf(ApiError);
    expect(err).not.toBeInstanceOf(PartialLoadError);
    expect((err as ApiError).message).toBe("db down");
  });

  it("throws PartialLoadError with page-1 items and raw cause when page 2 fails", async () => {
    const page1 = [makeApp(1), makeApp(2)];
    mockFetch()
      .mockResolvedValueOnce(jsonPage(page1, "50"))
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ error: { code: "internal", message: "page 2 failed" } }), {
          status: 500,
        }),
      );

    const err = await listApps("tok").catch((e: unknown) => e);

    expect(err).toBeInstanceOf(PartialLoadError);
    const partial = err as PartialLoadError<AppsResponse>;
    expect(partial.data.items.map((a) => a.id)).toEqual(["app-0001", "app-0002"]);
    expect(partial.data.next_cursor).toBeNull();
    expect(partial.cause).toBeInstanceOf(ApiError);
    expect((partial.cause as ApiError).message).toBe("page 2 failed");
  });

  it("stops paging once the caller aborts, and hands the signal to every page", async () => {
    const ctrl = new AbortController();
    mockFetch().mockImplementation(async () => {
      if (mockFetch().mock.calls.length === 2) ctrl.abort();
      return jsonPage([makeApp(mockFetch().mock.calls.length)], String(mockFetch().mock.calls.length));
    });

    const err = await listApps("tok", ctrl.signal).catch((e: unknown) => e);

    expect(mockFetch()).toHaveBeenCalledTimes(2);
    expect(mockFetch().mock.calls.map((c) => (c[1] as RequestInit).signal)).toEqual([ctrl.signal, ctrl.signal]);
    expect(err).toMatchObject({ name: "AbortError" });
  });

  it("does not pass an abort in flight off as a partial load", async () => {
    const ctrl = new AbortController();
    mockFetch()
      .mockResolvedValueOnce(jsonPage([makeApp(1)], "50"))
      .mockImplementationOnce(async () => {
        ctrl.abort();
        throw ctrl.signal.reason;
      });

    const err = await listApps("tok", ctrl.signal).catch((e: unknown) => e);

    expect(err).not.toBeInstanceOf(PartialLoadError);
    expect(err).toMatchObject({ name: "AbortError" });
  });
});
