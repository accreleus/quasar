/**
 * Minimal, zero-dependency, linear-time Markdown renderer for GitHub Release notes.
 *
 * Release notes come off a third party's GitHub Release body, so they are
 * UNTRUSTED TEXT rendered inside an admin's session. Security and DoS safety
 * hold by construction:
 * - Never parses raw HTML and never sets dangerouslySetInnerHTML; every HTML
 *   tag in the input renders as inert React text.
 * - Links pass through `safeHref`, which rejects ASCII control characters,
 *   protocol-relative URLs (including backslash forms `//`, `\\`, `/\`, `\/`),
 *   and every URL scheme outside http/https/mailto (unsafe links render as
 *   plain text, never as an <a> element). Allowed links always open with
 *   `target="_blank" rel="noreferrer noopener"`, and links never nest.
 * - Inline backtick spans and brackets are pre-matched in O(n), and failed
 *   emphasis closers are memoized per delimiter so 64 KiB hostile inputs
 *   finish in milliseconds (no quadratic rescan or ReDoS). Block nesting is
 *   depth-capped so deeply nested blockquotes/lists cannot overflow the stack.
 * - Intentionally literal (not needed by release notes): HTML entities
 *   (including inside link URLs), pipe tables, hard line breaks, setext
 *   headings, reference links, `<mailto:...>`, indented code blocks, lazy
 *   blockquote continuations, and asymmetric `***a** b*`.
 *
 * Guarded by Markdown.test.tsx (XSS/hostile-input, 64 KiB DoS, and formatting tests).
 */

import { Fragment, type ReactNode } from "react";

const ESCAPABLE = new Set("\\`*_{}[]()#+-.!~<>|\"'");
const MAX_BLOCK_DEPTH = 32;

function isAlphaNum(ch: string | undefined): boolean {
  return ch !== undefined && /[A-Za-z0-9]/.test(ch);
}

/**
 * Validates a markdown link target against an explicit protocol allowlist.
 * Returns the trimmed href if safe, or null if it must be rendered as text.
 */
