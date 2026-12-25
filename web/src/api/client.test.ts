// Tests for apiFetch's response handling — in particular bodyless 2xx.
//
// WHY: DELETE /v1/admin/storage/homes/{id} answers 202 Accepted with NO body
// (control-plane/internal/storage/handler.go). apiFetch only ever special-cased
// 204, so every other bodyless success fell through to `res.json()`, which
// throws SyntaxError on an empty body. The thrown error is not an ApiError, so
// fleet/StorageTab's catch reported the literal "tombstone failed" — for a request
// the server had actually accepted. The operator saw a red error and clicked
// Tombstone six times; the server returned 202 every time.
//
// The fix keys off an empty body rather than a status allowlist, so the next
// endpoint that returns a bodyless 200/202/205 does not reintroduce this.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { apiFetch, ApiError } from "./client";

const realFetch = globalThis.fetch;

function respond(status: number, body: string, headers: Record<string, string> = {}) {
  return new Response(body === "" ? null : body, { status, headers });
}

beforeEach(() => {
  globalThis.fetch = vi.fn() as unknown as typeof fetch;
});

afterEach(() => {
  globalThis.fetch = realFetch;
  vi.clearAllMocks();
});

const mock = () => vi.mocked(globalThis.fetch);

describe("apiFetch — bodyless success responses", () => {
  it("resolves undefined on 202 with an empty body (the tombstone case)", async () => {
    mock().mockResolvedValueOnce(respond(202, ""));
    await expect(
      apiFetch<void>("/admin/storage/homes/abc", { method: "DELETE", token: "t" }),
    ).resolves.toBeUndefined();
  });

  it("resolves undefined on 204", async () => {
    mock().mockResolvedValueOnce(respond(204, ""));
    await expect(apiFetch<void>("/apps/abc", { method: "DELETE", token: "t" })).resolves.toBeUndefined();
  });

  it("resolves undefined on a bodyless 200", async () => {
    mock().mockResolvedValueOnce(respond(200, ""));
    await expect(apiFetch<void>("/whatever", { token: "t" })).resolves.toBeUndefined();
  });

  it("still parses a 202 that DOES carry a body", async () => {
    // DELETE /v1/sessions/{id} answers 202 with the session envelope.
    mock().mockResolvedValueOnce(
      respond(202, JSON.stringify({ session: { id: "s1", state: "stopping" } })),
    );
    const out = await apiFetch<{ session: { id: string; state: string } }>("/sessions/s1", {
      method: "DELETE",
      token: "t",
    });
    expect(out.session).toEqual({ id: "s1", state: "stopping" });
  });

  it("still parses a normal 200 JSON body", async () => {
    mock().mockResolvedValueOnce(respond(200, JSON.stringify({ items: [1, 2] })));
    await expect(apiFetch<{ items: number[] }>("/apps", { token: "t" })).resolves.toEqual({
      items: [1, 2],
    });
  });
});

describe("apiFetch — errors still surface as ApiError", () => {
  it("maps a JSON error envelope to ApiError with its code", async () => {
    mock().mockResolvedValueOnce(
      respond(409, JSON.stringify({ error: { code: "home_in_use", message: "in use" } })),
    );
    await expect(apiFetch("/admin/storage/homes/abc", { method: "DELETE", token: "t" })).rejects.toThrow(
      ApiError,
    );
  });

  it("carries the error code so callers can branch without string-matching", async () => {
    mock().mockResolvedValueOnce(
      respond(409, JSON.stringify({ error: { code: "home_in_use", message: "in use" } })),
    );
    const err = await apiFetch("/admin/storage/homes/abc", { method: "DELETE", token: "t" }).catch(
      (e: unknown) => e,
    );
    expect(err).toBeInstanceOf(ApiError);
    expect((err as ApiError).code).toBe("home_in_use");
    expect((err as ApiError).status).toBe(409);
  });

  // A bodyless error must NOT become a silent success.
  it("still throws on a bodyless 500", async () => {
    mock().mockResolvedValueOnce(respond(500, ""));
    await expect(apiFetch("/apps", { token: "t" })).rejects.toThrow(ApiError);
  });
});

describe("apiFetch — error.reason (#602)", () => {
  it("reads error.reason into ApiError.reason", async () => {
    mock().mockResolvedValueOnce(
      respond(503, JSON.stringify({ error: { code: "no_host_available", reason: "home_host_unavailable", message: "m" } })),
    );
    const err = await apiFetch("/sessions", { method: "POST", token: "t" }).catch((e: unknown) => e);
    expect((err as ApiError).reason).toBe("home_host_unavailable");
  });
});

