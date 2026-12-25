import { describe, expect, it } from "vitest";
import { findUnpairedBackdropFilters } from "./backdropFilterCheck";

describe("findUnpairedBackdropFilters", () => {
  it("accepts rules that emit both backdrop-filter forms in either order", () => {
    const css = [
      ".hud{-webkit-backdrop-filter:blur(22px) saturate(150%);backdrop-filter:blur(22px) saturate(150%)}",
      ".card{backdrop-filter:blur(24px);-webkit-backdrop-filter:blur(24px);color:var(--text)}",
      ".plain{color:var(--text);background:var(--surf-panel)}",
    ].join("");
    expect(findUnpairedBackdropFilters(css)).toEqual([]);
  });

  it("reports a rule with only -webkit-backdrop-filter and names its selector", () => {
    const css = ".card{background:var(--surf-panel);-webkit-backdrop-filter:blur(24px)}";
    expect(findUnpairedBackdropFilters(css)).toEqual([
      { selector: ".card", missing: "backdrop-filter" },
    ]);
  });

  it("reports a rule with only unprefixed backdrop-filter and names its selector", () => {
    const css = ".modal{backdrop-filter:blur(28px);border:1px solid var(--line)}";
    expect(findUnpairedBackdropFilters(css)).toEqual([
      { selector: ".modal", missing: "-webkit-backdrop-filter" },
    ]);
  });

  it("checks rules nested inside @media and reports the inner selector", () => {
    const css =
      "@media (max-width:820px){.rail-scrim{-webkit-backdrop-filter:blur(3px)}" +
      ".tabbar{-webkit-backdrop-filter:blur(26px);backdrop-filter:blur(26px)}}";
    expect(findUnpairedBackdropFilters(css)).toEqual([
      { selector: ".rail-scrim", missing: "backdrop-filter" },
    ]);
  });

  it("ignores comments, @supports preludes, custom properties, and semicolons inside url()/strings", () => {
    const css = [
      "/* .fake{-webkit-backdrop-filter:blur(10px)} */",
      "@supports (backdrop-filter: blur(1px)){.ok{background:url(data:image/svg+xml;utf8,<svg/>);content:\"backdrop-filter:blur(1px);}\";--backdrop-filter:blur(4px);-webkit-backdrop-filter:blur(8px);backdrop-filter:blur(8px)}}",
    ].join("");
    expect(findUnpairedBackdropFilters(css)).toEqual([]);
  });

  // Each case below holds the ONLY occurrence of the word in its rule, so it
  // fails if the scanner stops skipping strings or matching names exactly.
  it("does not count a property name inside a string", () => {
    expect(findUnpairedBackdropFilters('.x{content:"a;-webkit-backdrop-filter:blur(1px)"}')).toEqual([]);
  });

  it("does not count a custom property as backdrop-filter", () => {
    expect(findUnpairedBackdropFilters(".x{--backdrop-filter:blur(4px);-webkit-backdrop-filter:blur(8px)}")).toEqual([
      { selector: ".x", missing: "backdrop-filter" },
    ]);
  });

  it("reports every unpaired rule across a stylesheet", () => {
    const css =
      ".a{-webkit-backdrop-filter:blur(14px)}" +
      ".b{-webkit-backdrop-filter:none;backdrop-filter:none}" +
      ".c{backdrop-filter:blur(10px)}";
    expect(findUnpairedBackdropFilters(css)).toEqual([
      { selector: ".a", missing: "backdrop-filter" },
      { selector: ".c", missing: "-webkit-backdrop-filter" },
    ]);
  });
});