export function safeHref(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  // Reject ASCII control characters (browsers strip tabs/newlines before scheme parsing).
  if (/[\u0000-\u001f\u007f]/.test(trimmed)) return null;
  // Reject protocol-relative URLs including backslash forms (//, \\, /\, \/).
  if (/^[\\/]{2}/.test(trimmed)) return null;
  const firstPathSep = trimmed.search(/[/?\\]/);
  const entityHead = firstPathSep === -1 ? trimmed : trimmed.slice(0, firstPathSep);
  // Reject entity-obfuscated pseudo-schemes (e.g. `javascript&#58;alert(1)`,
  // `javascript&#x3a;`, `javascript&colon;`) before the first path/query
  // separator (not `#`, since numeric entities contain `#`) so they render as
  // plain text. Pure same-page `#fragment` links are allowed.
  if (!trimmed.startsWith("#") && /&(?:#\d+|#x[0-9a-f]+|[a-z]+);/i.test(entityHead)) {
    return null;
  }
  const firstSep = trimmed.search(/[/?#\\]/);
  const colon = trimmed.indexOf(":");
  if (colon !== -1) {
    if (firstSep === -1 || colon < firstSep) {
      const scheme = trimmed.slice(0, colon).toLowerCase();
      if (scheme !== "http" && scheme !== "https" && scheme !== "mailto") {
        return null;
      }
      if ((scheme === "http" || scheme === "https") && !trimmed.slice(colon + 1).startsWith("//")) {
        return null;
      }
    }
  }
  return trimmed;
}

interface InlineIndex {
  /** Maps an opening backtick run's start index to `{ len, close }` when matched. */
  codeSpans: Map<number, { len: number; close: number }>;
  /** Maps an opening `[` index to its matching `]` index (outside code spans). */
  brackets: Map<number, number>;
  /** Earliest position at which a delimiter had no valid closing match, keyed by `${delim}:${end}`. */
  noCloseAfter: Map<string, number>;
  /** Earliest position at which a delimiter char (`)`, `>`, `"`, `'`) does not appear before `end`. */
  noCharAfter: Map<string, number>;
}

/** Pre-match all backtick code spans and square brackets in O(n). */
function buildInlineIndex(text: string): InlineIndex {
  const runs: Array<{ start: number; len: number }> = [];
  const byLen = new Map<number, number[]>();
  let i = 0;
  while (i < text.length) {
    if (text[i] === "`") {
      const start = i;
      while (i < text.length && text[i] === "`") i++;
      const len = i - start;
      const runIdx = runs.length;
      runs.push({ start, len });
      let list = byLen.get(len);
      if (!list) {
        list = [];
        byLen.set(len, list);
      }
      list.push(runIdx);
    } else {
      i++;
    }
  }

  const codeSpans = new Map<number, { len: number; close: number }>();
  const cursorByLen = new Map<number, number>();
  let r = 0;
  while (r < runs.length) {
    const { start, len } = runs[r];
    const list = byLen.get(len)!;
    let c = cursorByLen.get(len) ?? 0;
    while (c < list.length && list[c] <= r) c++;
    cursorByLen.set(len, c);
    if (c < list.length) {
      const closeRunIdx = list[c];
      codeSpans.set(start, { len, close: runs[closeRunIdx].start });
      cursorByLen.set(len, c + 1);
      r = closeRunIdx + 1;
    } else {
      r++;
    }
  }

  const brackets = new Map<number, number>();
  const stack: number[] = [];
  i = 0;
  while (i < text.length) {
    const ch = text[i];
    if (ch === "\\" && i + 1 < text.length && ESCAPABLE.has(text[i + 1])) {
      i += 2;
      continue;
    }
    if (ch === "`") {
      const span = codeSpans.get(i);
      if (span) {
        i = span.close + span.len;
        continue;
      }
      while (i < text.length && text[i] === "`") i++;
      continue;
    }
    if (ch === "[") {
      stack.push(i);
    } else if (ch === "]" && stack.length > 0) {
      brackets.set(stack.pop()!, i);
    }
    i++;
  }

  return { codeSpans, brackets, noCloseAfter: new Map(), noCharAfter: new Map() };
}

/** O(1)-memoized forward indexOf for a single character inside `[from, end)`. */
function findCharBefore(text: string, ch: string, from: number, end: number, idx: InlineIndex): number {
  const key = `${ch}:${end}`;
  const deadFrom = idx.noCharAfter.get(key);
  if (deadFrom !== undefined && from >= deadFrom) return -1;
  const pos = text.indexOf(ch, from);
  if (pos < 0 || pos >= end) {
    if (deadFrom === undefined || from < deadFrom) idx.noCharAfter.set(key, from);
    return -1;
  }
  return pos;
}

/** Find matching closing delimiter for `*`, `**`, `***`, `_`, `__`, `___` in amortized O(n). */
function findClosingDelim(
  text: string,
  from: number,
  end: number,
  delim: string,
  idx: InlineIndex,
): number {
  const memoKey = `${delim}:${end}`;
  const deadFrom = idx.noCloseAfter.get(memoKey);
  if (deadFrom !== undefined && from >= deadFrom) return -1;

  const ch = delim[0];
  const dLen = delim.length;
  const isUnderscore = ch === "_";
  let i = from;
  while (i < end) {
    const c = text[i];
    if (c === "\\" && i + 1 < end && ESCAPABLE.has(text[i + 1])) {
      i += 2;
      continue;
    }
    if (c === "`") {
      const span = idx.codeSpans.get(i);
      if (span && span.close + span.len <= end) {
        i = span.close + span.len;
        continue;
      }
      while (i < end && text[i] === "`") i++;
      continue;
    }
    if (c === ch) {
      let run = 0;
      while (i + run < end && text[i + run] === ch) run++;
      const prev = text[i - 1];
      const nextAfterRun = text[i + run];
      const precededBySpace = prev === undefined || /\s/.test(prev);
      const midWordUnderscore = isUnderscore && isAlphaNum(nextAfterRun);

      // A run of length >= dLen can close `delim` unless we are looking for a
      // single delimiter and hit an exact doubled `**`/`__` (which opens/closes
      // inner strong emphasis, e.g. `*a **b** c*`). A triple `***` CAN close an
      // inner single `*` inside `**Note *this***` (leaving `**` for the outer
      // strong) or a double `**` (leaving `*` for outer em).
      const canClose =
        !precededBySpace &&
        !midWordUnderscore &&
        i > from &&
        run >= dLen &&
        !(dLen === 1 && run === 2);

      if (canClose) {
        // When closing with a longer run (e.g. `***` closing outer `**` in
        // `**Note *this***` or outer `*` in `*Note **this***`), take the
        // trailing `dLen` chars so the leading chars stay inside to close the
        // inner emphasis cleanly.
        return i + (run - dLen);
      }
      i += run;
      continue;
    }
    i++;
  }

  if (deadFrom === undefined || from < deadFrom) {
    idx.noCloseAfter.set(memoKey, from);
  }
  return -1;
}

const MAX_LINK_PAREN_DEPTH = 32;

/** Parse `[label](url "optional title")` starting at `[` (index `start`) using pre-matched brackets. */
function parseLink(
  text: string,
  start: number,
  end: number,
  idx: InlineIndex,
): { labelStart: number; labelEnd: number; rawHref: string; title?: string; end: number } | null {
  const closeBracket = idx.brackets.get(start);
  if (closeBracket === undefined || closeBracket >= end || text[closeBracket + 1] !== "(") {
    return null;
  }
  // If no `)` exists anywhere in `[closeBracket + 2, end)`, fail in O(1).
  if (findCharBefore(text, ")", closeBracket + 2, end, idx) < 0) {
    return null;
  }

  // Parse `(destination [title])`, handling balanced parentheses (capped at 32) and `<url>`.
  let j = closeBracket + 2;
  while (j < end && /\s/.test(text[j])) j++;
  let rawHref = "";
  if (text[j] === "<") {
    const gt = findCharBefore(text, ">", j + 1, end, idx);
    if (gt < 0) return null;
    rawHref = text.slice(j + 1, gt);
    // CommonMark §6.3 forbids unescaped `<` and line endings inside `<dest>`;
    // rejecting `<` also guarantees only the last opener before a `>` reaches
    // the trailing whitespace/title scan (linear time on repeated `[a](<`).
    if (rawHref.includes("<") || rawHref.includes("\n")) return null;
    j = gt + 1;
  } else {
    let parenDepth = 0;
    const destStart = j;
    while (j < end) {
      const ch = text[j];
      if (ch === "\\" && j + 1 < end && ESCAPABLE.has(text[j + 1])) {
        j += 2;
        continue;
      }
      if (ch === "(") {
        parenDepth++;
        if (parenDepth > MAX_LINK_PAREN_DEPTH) return null;
      } else if (ch === ")") {
        if (parenDepth === 0) break;
        parenDepth--;
      } else if (/\s/.test(ch)) {
        break;
      }
      j++;
    }
    rawHref = text.slice(destStart, j).replace(/\\([\\`*_{}[\]()#+-.!~<>|"'])/g, "$1");
  }

  while (j < end && /\s/.test(text[j])) j++;
  let title: string | undefined;
  if (text[j] === '"' || text[j] === "'") {
    const quote = text[j];
    const closeQ = findCharBefore(text, quote, j + 1, end, idx);
    if (closeQ < 0) return null;
    title = text.slice(j + 1, closeQ);
    j = closeQ + 1;
    while (j < end && /\s/.test(text[j])) j++;
  }
  if (j >= end || text[j] !== ")") return null;

  return {
    labelStart: start + 1,
    labelEnd: closeBracket,
    rawHref,
    title,
    end: j + 1,
  };
}

function renderInlineSlice(
  text: string,
  start: number,
  end: number,
  idx: InlineIndex,
  keyPrefix: string,
  depth: number,
  inLink: boolean,
): ReactNode[] {
  const out: ReactNode[] = [];
  let buf = "";
  let k = 0;
  const flush = () => {
    if (buf) {
      out.push(buf);
      buf = "";
    }
  };

  let i = start;
  while (i < end) {
    const ch = text[i];

    // Backslash escape for ASCII punctuation.
    if (ch === "\\" && i + 1 < end && ESCAPABLE.has(text[i + 1])) {
      buf += text[i + 1];
      i += 2;
      continue;
    }

    // Inline code span (`...` or ``...``), O(1) lookup from pre-pass.
    if (ch === "`") {
      const span = idx.codeSpans.get(i);
      if (span && span.close + span.len <= end) {
        flush();
        let code = text.slice(i + span.len, span.close).replace(/\n/g, " ");
        if (code.length >= 2 && code.startsWith(" ") && code.endsWith(" ") && /[^ ]/.test(code)) {
          code = code.slice(1, -1);
        }
        out.push(<code key={`${keyPrefix}-c${k++}`}>{code}</code>);
        i = span.close + span.len;
        continue;
      }
      let ticks = 0;
      while (i + ticks < end && text[i + ticks] === "`") ticks++;
      buf += text.slice(i, i + ticks);
      i += ticks;
      continue;
    }

    // Autolink <https://...> / <http://...>.
    if (ch === "<") {
      const gt = text.indexOf(">", i + 1);
      if (gt > i + 1 && gt < end) {
        const inner = text.slice(i + 1, gt);
        if (/^https?:\/\/[^\s<>]+$/i.test(inner)) {
          const href = safeHref(inner);
          if (href) {
            flush();
            if (inLink) {
              out.push(href);
            } else {
              out.push(
                <a key={`${keyPrefix}-a${k++}`} href={href} target="_blank" rel="noreferrer noopener">
                  {href}
                </a>,
              );
            }
            i = gt + 1;
            continue;
          }
        }
      }
    }

    // Markdown image `![alt](url)`: never render <img> (prevents tracking pixels
    // and external fetches); degrade to plain alt text.
    if (ch === "!" && text[i + 1] === "[" && depth < 6) {
      const img = parseLink(text, i + 1, end, idx);
      if (img) {
        flush();
        const altNodes = renderInlineSlice(text, img.labelStart, img.labelEnd, idx, `${keyPrefix}-m${k}`, depth + 1, true);
        out.push(<Fragment key={`${keyPrefix}-m${k++}`}>{altNodes}</Fragment>);
        i = img.end;
        continue;
      }
    }

    // Markdown link [label](url).
    if (ch === "[" && depth < 6) {
      const link = parseLink(text, i, end, idx);
      if (link) {
        flush();
        const href = inLink ? null : safeHref(link.rawHref);
        const labelNodes = renderInlineSlice(
          text,
          link.labelStart,
          link.labelEnd,
          idx,
          `${keyPrefix}-l${k}`,
          depth + 1,
          true,
        );
        if (href) {
          out.push(
            <a
              key={`${keyPrefix}-a${k++}`}
              href={href}
              title={link.title}
              target="_blank"
              rel="noreferrer noopener"
            >
              {labelNodes}
            </a>,
          );
        } else {
          // Unsafe scheme or already inside a link: render label text only, never nested <a>.
          out.push(<Fragment key={`${keyPrefix}-u${k++}`}>{labelNodes}</Fragment>);
        }
        i = link.end;
        continue;
      }
    }

    // Emphasis: triple (*** / ___), double (** / __), single (* / _).
    if ((ch === "*" || ch === "_") && depth < 6) {
      let run = 0;
      while (i + run < end && text[i + run] === ch) run++;
      const prev = text[i - 1];
      const nextAfterRun = text[i + run];
      const followedBySpace = nextAfterRun === undefined || /\s/.test(nextAfterRun);
      // CommonMark intraword underscore rule: `_` inside identifiers like
      // `QUASAR_VULKAN_H264` is literal, never emphasis.
      const intrawordUnderscore = ch === "_" && isAlphaNum(prev);
      if (!followedBySpace && !intrawordUnderscore && run <= 3) {
        const trySizes = run === 3 ? [3, 2, 1] : run === 2 ? [2, 1] : [1];
        let matched = false;
        for (const dLen of trySizes) {
          const delim = ch.repeat(dLen);
          const close = findClosingDelim(text, i + dLen, end, delim, idx);
          if (close >= 0) {
            flush();
            const inner = renderInlineSlice(
              text,
              i + dLen,
              close,
              idx,
              `${keyPrefix}-e${k}`,
              depth + 1,
              inLink,
            );
            if (dLen === 3) {
              out.push(
                <em key={`${keyPrefix}-b${k++}`}>
                  <strong>{inner}</strong>
                </em>,
              );
            } else if (dLen === 2) {
              out.push(<strong key={`${keyPrefix}-s${k++}`}>{inner}</strong>);
            } else {
              out.push(<em key={`${keyPrefix}-i${k++}`}>{inner}</em>);
            }
            i = close + dLen;
            matched = true;
            break;
          }
        }
        if (matched) continue;
      }
      buf += text.slice(i, i + run);
      i += run;
      continue;
    }

    buf += ch;
    i++;
  }
  flush();
  return out;
}

function renderInline(text: string, keyPrefix: string): ReactNode[] {
  const idx = buildInlineIndex(text);
  return renderInlineSlice(text, 0, text.length, idx, keyPrefix, 0, false);
}

// Every line-matching regex uses the `s` (dotAll) flag so U+2028/U+2029 inside
// a line cannot cause `.` to fail and trigger quadratic backtracking on `\s+`.
const HEADING_RE = /^(#{1,6})\s+(.*)$/s;
const FENCE_RE = /^ {0,3}(`{3,}|~{3,})(.*)$/s;
const UL_RE = /^(\s*)([-*+])\s+(.*)$/s;
const OL_RE = /^(\s*)(\d{1,9})[.)]\s+(.*)$/s;
const BLOCKQUOTE_RE = /^ {0,3}>\s?(.*)$/s;

/** Linear-time thematic-break check (`---`, `***`, `___`) with zero regex backtracking. */
function isThematicBreak(line: string): boolean {
  let i = 0;
  while (i < line.length && i < 3 && line[i] === " ") i++;
  const marker = line[i];
  if (marker !== "*" && marker !== "-" && marker !== "_") return false;
  let count = 0;
  for (; i < line.length; i++) {
    const ch = line[i];
    if (ch === marker) count++;
    else if (ch !== " " && ch !== "\t") return false;
  }
  return count >= 3;
}

function matchFence(line: string): { fenceChar: string; fenceLen: number } | null {
  const m = FENCE_RE.exec(line);
  if (!m) return null;
  const fenceChar = m[1][0];
  // CommonMark §4.5: a backtick code fence's info string cannot contain backticks
  // (otherwise inline code starting a line like ```` ```make x``` runs it ````
  // would be misread as an opening fence).
  if (fenceChar === "`" && m[2].includes("`")) return null;
  return { fenceChar, fenceLen: m[1].length };
}

function isBlockStart(line: string): boolean {
  return (
    HEADING_RE.test(line) ||
    matchFence(line) !== null ||
    isThematicBreak(line) ||
    UL_RE.test(line) ||
    OL_RE.test(line) ||
    BLOCKQUOTE_RE.test(line)
  );
}

/** Trim optional CommonMark closing `###` sequence without regex backtracking. */
function trimHeadingClosingHashes(raw: string): string {
  let end = raw.length;
  while (end > 0 && (raw[end - 1] === " " || raw[end - 1] === "\t")) end--;
  let h = end;
  while (h > 0 && raw[h - 1] === "#") h--;
  if (h < end && (h === 0 || raw[h - 1] === " " || raw[h - 1] === "\t")) {
    end = h;
    while (end > 0 && (raw[end - 1] === " " || raw[end - 1] === "\t")) end--;
  }
  return raw.slice(0, end).trimStart();
}

function renderHeading(level: number, content: ReactNode[], key: string): ReactNode {
  switch (level) {
    case 1: return <h1 key={key}>{content}</h1>;
    case 2: return <h2 key={key}>{content}</h2>;
    case 3: return <h3 key={key}>{content}</h3>;
    case 4: return <h4 key={key}>{content}</h4>;
    case 5: return <h5 key={key}>{content}</h5>;
    default: return <h6 key={key}>{content}</h6>;
  }
}

function renderBlocks(lines: string[], keyPrefix: string, blockDepth = 0): ReactNode[] {
  if (blockDepth >= MAX_BLOCK_DEPTH) {
    const flat = lines.join("\n").trim();
    return flat ? [<p key={`${keyPrefix}-cap`}>{flat}</p>] : [];
  }

  const blocks: ReactNode[] = [];
  let i = 0;
  let k = 0;

  while (i < lines.length) {
    const line = lines[i];

    // Skip blank lines.
    if (line.trim() === "") {
      i++;
      continue;
    }

    // Fenced code block (``` or ~~~).
    const fence = matchFence(line);
    if (fence) {
      const { fenceChar, fenceLen } = fence;
      const codeLines: string[] = [];
      const closeRe = new RegExp(`^ {0,3}${fenceChar}{${fenceLen},}\\s*$`);
      i++;
      while (i < lines.length) {
        if (closeRe.test(lines[i])) {
          i++;
          break;
        }
        codeLines.push(lines[i]);
        i++;
      }
      blocks.push(
        <pre key={`${keyPrefix}-pre${k++}`}>
          <code>{codeLines.join("\n") + (codeLines.length ? "\n" : "")}</code>
        </pre>,
      );
      continue;
    }

    // ATX heading (# .. ######).
    const heading = HEADING_RE.exec(line);
    if (heading) {
      const level = heading[1].length;
      const text = trimHeadingClosingHashes(heading[2]);
      blocks.push(renderHeading(level, renderInline(text, `${keyPrefix}-h${k}`), `${keyPrefix}-h${k}`));
      k++;
      i++;
      continue;
    }

    // Thematic break (---, ***, ___).
    if (isThematicBreak(line)) {
      blocks.push(<hr key={`${keyPrefix}-hr${k++}`} />);
      i++;
      continue;
    }

    // Blockquote (> ...).
    if (BLOCKQUOTE_RE.test(line)) {
      const quoted: string[] = [];
      while (i < lines.length) {
        const bm = BLOCKQUOTE_RE.exec(lines[i]);
        if (!bm) break;
        quoted.push(bm[1]);
        i++;
      }
      blocks.push(
        <blockquote key={`${keyPrefix}-bq${k++}`}>
          {renderBlocks(quoted, `${keyPrefix}-bq${k}`, blockDepth + 1)}
        </blockquote>,
      );
      continue;
    }

    // Unordered or ordered list.
    const ulMatch = UL_RE.exec(line);
    const olMatch = ulMatch ? null : OL_RE.exec(line);
    if (ulMatch || olMatch) {
      const ordered = !!olMatch;
      const baseIndent = (ulMatch ?? olMatch)![1].length;
      const startNum = olMatch ? Number(olMatch[2]) : 1;
      const items: Array<{ lines: string[]; contentIndent: number }> = [];
      let loose = false;

      while (i < lines.length) {
        const cur = lines[i];
        const m = ordered ? OL_RE.exec(cur) : UL_RE.exec(cur);
        if (m && m[1].length === baseIndent) {
          const contentIndent = cur.length - m[3].length;
          items.push({ lines: [m[3]], contentIndent });
          i++;
          continue;
        }
        if (cur.trim() === "") {
          // Consume the entire blank run at once (O(n) even on 60 KiB blank runs).
          let j = i;
          while (j < lines.length && lines[j].trim() === "") j++;
          if (j >= lines.length) {
            i = j;
            break;
          }
          const next = lines[j];
          const nextItem = ordered ? OL_RE.exec(next) : UL_RE.exec(next);
          if (nextItem && nextItem[1].length === baseIndent) {
            loose = true;
            i = j;
            continue;
          }
          const nextIndent = next.length - next.trimStart().length;
          if (nextIndent > baseIndent && items.length > 0) {
            items[items.length - 1].lines.push("");
            i = j;
            continue;
          }
          i = j;
          break;
        }
        // Continuation line or nested block belonging to the current item.
        const indent = cur.length - cur.trimStart().length;
        if (items.length > 0 && (indent > baseIndent || !isBlockStart(cur))) {
          const item = items[items.length - 1];
          const strip = Math.min(indent, item.contentIndent);
          item.lines.push(cur.slice(strip));
          i++;
          continue;
        }
        break;
      }

      const listKey = `${keyPrefix}-${ordered ? "ol" : "ul"}${k++}`;
      const renderedItems = items.map(({ lines: itemLines }, idx) => {
        const itemKey = `${listKey}-li${idx}`;
        const hasBlank = itemLines.some((l, li) => li > 0 && l.trim() === "");
        const firstBlockIdx = itemLines.findIndex((l, li) => li > 0 && isBlockStart(l));
        if (loose || hasBlank) {
          return <li key={itemKey}>{renderBlocks(itemLines, itemKey, blockDepth + 1)}</li>;
        }
        if (firstBlockIdx > 0) {
          const lead = itemLines.slice(0, firstBlockIdx).join("\n").trim();
          const rest = itemLines.slice(firstBlockIdx);
          return (
            <li key={itemKey}>
              {renderInline(lead, `${itemKey}-lead`)}
              {renderBlocks(rest, `${itemKey}-rest`, blockDepth + 1)}
            </li>
          );
        }
        return <li key={itemKey}>{renderInline(itemLines.join("\n").trim(), itemKey)}</li>;
      });

      blocks.push(
        ordered ? (
          <ol key={listKey} start={startNum !== 1 ? startNum : undefined}>
            {renderedItems}
          </ol>
        ) : (
          <ul key={listKey}>{renderedItems}</ul>
        ),
      );
      continue;
    }

    // Paragraph: collect lines until a blank line or another block opener.
    const para: string[] = [line];
    i++;
    while (i < lines.length && lines[i].trim() !== "" && !isBlockStart(lines[i])) {
      para.push(lines[i]);
      i++;
    }
    blocks.push(
      <p key={`${keyPrefix}-p${k++}`}>{renderInline(para.join("\n"), `${keyPrefix}-p${k}`)}</p>,
    );
  }

  return blocks;
}

export function Markdown({ children }: { children: string }) {
  const lines = (children ?? "").replace(/\r\n?/g, "\n").split("\n");
  return <div className="release-notes">{renderBlocks(lines, "md")}</div>;
}
