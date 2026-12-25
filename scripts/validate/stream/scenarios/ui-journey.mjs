// Scenario ui-journey: one of the UI journeys `make validate` runs (scripts/validate/journeys/), on the run's own signed-in
// page, so one bundle holds the streaming scenarios and the page captures that e2e-compare pairs (#1284). No session is launched.
import account from "../../journeys/user-account.mjs";
import library from "../../journeys/user-login-library.mjs";
import { attachEvidenceListeners } from "../../lib/listeners.mjs";
import { crit, errorReason, signIn } from "./stream-common.mjs";
import { check as holdCheck } from "./stream-hold.mjs";

export const name = "ui-journey";
// The journeys of the ordinary user this run signs in as. The admin ones need another identity, and
// session-launch is what the stream scenarios do.
export const JOURNEYS = { [account.name]: account, [library.name]: library };

export function check(p) {
  const { journey, ...shared } = p;
  if (!Object.hasOwn(JOURNEYS, journey)) return `journey must be one of ${Object.keys(JOURNEYS).join(", ")}`;
  return holdCheck(shared);
}

// Nothing scrubs a PNG, and these pages name their user. By element, because a 1-2 character name or the initials match no
// text (`.tz-map` and `.tz-pick + p` name the place); by text, for the name and address drawn anywhere else.
const PRIVATE = ".u-ava, .u-nm, .up-name, .up-mail, .os-who, .os-dev-name, .tz-side, .tz-map, .tz-pick + p, .rg-ex, input, textarea, select";
// The console shell scrolls `.main`, not the document, so a full-page capture would stop at the window.
const WHOLE_PAGE = ".app { height: auto !important } .main { overflow: visible !important }";
async function masks(page, creds) {
  const stored = await page.evaluate(() => {
    try {
      const u = JSON.parse(localStorage.getItem("quasar.auth.user") ?? sessionStorage.getItem("quasar.auth.user"));
      return [u?.username, u?.email];
    } catch {
      return [];
    }
  });
  const words = [creds.email, String(creds.email).split("@")[0], ...(Array.isArray(stored) ? stored : [])];
  return [...words.filter((w) => typeof w === "string" && w.length >= 3).map((w) => page.getByText(w)), page.locator(PRIVATE)];
}

export default {
  name,
  check,
  async run(page, ctx) {
    const { params, rec } = ctx;
    const journey = JOURNEYS[params.journey];
    try {
      await signIn(page, { ...ctx, params: { ...params, bench: false } });
    } catch {
      // The page's own words are held until its bearer is known, so the reason is a fixed one.
      return { status: "error", reason: "sign-in did not complete", criteria: [], clock_offset_ms: null };
    }
    rec.step("signed-in");
    const evidence = { consoleErrors: [], networkFailures: [] };
    attachEvidenceListeners(page, ctx.baseUrl, evidence);
    let failure = null;
    try {
      await journey.run(page, {
        baseUrl: ctx.baseUrl,
        target: "remote", // the journeys' relaxed assertions: this run seeded nothing
        metrics: {},
        screenshot: async (p, label) => rec.shot(p, label, { fullPage: true, style: WHOLE_PAGE, mask: await masks(p, ctx.creds) }),
      });
    } catch (err) {
      // While holding, an error's words may quote the page (its address, its text): the reason is a fixed one.
      failure = rec.holding ? "the journey did not complete (the page's own words are not written before its sign-in is read)" : errorReason(err);
    }
    const none = (id, list) => crit(id, list.length === 0, list.length, "0 (each is listed in failed-requests.json)");
    const criteria = [
      crit("journey_completed", failure === null, failure ?? "completed", `the ${journey.name} journey's own assertions hold`),
      none("console_errors", evidence.consoleErrors),
      none("network_failures", evidence.networkFailures),
    ];
    return { status: criteria.every((c) => c.pass) ? "pass" : "fail", criteria, clock_offset_ms: null };
  },
};
