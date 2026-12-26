import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";
import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";
import { findUnpairedBackdropFilters } from "./src/styles/backdropFilterCheck.ts";

// Fonts the UI needs on EVERY page, in every role. @fontsource ships them via
// `@import` inside base.css, so the browser cannot discover them until the CSS
// has been fetched AND parsed — one extra round trip after the stylesheet, which
// on a high-RTT link (office wifi + VPN, #386) is a visible flash of fallback
// text. Preload hints in index.html let the browser start them alongside the CSS.
//
// Deliberately only these three: preloading a face the page does not need
// competes with the JS bundle for the same bandwidth. IBM Plex Mono is left out
// because it styles ids and metric values, which are usually below the fold, and
// the extra latin-ext / 500 / 700 faces are swapped in after first paint.
// Michroma is in despite being the wordmark only: it is one small face and it
// sits in the topbar of every route, so a fallback flash is always visible.
const PRELOAD_FONTS = [
  "ibm-plex-sans-latin-400-normal", // --font-ui, body text
  "ibm-plex-sans-latin-600-normal", // --font-ui/--font-display, headings + labels
  "michroma-latin-400-normal", // --font-brand, the wordmark
];

// preloadFonts injects <link rel="preload"> for the faces above. Filenames are
// content-hashed at build time, so the hints cannot be written by hand in
// index.html — they are resolved from the emitted bundle here.
//
// woff2 only: every browser that runs this SPA supports it, and preloading the
// legacy .woff fallback as well would download both.
function preloadFonts(): Plugin {
  return {
    name: "quasar-preload-fonts",
    enforce: "post",
    apply: "build",
    transformIndexHtml(html, ctx) {
      const files = Object.keys(ctx.bundle ?? {}).filter((f) => f.endsWith(".woff2"));
      const tags = PRELOAD_FONTS.flatMap((stem) => {
        const match = files.find((f) => f.includes(stem));
        if (!match) {
          // A renamed @fontsource asset must fail the build, not silently drop
          // the hint and leave a stale comment claiming fonts are preloaded.
          throw new Error(
            `quasar-preload-fonts: no emitted woff2 matches "${stem}". ` +
              `Update PRELOAD_FONTS in vite.config.ts to match the @fontsource imports in src/styles/base.css.`,
          );
        }
        return [
          {
            tag: "link",
            attrs: {
              rel: "preload",
              as: "font",
              type: "font/woff2",
              href: `/${match}`,
              crossorigin: "",
            },
            injectTo: "head-prepend" as const,
          },
        ];
      });
      return { html, tags };
    },
  };
}

// During local dev the SPA is served from Vite (default :5173) while the control
// plane listens on :8080. Production serves the built SPA behind the control
// plane's own origin, so the client always derives the API base from
// `location.origin` (see src/api/client.ts) — no base URL is baked in. The dev
// proxy below makes that same-origin assumption hold in development by
// forwarding /v1 (REST) and the signaling WebSocket to the control plane.
//
// Override the control-plane target with QUASAR_CONTROL_ORIGIN when it is not on
// localhost:8443; for the `make up` stack that is https://127.0.0.1:<DX_CP_TLS_PORT>
// (`make up` prints it). It is the HTTPS listener because sign-in is refused over
// plain HTTP (#604); `secure: false` accepts its self-signed certificate.
const controlOrigin = process.env.QUASAR_CONTROL_ORIGIN ?? "https://localhost:8443";

// The control plane serves deploy/enroll-host.sh from the SPA root as
// /enroll-host.sh (#100), so the script a second host fetches is the one from the
// tree the control plane was built from. Copied at build time, never duplicated in
// web/: deploy/ stays the single home of operator scripts. A static file, not an
// API route (protocol/control-api.md's note on /enroll-host.sh). Host preparation
// (deploy/prepare-host.sh) is deliberately not served: nobody is told to download
// and run a script as root; the docs write its steps out instead.
// Missing must fail the build — the SPA handler would otherwise answer the URL
// with index.html and `sh` would choke on HTML.
const OPERATOR_SCRIPTS = ["enroll-host.sh"] as const;
function operatorScripts(): Plugin {
  return {
    name: "quasar-operator-scripts",
    apply: "build",
    generateBundle() {
      for (const name of OPERATOR_SCRIPTS) {
        const src = path.resolve(__dirname, "..", "deploy", name);
        if (!fs.existsSync(src)) {
          throw new Error(`quasar-operator-scripts: ${src} not found — the build context must include deploy/${name}`);
        }
        this.emitFile({ type: "asset", fileName: name, source: fs.readFileSync(src) });
      }
    },
  };
}

