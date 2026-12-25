import { flagEnabled } from "../bench/benchFlag";

/** localStorage key for the sticky per-frame recording flag. */
export const FRAMES_STORAGE_KEY = "quasar.frames";

/** Is per-frame recording on for this page (`?frames=1`)? Apart from `?bench=1`, which reads pixels
 *  back every frame and so changes what is being measured. */
export const isFrameRecordingEnabled = (search?: string, stored?: string | null): boolean =>
  flagEnabled("frames", FRAMES_STORAGE_KEY, search, stored);
