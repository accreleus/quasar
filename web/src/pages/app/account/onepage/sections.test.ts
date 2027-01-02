import { describe, expect, it } from "vitest";
import { onePageRail, ONE_PAGE_SECTIONS, sectionForPath } from "./sections";

describe("one-page account sections", () => {
  it("lands an old link on its section, and one with no section left on the page itself", () => {
    expect(sectionForPath("/app/account/security")).toBe("password");
    expect(sectionForPath("/app/account/appearance")).toBeNull();
  });

  it("puts Region after Stream quality, on its own path", () => {
    const ids = ONE_PAGE_SECTIONS.map((s) => s.id);
    expect(ids.indexOf("region")).toBe(ids.indexOf("streaming") + 1);
    expect(sectionForPath("/app/account/region")).toBe("region");
  });

  it("the rail lights the profile row on the bare account path", () => {
    const profile = onePageRail()[0].items.find((i) => i.id === "profile");
    expect(profile?.match?.("/app/account")).toBe(true);
  });
});
