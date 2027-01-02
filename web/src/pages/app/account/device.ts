import type { Device } from "../../../api/auth";
import type { DeviceCapabilities } from "../../../webrtc/capability";

/** What a stored capability record measured, the decode ceiling first. Empty for an unmeasured device. */
export function capLabels(
  caps: Partial<DeviceCapabilities> & { measured_at?: string },
): string[] {
  const result: string[] = [];
  if (caps.max_decode_height) {
    const height = caps.max_decode_height;
    const label = height >= 2160 ? "4K H.264" : height >= 1080 ? "1080p H.264" : `${height}p H.264`;
    result.push(label);
  }
  const codecs = caps.codecs;
  if (codecs) {
    // Multi-codec spec §6.2: HEVC has been probed since P4-08 and must show.
    if (codecs.hevc) result.push("HEVC decode");
    if (codecs.av1) result.push("AV1 decode");
    if (codecs.vp9) result.push("VP9");
  }
  if (caps.features?.gamepad) result.push("Gamepad API");
  return result;
}

/** A readable label for a device the user has never named. */
export function deviceLabel(d: Device): string {
  return d.name ? d.name : `Device ${d.device_key.slice(0, 8)}`;
}
