import { describe, expect, it } from "vitest";
import { capLabels, deviceLabel } from "./device";
import type { Device } from "../../../api/auth";

describe("capLabels", () => {
  it("lists what was measured, the decode ceiling first", () => {
    const codecs = { h264: true, hevc: true, av1: true, vp9: true };
    expect(capLabels({ max_decode_height: 2160, codecs, features: { gamepad: true } } as never)).toEqual([
      "4K H.264",
      "HEVC decode",
      "AV1 decode",
      "VP9",
      "Gamepad API",
    ]);
    expect(capLabels({ max_decode_height: 1080 })).toEqual(["1080p H.264"]);
    expect(capLabels({ max_decode_height: 720 })).toEqual(["720p H.264"]);
  });

  it("is empty for an unmeasured device", () => {
    expect(capLabels({})).toEqual([]);
  });
});

describe("deviceLabel", () => {
  it("prefers the user's name and falls back to a key prefix", () => {
    const device = (name: string | null) => ({ name, device_key: "abcdefgh-0000" }) as Device;
    expect(deviceLabel(device("Living room TV"))).toBe("Living room TV");
    expect(deviceLabel(device(null))).toBe("Device abcdefgh");
  });
});
