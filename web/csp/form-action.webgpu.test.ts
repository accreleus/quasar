// The control plane's page policy carries `form-action 'none'` (#1149), so markup injected into
// a page cannot post a typed password elsewhere. No WebGPU here: the name puts this file in the
// job that has a headless Chromium. Outside src/ because `vitest/browser` brings its own
// jest-dom matcher types, which must stay out of the app's type program.
import { describe, expect, it } from "vitest";
import { commands } from "vitest/browser";

declare module "vitest/browser" {
  interface BrowserCommands {
    formPost: (path: string, formAction: boolean) => Promise<{ posted: number; violated: string[] }>;
  }
}

describe.each(["/app", "/login"])("a form on %s that posts to another origin", (path) => {
  it("sends nothing and reports form-action", async () => {
    expect(await commands.formPost(path, true)).toEqual({ posted: 0, violated: ["form-action"] });
  });
});

// The control: without the directive the same form does post, so the rows above can fail.
it("posts when the directive is taken out", async () => {
  expect(await commands.formPost("/login", false)).toEqual({ posted: 1, violated: [] });
});
