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

    it("never emits nested <a> elements inside links or badge links", () => {
      const { container } = render(
        <Markdown>{`[a [b](https://b.example) c](https://a.example)\n\n[![badge](https://img.example/b.svg)](https://a.example)`}</Markdown>,
      );
      expect(container.querySelector("a a")).toBeNull();
      expect(container.querySelector("img")).toBeNull();
      const links = Array.from(container.querySelectorAll("a"));
      expect(links.map((a) => a.getAttribute("href"))).toEqual([
        "https://a.example",
        "https://a.example",
      ]);
      expect(links[0].textContent).toBe("a b c");
      expect(links[1].textContent).toBe("badge");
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
      expect(safeHref("http:evil.example")).toBeNull();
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