// #494 — 503 capacity_exhausted carries Retry-After so a client can retry on
// the server's own timing instead of guessing (see AppHomeNext.tsx launchApp
// / capacityRetry.ts for what consumes this).
describe("apiFetch — Retry-After (#494)", () => {
  it("parses Retry-After into ApiError.retryAfterSeconds", async () => {
    mock().mockResolvedValueOnce(
      respond(503, JSON.stringify({ error: { code: "capacity_exhausted", message: "full" } }), {
        "Retry-After": "5",
      }),
    );
    const err = await apiFetch("/sessions", { method: "POST", token: "t" }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ApiError);
    expect((err as ApiError).code).toBe("capacity_exhausted");
    expect((err as ApiError).retryAfterSeconds).toBe(5);
  });

  it("leaves retryAfterSeconds undefined when the header is absent", async () => {
    mock().mockResolvedValueOnce(
      respond(503, JSON.stringify({ error: { code: "no_host_available", message: "offline" } })),
    );
    const err = await apiFetch("/sessions", { method: "POST", token: "t" }).catch((e: unknown) => e);
    expect((err as ApiError).retryAfterSeconds).toBeUndefined();
  });

  it("ignores a malformed Retry-After rather than surfacing NaN", async () => {
    mock().mockResolvedValueOnce(
      respond(503, JSON.stringify({ error: { code: "capacity_exhausted", message: "full" } }), {
        "Retry-After": "not-a-number",
      }),
    );
    const err = await apiFetch("/sessions", { method: "POST", token: "t" }).catch((e: unknown) => e);
    expect((err as ApiError).retryAfterSeconds).toBeUndefined();
  });
});

/** What `fetch` and a body read do with their signal: nothing, until it aborts. */
function hangUntilAborted(signal: AbortSignal | null | undefined): Promise<never> {
  return new Promise((_, reject) => {
    if (signal?.aborted) reject(signal.reason);
    signal?.addEventListener("abort", () => reject(signal?.reason));
  });
}

describe("apiFetch — timeoutMs (#1854)", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  /** The request's rejection, and whether it has come yet. */
  function track(request: Promise<unknown>) {
    const settled = vi.fn();
    const error = request.then(
      () => undefined,
      (e: unknown) => {
        settled();
        return e;
      },
    );
    return { settled, error };
  }

  it("rejects like a lost network when the headers never arrive", async () => {
    mock().mockImplementation((_url, init) => hangUntilAborted(init?.signal));
    const { settled, error } = track(apiFetch("/sessions/s1", { token: "t", timeoutMs: 10_000 }));
    await vi.advanceTimersByTimeAsync(9_999);
    expect(settled).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    // webTransportRuntime retries a TypeError, and leaves WebTransport on an AbortError.
    expect(await error).toBeInstanceOf(TypeError);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("covers a body that never finishes", async () => {
    mock().mockImplementation(async (_url, init) => {
      return { ok: true, status: 200, text: () => hangUntilAborted(init?.signal) } as unknown as Response;
    });
    const { settled, error } = track(apiFetch("/sessions/s1", { token: "t", timeoutMs: 10_000 }));
    await vi.advanceTimersByTimeAsync(9_999);
    expect(settled).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(await error).toBeInstanceOf(TypeError);
  });

  it("keeps the status of a refusal whose body never finishes", async () => {
    mock().mockImplementation(async (_url, init) => {
      return {
        ok: false,
        status: 409,
        statusText: "Conflict",
        headers: new Headers(),
        json: () => hangUntilAborted(init?.signal),
      } as unknown as Response;
    });
    const { error } = track(apiFetch("/sessions/s1/signaling-token", { method: "POST", token: "t", timeoutMs: 10_000 }));
    await vi.advanceTimersByTimeAsync(10_000);
    const err = await error;
    expect(err).toBeInstanceOf(ApiError);
    expect((err as ApiError).status).toBe(409);
  });

  it.each(["before", "during"])("a caller's abort %s the request stays an abort", async (when) => {
    mock().mockImplementation((_url, init) => hangUntilAborted(init?.signal));
    const caller = new AbortController();
    if (when === "before") caller.abort();
    const { error } = track(apiFetch("/me/home-layout", { token: "t", timeoutMs: 10_000, signal: caller.signal }));
    await vi.advanceTimersByTimeAsync(when === "before" ? 0 : 5_000);
    caller.abort();
    const err = await error;
    expect(err).toBe(caller.signal.reason);
    expect((err as Error).name).toBe("AbortError");
    expect(vi.getTimerCount()).toBe(0);
  });

  it("leaves no timer behind a normal answer", async () => {
    mock().mockResolvedValueOnce({ ok: true, status: 200, text: async () => '{"items":[1]}' } as unknown as Response);
    await expect(apiFetch("/apps", { token: "t", timeoutMs: 10_000 })).resolves.toEqual({ items: [1] });
    expect(vi.getTimerCount()).toBe(0);
  });

  it("sets no limit unless asked", async () => {
    mock().mockImplementation((_url, init) => hangUntilAborted(init?.signal));
    const caller = new AbortController();
    void apiFetch("/apps", { token: "t", signal: caller.signal }).catch(() => undefined);
    expect(vi.getTimerCount()).toBe(0);
    expect(mock().mock.calls[0][1]?.signal).toBe(caller.signal);
  });
});