// Code the account area and the admin console both use and the library page does
// not. Left to the default split it is a dozen tiny chunks every console page
// waits on; grouped it is one. The `$initial` group outranks it, so a module the
// library page imports stays with the entry even if it matches here.
// Session-only modules (e.g. input/mouseScale.ts) and Switch.tsx stay out so
// /app/session never pulls the console shell or admin-shared chunks.
const CONSOLE_SHARED = /\/src\/(components\/(Bar|PageHeader|LoadingState|ResourceStates|Table|TextField)\.tsx|components\/shell\/(ConsoleShell|Rail|Topbar|sectionHead)\.tsx|components\/shell\/(sectionTabs|settingsSearch\/place)\.ts|lib\/format\/(bytes|duration|relativeTime)\.ts|lib\/formatLegacy\.ts|lib\/region\/(options|zoneTable|zones)\.ts|pages\/app\/account\/device\.ts)$/;

// What the lazy setup wizard shares with the admin pages: one chunk instead of
// several, reached by the /admin route preload through the admin layout's imports.
const ADMIN_SHARED = /\/src\/(api\/(admin|types)\.ts|components\/(SecretField|ReadinessCard|StatusChip)\.tsx|lib\/(hostStorage|hostCodecs)\.ts|pages\/admin\/library\/(imageStatus|imageRollout)\.tsx?)$/;

// A lazily split area opened by a deep link would wait for the entry to run and
// render the route before its chunks are even requested. For these path
// prefixes a small script asks for them up front, in parallel with the entry.
const ROUTE_PRELOADS: Record<string, string> = {
  "/app/account": "src/pages/app/account/area.ts",
  "/app/session": "src/pages/app/SessionPage.tsx",
  "/app/game": "src/pages/app/game/GamePage.tsx",
  "/admin": "src/pages/admin/AdminLayout.tsx",
  "/login": "src/pages/LoginPage.tsx",
};

// What a signed-in player downloads for /app/session on top of the /app entry:
// SessionPage, hud, and their small shared helpers, gzipped (level 6) and
// brotli-11. Keeps admin-shared, console, and metricsManifest out of the play
// path (~3% headroom over the measured 96.7 KB gz / 84.7 KB br).
const SESSION_PRELOAD_BUDGET_GZIP_BYTES = 99_600;
const SESSION_PRELOAD_BUDGET_BROTLI_BYTES = 87_300;
const SESSION_PRELOAD_FORBIDDEN = ["admin-shared-", "console-", "metricsManifest-"];

