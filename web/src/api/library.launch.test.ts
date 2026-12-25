import { afterEach, describe, expect, it, vi } from "vitest";
import { launchSession } from "./library";

afterEach(() => vi.unstubAllGlobals());

describe("launchSession", () => {
  const answer = () => new Response(JSON.stringify({ session: { id: "s-1" } }), { status: 201 });

  it("sends the idempotency key as the Idempotency-Key header, not in the body", async () => {
    const fetchMock = vi.fn().mockResolvedValue(answer());
    vi.stubGlobal("fetch", fetchMock);
    await launchSession("tok", { app_id: "app-1" }, undefined, "0f8fad5b-d9cb-469f-a165-70867728950e");
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toMatch(/\/sessions$/);
    expect(init.headers["Idempotency-Key"]).toBe("0f8fad5b-d9cb-469f-a165-70867728950e");
    expect(JSON.parse(init.body)).toEqual({ app_id: "app-1" });
  });

  it("sends no such header without a key", async () => {
    const fetchMock = vi.fn().mockResolvedValue(answer());
    vi.stubGlobal("fetch", fetchMock);
    await launchSession("tok", { app_id: "app-1" });
    expect(fetchMock.mock.calls[0][1].headers).not.toHaveProperty("Idempotency-Key");
  });
});
