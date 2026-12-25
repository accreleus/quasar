// The last picture of a connection being replaced, drawn on a canvas over the stream surface
// until the new connection shows a frame (#1861). The surface itself is never swapped, so what
// reads it (capture, telemetry, bench) sees only the new stream.

import { reportBestEffortFailure } from "../../lib/reportBestEffortFailure";

/** Call before the surface loses its picture. One that has none leaves an earlier hold up. */
export function holdPicture(
  held: HTMLCanvasElement | null | undefined,
  surface: HTMLVideoElement | HTMLCanvasElement,
): void {
  if (!held) return;
  const video = surface instanceof HTMLVideoElement;
  if (video && surface.readyState < HTMLMediaElement.HAVE_CURRENT_DATA) return;
  try {
    held.width = video ? surface.videoWidth : surface.width;
    held.height = video ? surface.videoHeight : surface.height;
    const ctx = held.getContext("2d");
    if (!ctx) return;
    ctx.drawImage(surface, 0, 0);
    held.hidden = false;
  } catch (err) {
    // Black until the first frame, never a swap that does not happen.
    reportBestEffortFailure("silent-debug", "session: hold the last picture", err);
  }
}

export function dropHeldPicture(held: HTMLCanvasElement | null | undefined): void {
  if (!held || held.hidden) return;
  held.hidden = true;
  // Frees the pixels: about 33 MB at 4K.
  held.width = 0;
}
