export interface UnpairedBackdropFilter {
  selector: string;
  missing: "backdrop-filter" | "-webkit-backdrop-filter";
}

interface RuleFrame {
  selector: string;
  hasStandard: boolean;
  hasWebkit: boolean;
}

function recordDeclaration(frame: RuleFrame, raw: string): void {
  const colon = raw.indexOf(":");
  if (colon === -1) return;
  const prop = raw.slice(0, colon).trim().toLowerCase();
  if (prop === "backdrop-filter") frame.hasStandard = true;
  else if (prop === "-webkit-backdrop-filter") frame.hasWebkit = true;
}

/**
 * Scan built CSS and report every rule block that declares only one of
 * `backdrop-filter` and `-webkit-backdrop-filter`.
 *
 * Lightning CSS (Vite's default CSS minifier) drops `backdrop-filter` when a
 * rule writes `backdrop-filter` followed by `-webkit-backdrop-filter`, leaving
 * only the `-webkit-` form, which Chromium ignores (#1825). While the build
 * target includes Safari < 18, every rule using backdrop blur must emit both.
 */
export function findUnpairedBackdropFilters(css: string): UnpairedBackdropFilter[] {
  const violations: UnpairedBackdropFilter[] = [];
  const stack: RuleFrame[] = [];
  let buf = "";
  let parenDepth = 0;
  let bracketDepth = 0;

  for (let i = 0; i < css.length; i++) {
    const ch = css[i];
    const next = css[i + 1];

    // Skip CSS comments.
    if (ch === "/" && next === "*") {
      const end = css.indexOf("*/", i + 2);
      if (end === -1) break;
      i = end + 1;
      continue;
    }

    // Preserve quoted strings verbatim so `;`, `{`, `}`, `(`, `)` inside them
    // are not treated as CSS delimiters.
    if (ch === '"' || ch === "'") {
      const quote = ch;
      buf += ch;
      for (i = i + 1; i < css.length; i++) {
        const c = css[i];
        buf += c;
        if (c === "\\" && i + 1 < css.length) {
          i++;
          buf += css[i];
          continue;
        }
        if (c === quote) break;
      }
      continue;
    }

    // Preserve escaped characters outside strings.
    if (ch === "\\" && i + 1 < css.length) {
      buf += ch + next;
      i++;
      continue;
    }

    if (ch === "(") {
      parenDepth++;
      buf += ch;
      continue;
    }
    if (ch === ")") {
      if (parenDepth > 0) parenDepth--;
      buf += ch;
      continue;
    }
    if (ch === "[") {
      bracketDepth++;
      buf += ch;
      continue;
    }
    if (ch === "]") {
      if (bracketDepth > 0) bracketDepth--;
      buf += ch;
      continue;
    }

    if (parenDepth === 0 && bracketDepth === 0) {
      if (ch === "{") {
        stack.push({
          selector: buf.trim().replace(/\s+/g, " "),
          hasStandard: false,
          hasWebkit: false,
        });
        buf = "";
        continue;
      }
      if (ch === ";") {
        const top = stack[stack.length - 1];
        if (top) recordDeclaration(top, buf);
        buf = "";
        continue;
      }
      if (ch === "}") {
        const top = stack.pop();
        if (top) {
          if (buf.trim()) recordDeclaration(top, buf);
          if (top.hasWebkit && !top.hasStandard) {
            violations.push({ selector: top.selector, missing: "backdrop-filter" });
          } else if (top.hasStandard && !top.hasWebkit) {
            violations.push({ selector: top.selector, missing: "-webkit-backdrop-filter" });
          }
        }
        buf = "";
        continue;
      }
    }

    buf += ch;
  }

  return violations;
}
