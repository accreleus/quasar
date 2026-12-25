import { chromium } from "playwright";
import fs from "node:fs";
import path from "node:path";
const DIST = "dist", OUT = "shots", ORIGIN = "http://quasar.test";
fs.mkdirSync(OUT, { recursive: true });
const MIME = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".svg": "image/svg+xml", ".png": "image/png", ".woff2": "font/woff2", ".json": "application/json" };
const USER = { id: "33333333-3333-4333-8333-333333333333", email: "admin@example.test", username: "admin", role: "admin" };
const claim = (n, username, app, pending) => ({
  user_id: `1111111${n}-1111-4111-8111-111111111111`, username, canonical_app_id: `2222222${n}-2222-4222-8222-222222222222`, app_name: app,
  host_id: null, host_name: null, state: "conflict", conflict_reason: "claim_owner_missing", materialized_at: null,
  recorded_host_ids: [], pending_home_operation: pending, home_cleanup_capability: "unknown", legacy_unprotected_dispatch: false });
const claims = [claim(1, "alice", "Steam", true), claim(2, "bob", "Desktop", false)];
const open = async (page, who, app) => {
  await page.getByLabel(`Actions for ${who}'s ${app} claim`).click();
  await page.getByRole("menuitem", { name: "Release claim" }).click();
  await page.getByRole("dialog", { name: "Release home claim" }).waitFor();
};
const fill = async (page) => {
  await page.getByLabel("What did you check").fill("The machine was scrapped last week.");
  await page.getByRole("checkbox", { name: /I checked that nothing/ }).click();
};
const states = {
  "1-list": async (page) => { await page.getByText("Home ownership").scrollIntoViewIfNeeded(); },
  "2-no-hold": async (page) => open(page, "bob", "Desktop"),
  "3-hold": async (page) => open(page, "alice", "Steam"),
  "4-hold-checked": async (page) => { await open(page, "alice", "Steam"); await fill(page); },
  "5-hold-changed": async (page) => { await open(page, "alice", "Steam"); await fill(page); await page.getByRole("dialog").getByRole("button", { name: "Release", exact: true }).click(); await page.waitForTimeout(500); },
};
const browser = await chromium.launch();
let bad = 0;
async function shot(name, act, theme, density, width, height) {
  const ctx = await browser.newContext({ viewport: { width, height } });
  await ctx.addInitScript(([user, t, d]) => {
    localStorage.setItem("quasar.auth.token", "tok");
    localStorage.setItem("quasar.auth.expires_at", new Date(Date.now() + 3600e3).toISOString());
    localStorage.setItem("quasar.auth.user", JSON.stringify(user));
    localStorage.setItem("quasar-theme", t);
    localStorage.setItem("quasar-density", d);
  }, [USER, theme, density]);
  const page = await ctx.newPage();
  page.on("pageerror", (e) => console.log(`[${name}] pageerror:`, String(e).slice(0, 300)));
  await page.route("**/*", async (route) => {
    const u = new URL(route.request().url());
    if (u.pathname.startsWith("/v1/")) {
      const p = u.pathname.slice(3);
      if (p === "/setup/status") return route.fulfill({ json: { admin_exists: true, setup_completed: true } });
      if (p === "/me") return route.fulfill({ json: { user: USER } });
      if (p === "/admin/storage/home-claims") return route.fulfill({ json: { items: claims, next_cursor: null } });
      if (p === "/admin/storage/home-claims/release") return route.fulfill({ status: 409, json: { error: { code: "conflict", message: "changed" } } });
      console.log(`[${name}] default ${route.request().method()} ${p}`);
      return route.fulfill({ json: { items: [], next_cursor: null } });
    }
    let f = path.join(DIST, u.pathname);
    if (!fs.existsSync(f) || fs.statSync(f).isDirectory()) f = path.join(DIST, "index.html");
    return route.fulfill({ body: fs.readFileSync(f), contentType: MIME[path.extname(f)] || "application/octet-stream" });
  });
  await page.goto(ORIGIN + "/admin/fleet/storage");
  try { await page.waitForTimeout(1500); await act(page); await page.waitForTimeout(500); }
  catch (e) { bad++; console.log(`[${name}] FAILED: ${String(e).slice(0, 400)}`); }
  const over = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
  console.log(`[${name}] horizontal overflow ${over}px`);
  await page.screenshot({ path: `${OUT}/${name}.png` });
  await ctx.close();
}
for (const [s, act] of Object.entries(states))
  for (const theme of ["dark", "light"])
    for (const density of ["comfortable", "dense"])
      await shot(`${s}-${theme}-${density}`, act, theme, density, 1440, 900);
await shot("6-hold-phone-dark", states["4-hold-checked"], "dark", "comfortable", 390, 844);
await browser.close();
process.exitCode = bad ? 1 : 0;
