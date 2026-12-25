// Node side of form-action.webgpu.test.ts (#1149): real HTTP, a real browser, and the
// control plane's own header, read from its Go source so no copy can drift from it.
import { readFileSync } from "node:fs";
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import type { BrowserCommand } from "vitest/node";

function appPolicy(): string {
  const go = readFileSync(new URL("../../control-plane/internal/httpx/security.go", import.meta.url), "utf8");
  const constant = (name: string) => {
    const value = new RegExp(`\\b${name}\\s*=\\s*"([^"]*)"`).exec(go)?.[1];
    if (value === undefined) throw new Error(`security.go has no string constant ${name}`);
    return value;
  };
  return constant("cspHead") + constant("appScriptSrc") + constant("cspTail") + "'self'";
}

async function listen(server: Server): Promise<string> {
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  return `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
}

// Serves a password form at `path` that posts to another origin, clicks it, and says what that
// origin received. `formAction: false` takes the directive out, to show the post can be seen.
export const formPost: BrowserCommand<[path: string, formAction: boolean]> = async ({ context }, path, formAction) => {
  const real = appPolicy();
  const policy = formAction ? real : real.replace(/form-action [^;]*; /, "");
  let posted = 0;
  const other = createServer((req, res) => {
    if (req.method === "POST") posted++;
    res.end("received");
  });
  const target = await listen(other);
  const app = createServer((_req, res) => {
    res.writeHead(200, { "Content-Type": "text/html", "Content-Security-Policy": policy });
    res.end(
      `<!doctype html><form method="post" action="${target}/collect">` +
        `<input type="password" name="password" value="typed"><button>Sign in</button></form>`,
    );
  });
  const origin = await listen(app);
  // A context of our own, so nothing set on vitest's (such as bypassCSP) applies.
  const fresh = await context.browser()!.newContext();
  try {
    const page = await fresh.newPage();
    const violated: string[] = [];
    page.on("console", (message) => {
      if (message.text().startsWith("violated ")) violated.push(message.text().slice("violated ".length));
    });
    await page.addInitScript({
      content: "addEventListener('securitypolicyviolation', (e) => console.log('violated ' + e.effectiveDirective), true)",
    });
    await page.goto(origin + path);
    const arrived = new Promise<void>((done) => other.once("request", () => done()));
    await page.click("button");
    await Promise.race([arrived, page.waitForTimeout(2000)]);
    return { posted, violated };
  } finally {
    await fresh.close();
    app.close();
    other.close();
  }
};
