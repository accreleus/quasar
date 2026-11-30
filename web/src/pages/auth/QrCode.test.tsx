/**
 * The real pairing QR component. That it decodes back to its URL was checked in
 * real browsers when it landed; here: its name, its shape, and that the secret
 * appears nowhere but in the drawn modules.
 */

import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { QrCode } from "./QrCode";

const SECRET = "s3cretPairingValueThatMustStayInTheFragment0";
const URL = `https://quasar.example.com/app/device-pair#pair=${SECRET}`;

describe("QrCode", () => {
  it("is an image whose name says what it is, with a 4-module quiet zone", () => {
    const { container } = render(<QrCode value={URL} />);

    const image = screen.getByRole("img", { name: "QR code to scan with Photon" });
    // 41 modules (version 6, level M) plus 4 on each side.
    expect(image).toHaveAttribute("viewBox", "0 0 49 49");
    expect(container.querySelectorAll("path")).toHaveLength(2);
  });

  it("puts the URL in no text or attribute, log or storage", () => {
    const logs = (["log", "info", "warn", "error", "debug"] as const).map((m) => vi.spyOn(console, m));
    const { container, rerender } = render(<QrCode value={URL} />);
    const first = container.querySelectorAll("path")[1].getAttribute("d");
    rerender(<QrCode value={`${URL.slice(0, -1)}1`} />);

    expect(container.querySelectorAll("path")[1].getAttribute("d")).not.toBe(first);
    expect(container.innerHTML).not.toContain(SECRET.slice(0, -1));
    expect(JSON.stringify([{ ...localStorage }, { ...sessionStorage }, window.history.state])).not.toContain("pair=");
    for (const log of logs) {
      expect(log).not.toHaveBeenCalled();
      log.mockRestore();
    }
  });
});