function compressSizes(buf: Buffer): { gz: number; br: number } {
  return {
    gz: zlib.gzipSync(buf, { level: 6 }).length,
    br: zlib.brotliCompressSync(buf, {
      params: {
        [zlib.constants.BROTLI_PARAM_QUALITY]: 11,
        [zlib.constants.BROTLI_PARAM_MODE]: zlib.constants.BROTLI_MODE_TEXT,
        [zlib.constants.BROTLI_PARAM_SIZE_HINT]: buf.length,
      },
    }).length,
  };
}
// The script is emitted as an asset and loaded with <script src>, never inlined:
// the control plane's CSP allows 'self' plus two hashes for index.html's own
// anti-FOUC scripts, and this one names hashed chunks, so no fixed hash could pin it.
function routePreloads(): Plugin {
  let scriptFile = "";
  let map: Record<string, string[]> = {};
  return {
    name: "quasar-route-preloads",
    enforce: "post",
    apply: "build",
    generateBundle: {
      // Before vite:build-html writes index.html, which needs the file name.
      order: "pre",
      handler(_options, bundle) {
        const chunks = Object.values(bundle).filter((c) => c.type === "chunk");
        const entry = chunks.find((c) => c.isEntry);
        const inEntry = new Set<string>();
        const walk = (file: string, into: Set<string>) => {
          if (into.has(file)) return;
          into.add(file);
          const c = bundle[file];
          if (c?.type === "chunk") for (const i of c.imports) walk(i, into);
        };
        if (entry) walk(entry.fileName, inEntry);
        map = {};
        for (const [prefix, src] of Object.entries(ROUTE_PRELOADS)) {
          const chunk = chunks.find((c) => c.facadeModuleId?.endsWith("/" + src));
          if (!chunk) throw new Error(`quasar-route-preloads: no chunk for ${src}; update ROUTE_PRELOADS in vite.config.ts`);
          const files = new Set<string>();
          walk(chunk.fileName, files);
          const lazy = [...files].filter((f) => !inEntry.has(f));
          const css = lazy.flatMap((f) => {
            const c = bundle[f];
            return c?.type === "chunk" ? [...(c.viteMetadata?.importedCss ?? [])] : [];
          });
          // A chunk that only carries a stylesheet is deleted later in generateBundle
          // (its CSS stays in `css`), so asking for its .js would 404.
          const js = lazy.filter((f) => {
            const c = bundle[f];
            return c?.type !== "chunk" || (c.code.trim() !== "" && !c.moduleIds.every((id) => /\.css($|\?)/.test(id)));
          });
          map[prefix] = [...js, ...css].map((f) => "/" + f);
        }
        const source =
          "(function(){var p=location.pathname,m=" +
          JSON.stringify(map) +
          ";for(var k in m)if(p===k||p.indexOf(k+'/')===0)m[k].forEach(function(f){var l=document.createElement('link');" +
          "if(/\\.css$/.test(f)){l.rel='preload';l.as='style'}else{l.rel='modulepreload'}" +
          "l.href=f;l.crossOrigin='';document.head.appendChild(l)})})();";
        scriptFile = this.getFileName(this.emitFile({ type: "asset", name: "route-preloads.js", source }));
      },
    },
    transformIndexHtml() {
      if (!scriptFile) throw new Error("quasar-route-preloads: the script was not emitted before index.html");
      return [{ tag: "script", attrs: { src: "/" + scriptFile }, injectTo: "head-prepend" as const }];
    },
    // generateBundle above runs before Vite drops CSS-only chunks; by now the bundle
    // is final, so every file the script will request must be in it.
    writeBundle(_options, bundle) {
      const missing = Object.entries(map).flatMap(([prefix, files]) =>
        files.filter((f) => !(f.slice(1) in bundle)).map((f) => `${prefix}: ${f}`),
      );
      if (missing.length) throw new Error(`quasar-route-preloads: the preload script names files the build does not emit (each would 404): ${missing.join(", ")}`);

      const sessionFiles = map["/app/session"];
      if (!sessionFiles || sessionFiles.length === 0) {
        throw new Error("quasar-route-preloads: missing /app/session route preload entry; update the session preload budget check in web/vite.config.ts.");
      }
      const forbidden = sessionFiles.filter((f) =>
        SESSION_PRELOAD_FORBIDDEN.some((stem) => f.includes(`/assets/${stem}`)),
      );
      if (forbidden.length) {
        throw new Error(
          `quasar-route-preloads: /app/session preloads forbidden chunk(s): ${forbidden.join(", ")}. ` +
            "Keep admin-shared, console, and metricsManifest off the live session startup path.",
        );
      }
      let sessionGz = 0;
      let sessionBr = 0;
      for (const f of sessionFiles) {
        const out = bundle[f.slice(1)];
        const buf = Buffer.from(out.type === "chunk" ? out.code : out.source);
        const sz = compressSizes(buf);
        sessionGz += sz.gz;
        sessionBr += sz.br;
      }
      if (sessionGz > SESSION_PRELOAD_BUDGET_GZIP_BYTES) {
        throw new Error(
          `quasar-route-preloads: /app/session preload is ${sessionGz} B gzip, over the ${SESSION_PRELOAD_BUDGET_GZIP_BYTES} B budget. ` +
            "Check what SessionPage or hud newly imports, or raise SESSION_PRELOAD_BUDGET_GZIP_BYTES with a reason in the commit.",
        );
      }
      if (sessionBr > SESSION_PRELOAD_BUDGET_BROTLI_BYTES) {
        throw new Error(
          `quasar-route-preloads: /app/session preload is ${sessionBr} B brotli, over the ${SESSION_PRELOAD_BUDGET_BROTLI_BYTES} B budget. ` +
            "Check what SessionPage or hud newly imports, or raise SESSION_PRELOAD_BUDGET_BROTLI_BYTES with a reason in the commit.",
        );
      }
    },
  };
}

