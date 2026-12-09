import { describe, expect, it } from "vitest";
import { isPlayPath, safeNext } from "./safeNext";

describe("safeNext", () => {
  it.each(["/app", "/app/library?q=a#b", "/play", "/play/session/1?x=%2F"])("accepts %s", (next) => {
    expect(safeNext(next)).toBe(next);
  });

  it.each([
    null,
    "",
    "app",
    "https://evil.example/app",
    `${window.location.origin}/app`,
    "javascript:alert(1)",
    "//evil.example/app",
    "/\\evil.example/app",
    "/\t/evil.example/app",
    "/",
    "/admin",
    "/login",
    "/apps",
    "/playground",
    "/play.html",
    "/app/../admin",
    "/play/%2e%2e/admin",
    "/app/..%2fadmin",
    "/app/..%5Cadmin",
    "/app/..\\..\\admin",
    "//[",
    "//[::1",
    "/\\[",
    "//:80/app",
  ])("rejects %j", (next) => {
    expect(safeNext(next)).toBeNull();
  });

  it("knows which targets need a document navigation", () => {
    expect(["/play", "/play/a", "/play?x=1", "/play#x"].every(isPlayPath)).toBe(true);
    expect(["/app", "/app/play", "/playground"].some(isPlayPath)).toBe(false);
  });
});
