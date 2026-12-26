// Release notes are a third party's text rendered in an admin's session, so
// the sanitising and DoS-safety paths are pinned here rather than assumed.

import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { Markdown, safeHref } from "./Markdown";

describe("Markdown", () => {
  it("renders a script tag as text and never as a script element", () => {
    const { container } = render(
      <Markdown>{`### Fixed\n\n<script>window.__pwned = true</script>\n\n- a thing\n`}</Markdown>,
    );

    expect(container.querySelector("script")).toBeNull();
    expect((window as unknown as { __pwned?: boolean }).__pwned).toBeUndefined();
    // The heading and list still render, so sanitising did not eat the notes.
    expect(screen.getByRole("heading", { name: "Fixed" })).toBeInTheDocument();
    expect(screen.getByText("a thing")).toBeInTheDocument();
  });

  it("strips an inline event handler and a javascript: link", () => {
    const { container } = render(
      <Markdown>{`<img src=x onerror="window.__pwned = true">\n\n[click](javascript:alert(1))\n`}</Markdown>,
    );

    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("a")).toBeNull();
    expect(container.textContent).toContain("click");
  });

  it("opens an upstream link away from the console without a window handle", () => {
    const { container } = render(<Markdown>{`[release](https://github.com/x/y)`}</Markdown>);
    const link = container.querySelector("a");
    expect(link).toHaveAttribute("href", "https://github.com/x/y");
    expect(link).toHaveAttribute("target", "_blank");
    expect(link?.getAttribute("rel") ?? "").toContain("noopener");
    expect(link?.getAttribute("rel") ?? "").toContain("noreferrer");
  });

  describe("hostile inputs and XSS vectors", () => {
    const hostileCases: Array<[string, string]> = [
      ["mixed-case javascript scheme", "[x](JaVaScRiPt:alert(1))"],
      ["whitespace-padded javascript scheme", "[x](   javascript:alert(1))"],
      ["tab-obfuscated javascript scheme", "[x](java\tscript:alert(1))"],
      ["newline-obfuscated javascript scheme", "[x](java\nscript:alert(1))"],
      ["control-char prefixed javascript scheme", "[x](\u0001javascript:alert(1))"],
      ["angle-bracket javascript scheme", "[x](<javascript:alert(1)>)"],
      ["data URI", "[x](data:text/html,<script>alert(1)</script>)"],
      ["vbscript URI", "[x](vbscript:msgbox(1))"],
      ["file URI", "[x](file:///etc/passwd)"],
      ["blob URI", "[x](blob:https://example.com/1234)"],
      ["protocol-relative URL", "[x](//evil.example/phish)"],
      ["backslash protocol-relative \\\\", "[x](<\\\\evil.example/phish>)"],
      ["mixed-slash protocol-relative /\\", "[x](</\\evil.example/phish>)"],
      ["mixed-slash protocol-relative \\/", "[x](<\\/evil.example/phish>)"],
      ["malformed http without slashes", "[x](http:evil.example)"],
      ["raw SVG onload", `<svg onload="window.__pwned=1"><script>alert(1)</script></svg>`],
      ["raw iframe srcdoc", `<iframe srcdoc="<script>alert(1)</script>"></iframe>`],
      ["raw anchor with javascript href", `<a href="javascript:alert(1)" onclick="alert(2)">click</a>`],
      ["raw style tag", `<style>body{display:none}</style>`],
      ["nested link trying to smuggle javascript", `[[inner](javascript:alert(1))](javascript:alert(2))`],
      ["markdown image tag (no <img> rendered)", `![alt](https://evil.example/tracker.png)`],
    ];

    it.each(hostileCases)("neutralizes %s", (_name, input) => {
      const { container } = render(<Markdown>{input}</Markdown>);
      expect(container.querySelector("script, img, svg, iframe, style, object, embed")).toBeNull();
      for (const a of Array.from(container.querySelectorAll("a"))) {
        const href = a.getAttribute("href") ?? "";
        expect(href).not.toMatch(/^\s*(javascript|data|vbscript|file|blob):/i);
        expect(href).not.toMatch(/^[\\/]{2}/);
      }
      expect((window as unknown as { __pwned?: boolean }).__pwned).toBeUndefined();
    });

    it("never emits nested <a> elements inside links, badge links, or autolinks", () => {
      const { container } = render(
        <Markdown>{`[a [b](https://b.example) c](https://a.example)\n\n[![badge](https://img.example/b.svg)](https://a.example)\n\n[a <https://b.example> c](https://a.example)`}</Markdown>,
      );
      expect(container.querySelector("a a")).toBeNull();
      expect(container.querySelector("img")).toBeNull();
      const links = Array.from(container.querySelectorAll("a"));
      expect(links.map((a) => a.getAttribute("href"))).toEqual([
        "https://a.example",
        "https://a.example",
        "https://a.example",
      ]);
      expect(links[0].textContent).toBe("a b c");
      expect(links[1].textContent).toBe("badge");
      expect(links[2].textContent).toBe("a https://b.example c");
    });

    it("safeHref allowlists only http(s), mailto, and safe relative paths", () => {
      expect(safeHref("https://github.com/accreleus/quasar")).toBe("https://github.com/accreleus/quasar");
      expect(safeHref("http://example.com/path")).toBe("http://example.com/path");
      expect(safeHref("mailto:ops@example.com")).toBe("mailto:ops@example.com");
      expect(safeHref("docs/upgrading.md#signing")).toBe("docs/upgrading.md#signing");

      expect(safeHref("")).toBeNull();
      expect(safeHref("javascript:alert(1)")).toBeNull();
      expect(safeHref("JAVASCRIPT:alert(1)")).toBeNull();
      expect(safeHref("java\tscript:alert(1)")).toBeNull();
      expect(safeHref("data:text/html,hi")).toBeNull();
      expect(safeHref("vbscript:foo")).toBeNull();
      expect(safeHref("//evil.example/x")).toBeNull();
      expect(safeHref("\\\\evil.example/x")).toBeNull();
      expect(safeHref("/\\evil.example/x")).toBeNull();
      expect(safeHref("\\/evil.example/x")).toBeNull();
      expect(safeHref("/\t/evil.example")).toBeNull();
      expect(safeHref("/\n/evil.example")).toBeNull();
      expect(safeHref("javascript&#58;alert(1)")).toBeNull();
      expect(safeHref("javascript&#x3a;alert(1)")).toBeNull();
      expect(safeHref("javascript&colon;alert(1)")).toBeNull();
      expect(safeHref("#upgrading")).toBe("#upgrading");
      expect(safeHref("http:evil.example")).toBeNull();
      expect(safeHref("ftp://example.com/file")).toBeNull();
      expect(safeHref("tel:+1234567890")).toBeNull();
      expect(safeHref("file:///etc/passwd")).toBeNull();
      expect(safeHref("blob:https://example.com/1")).toBeNull();
      expect(safeHref("custom+scheme:payload")).toBeNull();
    });

    it("limits link and image targets to http, https, mailto, and relative paths and renders disallowed targets as plain text", () => {
      const allowedLinks: Array<[string, string]> = [
        ["https", "[a](https://example.com/path?q=1#h)"],
        ["http", "[a](http://example.com/path)"],
        ["mailto", "[a](mailto:ops@example.com)"],
        ["relative", "[a](docs/upgrading.md#step-1)"],
      ];
      for (const [_kind, md] of allowedLinks) {
        const { container, unmount } = render(<Markdown>{md}</Markdown>);
        const a = container.querySelector("a");
        expect(a).not.toBeNull();
        expect(a?.getAttribute("target")).toBe("_blank");
        expect(a?.getAttribute("rel")).toContain("noopener");
        expect(a?.getAttribute("rel")).toContain("noreferrer");
        unmount();
      }

      const disallowedLinks: Array<[string, string]> = [
        ["javascript", "[click](javascript:alert(1))"],
        ["vbscript", "[click](vbscript:msgbox(1))"],
        ["data", "[click](data:text/html,<script>alert(1)</script>)"],
        ["blob", "[click](blob:https://example.com/abc)"],
        ["file", "[click](file:///etc/passwd)"],
        ["ftp", "[click](ftp://files.example.com/a)"],
        ["tel", "[click](tel:+15551234567)"],
        ["protocol-relative //", "[click](//evil.example/phish)"],
        ["protocol-relative \\\\", "[click](<\\\\evil.example/phish>)"],
        ["protocol-relative /\\", "[click](</\\evil.example/phish>)"],
        ["protocol-relative \\/", "[click](<\\/evil.example/phish>)"],
        ["tab-split protocol-relative /\\t/", "[click](</\t/evil.example/phish>)"],
        ["newline-split protocol-relative /\\n/", "[click](</\n/evil.example/phish>)"],
        ["entity-obfuscated javascript scheme", "[click](javascript&#58;alert(1))"],
        ["autolink javascript", "<javascript:alert(1)>"],
        ["autolink data", "<data:text/html,hi>"],
      ];
      for (const [_kind, md] of disallowedLinks) {
        const { container, unmount } = render(<Markdown>{md}</Markdown>);
        expect(container.querySelector("a")).toBeNull();
        expect(container.querySelector("img")).toBeNull();
        expect(container.textContent).toBeTruthy();
        unmount();
      }

      // Markdown images never emit <img> or <a> for any scheme (allowed or disallowed):
      // they always degrade to inert plain alt text, preventing tracking fetches and XSS.
      const imageCases = [
        "![ok](https://example.com/pic.png)",
        "![ok](http://example.com/pic.png)",
        "![ok](mailto:ops@example.com)",
        "![ok](docs/pic.png)",
        "![bad](javascript:alert(1))",
        "![bad](data:image/svg+xml,<svg onload=alert(1)>)",
        "![bad](vbscript:msgbox(1))",
        "![bad](file:///etc/passwd)",
        "![bad](ftp://example.com/pic.png)",
        "![bad](//evil.example/pic.png)",
        "![<img src=x onerror=alert(1)>](javascript:alert(1))",
      ];
      for (const md of imageCases) {
        const { container, unmount } = render(<Markdown>{md}</Markdown>);
        expect(container.querySelector("img")).toBeNull();
        expect(container.querySelector("a")).toBeNull();
        expect(container.querySelector("svg, script")).toBeNull();
        unmount();
      }
    });

    it("escapes raw HTML, attributes, and entities in every position (links, headings, code, tables, nested lists, blockquotes)", () => {
      // Pin the link label + title position explicitly so a broken link parse cannot make it vacuous.
      const hostileTitle = 't" onmouseover="alert(1) <img>';
      {
        const { container, unmount } = render(
          <Markdown>{`[<b>bold</b> <img src=x onerror=alert(1)> &lt;script&gt; &#x3c;svg&#x3e;](https://example.com '${hostileTitle}')`}</Markdown>,
        );
        const a = container.querySelector("a");
        expect(a).not.toBeNull();
        expect(a?.getAttribute("href")).toBe("https://example.com");
        expect(a?.getAttribute("title")).toBe(hostileTitle);
        expect(Array.from(a!.attributes).map((attr) => attr.name).sort()).toEqual([
          "href",
          "rel",
          "target",
          "title",
        ]);
        expect(container.querySelector("script, img, svg, b")).toBeNull();
        expect(container.innerHTML).toContain("&lt;b&gt;bold&lt;/b&gt;");
        expect(container.innerHTML).toContain("&amp;lt;script&amp;gt;");
        unmount();
      }

      const positions: Array<[string, string, string]> = [
        [
          "inside headings",
          `### <script>alert(1)</script> <img src=x onerror=1> &amp; &#60;b&#62;`,
          "&lt;script&gt;alert(1)&lt;/script&gt;",
        ],
        [
          "inside inline code",
          "Run `<script>alert(1)</script> <img onerror=1> &lt;svg&gt;` now.",
          "&lt;script&gt;alert(1)&lt;/script&gt;",
        ],
        [
          "inside fenced code",
          "```html\n<script>alert(1)</script>\n<img src=x onerror=alert(1)>\n&lt;svg onload=1&gt; &#x3c;iframe&#x3e;\n```",
          "&lt;script&gt;alert(1)&lt;/script&gt;",
        ],
        [
          "inside tables",
          "| <script>alert(1)</script> | <img src=x onerror=1> |\n| --- | --- |\n| [bad](javascript:alert(1)) | &lt;svg onload=1&gt; &#60;a&#62; |",
          "&lt;script&gt;alert(1)&lt;/script&gt;",
        ],
        [
          "inside nested lists",
          "- outer <script>x</script> &lt;b&gt;\n  - nested <img src=x onerror=1> [bad](javascript:alert(1)) &#x3c;iframe&#x3e;\n    1. deep <svg onload=1> ![<img onerror=1>](javascript:alert(1))",
          "&lt;script&gt;x&lt;/script&gt;",
        ],
        [
          "inside blockquotes",
          `> <script>alert(1)</script> <a href="javascript:alert(1)" onclick="alert(2)">x</a> &lt;style&gt;`,
          "&lt;script&gt;alert(1)&lt;/script&gt;",
        ],
        [
          "past block nesting depth cap",
          "> ".repeat(35) + "<script>alert(1)</script>",
          "&lt;script&gt;alert(1)&lt;/script&gt;",
        ],
      ];

      for (const [pos, md, expectedEscaped] of positions) {
        const { container, unmount } = render(<Markdown>{md}</Markdown>);
        // No forbidden or raw-HTML elements may ever be constructed.
        expect(
          container.querySelector("script, img, svg, iframe, style, object, embed, b, table"),
          `${pos}: unexpected raw HTML element`,
        ).toBeNull();
        // No element may carry an inline event handler attribute (on*).
        for (const el of Array.from(container.querySelectorAll("*"))) {
          for (const attr of Array.from(el.attributes)) {
            expect(attr.name.toLowerCase(), `${pos}: event handler attribute`).not.toMatch(/^on/);
          }
        }
        // Raw HTML and entities must remain escaped in the serialized DOM.
        expect(container.innerHTML, `${pos}: escaped HTML`).toContain(expectedEscaped);
        expect(container.innerHTML, `${pos}: no raw script tag`).not.toContain("<script>");
        unmount();
      }
    });

    it("handles 64 KiB adversarial delimiter, bracket, blank-line, heading, and quote inputs in linear time", () => {
      // Growing backtick runs that never pair + repeated unclosed openers (64 KiB = NotesMaxBytes).
      let growingTicks = "";
      for (let n = 1; growingTicks.length < 32_768; n++) growingTicks += "`".repeat(n) + " ";
      const cases = [
        "[".repeat(32_768) + growingTicks,
        "*a ".repeat(11_000) + growingTicks,
        "_a ".repeat(22_000),
        "*a ".repeat(22_000),
        "[".repeat(65_536),
        "[a](".repeat(16_384),
        "[a](".repeat(16_384) + ")",
        "![a](".repeat(13_000) + ")",
        "[a](<".repeat(6_553) + ">" + " ".repeat(32_768) + "x)",
        "[a](<".repeat(6_553) + '> "t"' + " ".repeat(32_768) + "x)",
        "[" + "*a ".repeat(20_000) + "](https://example.com)",
        "**b " + "_a ".repeat(20_000) + "b**",
        "# " + " ".repeat(60_000) + "x\u2028y",
        "- " + " ".repeat(60_000) + "x\u2028y",
        "1. " + " ".repeat(60_000) + "x\u2028y",
        "- item\n" + "\n".repeat(60_000) + "  tail",
        "### head" + " ".repeat(60_000) + "x",
        "> ".repeat(2_000) + "deep",
      ];
      for (const payload of cases) {
        const t0 = performance.now();
        const { unmount } = render(<Markdown>{payload}</Markdown>);
        const elapsedMs = performance.now() - t0;
        unmount();
        expect(elapsedMs).toBeLessThan(500);
      }
    });
  });

  describe("release-notes formatting", () => {
    it("renders headings, lists, paragraphs, code spans, fences, emphasis, and links", () => {
      const md = [
        "### Added",
        "",
        "Intro with **bold**, *italic*, `QUASAR_VULKAN_H264`, and [docs](docs/configuration.md).",
        "",
        "- First item with `inline_code` and a [link](https://example.com/a_(b)).",
        "- Second item",
        "  - Nested bullet",
        "",
        "```sh",
        "echo hello <world>",
        "```",
      ].join("\n");
      const { container } = render(<Markdown>{md}</Markdown>);
      expect(container.querySelector("h3")?.textContent).toBe("Added");
      expect(container.querySelector("strong")?.textContent).toBe("bold");
      expect(container.querySelector("em")?.textContent).toBe("italic");
      expect(container.querySelector("code")?.textContent).toBe("QUASAR_VULKAN_H264");
      expect(container.querySelectorAll("em")).toHaveLength(1);
      expect(container.querySelectorAll("ul")).toHaveLength(2);
      expect(container.querySelector("pre > code")?.textContent).toBe("echo hello <world>\n");
      const links = Array.from(container.querySelectorAll("a"));
      expect(links.map((a) => a.getAttribute("href"))).toEqual([
        "docs/configuration.md",
        "https://example.com/a_(b)",
      ]);
    });

    it("handles triple and nested emphasis cleanly", () => {
      const { container } = render(
        <Markdown>{`***Breaking:*** **Note *this*** and *a **b** c* and *Note **that***.`}</Markdown>,
      );
      expect(container.querySelector("em > strong")?.textContent).toBe("Breaking:");
      expect(container.querySelector("strong > em")?.textContent).toBe("this");
      expect(container.querySelectorAll("strong").length).toBe(4);
      expect(container.textContent).toBe("Breaking: Note this and a b c and Note that.");
    });

    it("does not mistake a backtick-containing info string for a code fence", () => {
      const { container } = render(<Markdown>{"```make x``` runs it.\n\nNext line."}</Markdown>);
      expect(container.querySelector("pre")).toBeNull();
      expect(container.querySelector("code")?.textContent).toBe("make x");
      expect(container.textContent).toContain("runs it.");
      expect(container.textContent).toContain("Next line.");
    });

    it("preserves exact indentation for fenced code inside ordered lists", () => {
      const md = [
        "1. Run this:",
        "",
        "   ```sh",
        "   if true; then",
        "     echo ok",
        "   fi",
        "   ```",
      ].join("\n");
      const { container } = render(<Markdown>{md}</Markdown>);
      expect(container.querySelector("ol pre > code")?.textContent).toBe("if true; then\n  echo ok\nfi\n");
    });

    it("keeps intraword underscores literal in plain prose", () => {
      const { container } = render(
        <Markdown>{`Set QUASAR_VULKAN_H264 and app_launch_state without _emphasis_ breaking.`}</Markdown>,
      );
      expect(container.querySelectorAll("em")).toHaveLength(1);
      expect(container.querySelector("em")?.textContent).toBe("emphasis");
      expect(container.textContent).toContain("QUASAR_VULKAN_H264");
      expect(container.textContent).toContain("app_launch_state");
    });

    it("renders unknown syntax and unclosed delimiters as literal text", () => {
      const { container } = render(<Markdown>{`Unclosed **bold and \`code and [link(broken`}</Markdown>);
      expect(container.textContent).toBe("Unclosed **bold and `code and [link(broken");
    });
  });
});