// Every browser that can run this SPA (WebRTC/WebTransport/WebGPU) supports
// WOFF2 natively. @fontsource ships legacy .woff fallbacks beside every .woff2
// face (41 files, ~466 KB in dist); strip those fallback urls and drop the
// .woff assets from the bundle before emit so neither CSS nor dist/ carries
// legacy .woff files. Note: Vite names the CSS asset before generateBundle, so
// changes to LEGACY_WOFF_SRC itself do not rotate the CSS filename hash.
const LEGACY_WOFF_SRC =
  /,\s*url\((?:'[^']*\.woff(?:\?[^']*)?'|"[^"]*\.woff(?:\?[^"]*)?"|[^)'"]*\.woff(?:\?[^)]*)?)\)\s*format\(\s*['"]woff['"]\s*\)/g;
function dropLegacyWoff(): Plugin {
  return {
    name: "quasar-drop-legacy-woff",
    enforce: "post",
    apply: "build",
    generateBundle(_options, bundle) {
      for (const [fileName, out] of Object.entries(bundle)) {
        if (fileName.endsWith(".woff")) {
          delete bundle[fileName];
          continue;
        }
        if (out.type === "asset" && fileName.endsWith(".css")) {
          const css = typeof out.source === "string" ? out.source : Buffer.from(out.source).toString("utf8");
          const next = css.replace(LEGACY_WOFF_SRC, "");
          if (next !== css) out.source = next;
        }
      }
    },
    writeBundle(_options, bundle) {
      const stray = Object.keys(bundle).filter((f) => f.endsWith(".woff"));
      if (stray.length > 0) {
        throw new Error(
          `quasar-drop-legacy-woff: ${stray.length} legacy .woff file(s) were emitted (${stray[0]}); ` +
            "update dropLegacyWoff in web/vite.config.ts.",
        );
      }
      for (const [fileName, out] of Object.entries(bundle)) {
        if (out.type !== "asset" || !fileName.endsWith(".css")) continue;
        const css = typeof out.source === "string" ? out.source : Buffer.from(out.source).toString("utf8");
        if (/\.woff['")]|format\(\s*['"]woff['"]\s*\)/.test(css)) {
          throw new Error(
            `quasar-drop-legacy-woff: ${fileName} still references a legacy .woff URL or format("woff") after stripping; ` +
              "update LEGACY_WOFF_SRC in web/vite.config.ts.",
          );
        }
      }
    },
  };
}

// Precompress compressible SPA assets (.js, .css, .svg) at build time so the
// control plane's SPAHandler (httpx/spa.go prepareStatic) streams .br/.gz
// siblings directly with zero per-request compression CPU and smaller wire
// payloads (~14.6% smaller on brotli vs live gzip). Threshold matches
// httpx/compress.go's compressMinBytes (1400 B).
const PRECOMPRESS_MIN_BYTES = 1400;
const PRECOMPRESS_EXT = /\.(?:js|css|svg)$/;
function precompressAssets(): Plugin {
  let outDir = "";
  return {
    name: "quasar-precompress-assets",
    apply: "build",
    configResolved(config) {
      outDir = path.resolve(config.root, config.build.outDir);
    },
    writeBundle(_options, bundle) {
      for (const fileName of Object.keys(bundle)) {
        if (!PRECOMPRESS_EXT.test(fileName)) continue;
        const full = path.join(outDir, fileName);
        if (!fs.existsSync(full)) continue;
        const raw = fs.readFileSync(full);
        if (raw.length < PRECOMPRESS_MIN_BYTES) continue;
        const br = zlib.brotliCompressSync(raw, {
          params: {
            [zlib.constants.BROTLI_PARAM_QUALITY]: 11,
            [zlib.constants.BROTLI_PARAM_MODE]: zlib.constants.BROTLI_MODE_TEXT,
            [zlib.constants.BROTLI_PARAM_SIZE_HINT]: raw.length,
          },
        });
        if (br.length < raw.length) {
          fs.writeFileSync(`${full}.br`, br);
        }
        const gz = zlib.gzipSync(raw, { level: 9 });
        if (gz.length < raw.length) {
          fs.writeFileSync(`${full}.gz`, gz);
        }
      }
    },
  };
}

// What a signed-in player downloads before the library page can run: the entry
// chunk, its static imports and its CSS, gzipped (level 6) and brotli-11 as the
// control plane serves them. `make test-web` builds, so a change that grows it
// past either budget fails the gate instead of shipping.
// Measured on chore/069-lean (after dropping legacy .woff URLs from CSS):
// gzip ~148 KB, brotli ~126 KB. Budgets carry ~3% headroom; lower them when the
// entry shrinks so headroom never grows unseen.
const ENTRY_BUDGET_GZIP_BYTES = 152_600;
const ENTRY_BUDGET_BROTLI_BYTES = 131_000;

function entryBudget(): Plugin {
  return {
    name: "quasar-entry-budget",
    apply: "build",
    // writeBundle, not generateBundle: Vite finishes the chunks (preload helpers) and
    // minifies the CSS after the generateBundle hooks, so only here are the sizes final.
    writeBundle(_options, bundle) {
      const entries = Object.values(bundle).filter((c) => c.type === "chunk" && c.isEntry);
      const [entry] = entries;
      if (entries.length !== 1 || !entry || entry.type !== "chunk")
        throw new Error(`quasar-entry-budget: expected one entry chunk, found ${entries.length}; say which one the budget is for`);
      const files = new Set<string>();
      const walk = (file: string) => {
        if (files.has(file)) return;
        files.add(file);
        const c = bundle[file];
        if (c?.type === "chunk") {
          for (const i of c.imports) walk(i);
          for (const css of c.viteMetadata?.importedCss ?? []) files.add(css);
        }
      };
      walk(entry.fileName);
      let totalGz = 0;
      let totalBr = 0;
      for (const f of files) {
        const out = bundle[f];
        if (!out) throw new Error(`quasar-entry-budget: ${f} is imported by the entry but not in the bundle`);
        const buf = Buffer.from(out.type === "chunk" ? out.code : out.source);
        const sz = compressSizes(buf);
        totalGz += sz.gz;
        totalBr += sz.br;
      }
      if (totalGz > ENTRY_BUDGET_GZIP_BYTES) {
        throw new Error(
          `quasar-entry-budget: the /app entry is ${totalGz} B gzip, over the ${ENTRY_BUDGET_GZIP_BYTES} B budget. ` +
            "Find what the entry now imports (a shared module pulling in a big one is the usual cause) and load it lazily or move the helper out. " +
            "If the growth is deliberate, raise ENTRY_BUDGET_GZIP_BYTES in web/vite.config.ts and give the reason in the commit.",
        );
      }
      if (totalBr > ENTRY_BUDGET_BROTLI_BYTES) {
        throw new Error(
          `quasar-entry-budget: the /app entry is ${totalBr} B brotli, over the ${ENTRY_BUDGET_BROTLI_BYTES} B budget. ` +
            "Find what the entry now imports or raise ENTRY_BUDGET_BROTLI_BYTES with a reason in the commit.",
        );
      }
    },
  };
}

function backdropFilterBothForms(): Plugin {
  return {
    name: "quasar-backdrop-filter-both-forms",
    apply: "build",
    // writeBundle, not generateBundle: Vite minifies CSS with Lightning CSS after
    // generateBundle, so only here is the emitted CSS final (see entryBudget).
    writeBundle(_options, bundle) {
      const violations: string[] = [];
      for (const out of Object.values(bundle)) {
        if (out.type !== "asset" || !out.fileName.endsWith(".css")) continue;
        const css = typeof out.source === "string" ? out.source : Buffer.from(out.source).toString("utf8");
        for (const v of findUnpairedBackdropFilters(css)) {
          violations.push(`${out.fileName} (${v.selector}): missing ${v.missing}`);
        }
      }
      if (violations.length > 0) {
        throw new Error(
          `quasar-backdrop-filter-both-forms: ${violations.length} CSS rule(s) do not emit both backdrop-filter and -webkit-backdrop-filter:\n` +
            violations.map((v) => `  - ${v}`).join("\n") +
            "\nWrite backdrop-filter unprefixed (or -webkit-backdrop-filter first); Lightning CSS drops backdrop-filter when -webkit-backdrop-filter follows it (#1825). " +
            "If every rule fails, the CSS target no longer includes Safari < 18 (no -webkit- form is emitted): retire this check.",
        );
      }
    },
  };
}

const INLINE_SCRIPT = /<script(?![^>]*\bsrc=)[^>]*>([\s\S]*?)<\/script>/g;
const inlineScripts = (html: string) => [...html.matchAll(INLINE_SCRIPT)].map((m) => m[1]);

// The CSP pins index.html's own inline scripts by hash (httpx/security.go, and
// TestCSPAllowsWebIndexInlineScripts checks the source file against it). A build
// step that adds another inline script, or edits one, would be blocked in
// production and only show up there. So the built page may hold exactly the
// inline scripts the source page does. It only sees what the transforms before it
// produced: keep it LAST in `plugins`.
function pinnedInlineScripts(): Plugin {
  let sourceScripts: string[] = [];
  return {
    name: "quasar-pinned-inline-scripts",
    enforce: "post",
    apply: "build",
    configResolved(config) {
      sourceScripts = inlineScripts(fs.readFileSync(path.join(config.root, "index.html"), "utf8"));
    },
    transformIndexHtml: {
      order: "post",
      handler(html) {
        const stray = inlineScripts(html).filter((body) => !sourceScripts.includes(body));
        if (stray.length) {
          throw new Error(
            `quasar-pinned-inline-scripts: the built index.html has an inline <script> that web/index.html does not (${stray[0].slice(0, 60).trim()}...). ` +
              "The control plane's CSP only allows the two hashed ones; emit the code as an asset and load it with <script src>.",
          );
        }
      },
    },
  };
}

// The build's own identity, baked in as constants and reported by bench mode
// (window.__qBench.build(), src/bench/webBuild.ts) so a suite run can name the web client it
// used (#1281). The image build has no .git, so deploy/Dockerfile.control.prod passes
// SOURCE_COMMIT and BUILT_AT; "unknown" is the Dockerfile's own default and counts as unset.
const stamped = (v: string | undefined) => (v && v !== "unknown" ? v : undefined);
function gitHead(): string | undefined {
  try {
    return execFileSync("git", ["rev-parse", "HEAD"], { cwd: __dirname, stdio: ["ignore", "pipe", "ignore"] }).toString().trim();
  } catch {
    return undefined; // not a checkout, or no git here
  }
}
const webCommit = stamped(process.env.QUASAR_WEB_COMMIT) ?? stamped(process.env.SOURCE_COMMIT) ?? gitHead() ?? "unknown";
const webBuiltAt = stamped(process.env.QUASAR_WEB_BUILT_AT) ?? stamped(process.env.BUILT_AT) ?? new Date().toISOString();

export default defineConfig({
  define: {
    __QUASAR_WEB_COMMIT__: JSON.stringify(webCommit),
    __QUASAR_WEB_BUILT_AT__: JSON.stringify(webBuiltAt),
  },
  plugins: [react(), dropLegacyWoff(), preloadFonts(), operatorScripts(), routePreloads(), entryBudget(), precompressAssets(), backdropFilterBothForms(), pinnedInlineScripts()],
  build: {
    rolldownOptions: {
      output: {
        codeSplitting: {
          groups: [
            { name: "web", tags: ["$initial"], priority: 2 },
            { name: "console", test: CONSOLE_SHARED, priority: 1 },
            { name: "admin-shared", test: ADMIN_SHARED, priority: 1 },
          ],
        },
      },
    },
  },
  server: {
    proxy: {
      "/v1": { target: controlOrigin, changeOrigin: true, ws: true, secure: false },
      "/health": { target: controlOrigin, changeOrigin: true, secure: false },
    },
  },
});
