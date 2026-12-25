// Which pixels of two PNGs differ, for `e2e-compare` (#1284). Node's zlib and the five PNG row filters, no dependency.
// Reads what a browser screenshot is: 8-bit RGB or RGBA, not interlaced. Anything else is `unreadable`, never guessed.
// Both files are untrusted: the size is bounded before anything is inflated, and the inflate is bounded by it.
import zlib from "node:zlib";

const SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
export const MAX_PIXELS = 40_000_000; // above an 8K frame
export const MAX_TOTAL_PIXELS = 500_000_000; // decoded in one comparison, both sides: sixty 1440p pairs

/** `{ width, height, bpp, px }` with the rows unfiltered, or null. The chunk CRCs are not checked. `budget.left` is charged before inflating. */
export function decodePng(buf, budget) {
  if (!buf.subarray(0, 8).equals(SIGNATURE)) return null;
  let width = 0;
  let height = 0;
  let bpp = 0;
  const idat = [];
  for (let at = 8; at + 8 <= buf.length; ) {
    const length = buf.readUInt32BE(at);
    const type = buf.toString("latin1", at + 4, at + 8);
    const data = buf.subarray(at + 8, at + 8 + length);
    if (type === "IHDR") {
      if (data.length !== 13) return null;
      width = data.readUInt32BE(0);
      height = data.readUInt32BE(4);
      bpp = data[8] !== 8 || data[12] !== 0 ? 0 : data[9] === 2 ? 3 : data[9] === 6 ? 4 : 0;
    } else if (type === "IDAT") idat.push(data);
    else if (type === "IEND") break;
    at += 12 + length;
  }
  if (!bpp || !width || !height || width * height > MAX_PIXELS) return null;
  if (budget && (budget.left -= width * height) < 0) return null;
  const stride = width * bpp;
  let raw;
  try {
    raw = zlib.inflateSync(Buffer.concat(idat), { maxOutputLength: (stride + 1) * height });
  } catch {
    return null;
  }
  if (raw.length !== (stride + 1) * height) return null;
  const px = Buffer.alloc(stride * height);
  for (let y = 0; y < height; y += 1) {
    const filter = raw[y * (stride + 1)];
    if (filter > 4) return null;
    for (let x = 0; x < stride; x += 1) {
      const i = y * stride + x;
      const left = x >= bpp ? px[i - bpp] : 0;
      const up = y ? px[i - stride] : 0;
      let predicted = 0;
      if (filter === 1) predicted = left;
      else if (filter === 2) predicted = up;
      else if (filter === 3) predicted = (left + up) >> 1;
      else if (filter === 4) {
        const corner = y && x >= bpp ? px[i - stride - bpp] : 0;
        const p = left + up - corner;
        const toLeft = Math.abs(p - left);
        const toUp = Math.abs(p - up);
        const toCorner = Math.abs(p - corner);
        predicted = toLeft <= toUp && toLeft <= toCorner ? left : toUp <= toCorner ? up : corner;
      }
      px[i] = raw[y * (stride + 1) + 1 + x] + predicted; // a Buffer keeps the low byte
    }
  }
  return { width, height, bpp, px };
}

/**
 * The pixels that differ between two PNG files, compared as RGBA with no tolerance: how many, their share, and the box
 * `[left, top, right, bottom]` (inclusive) around them. `pixels_changed` is null with `pixels_why` when they cannot be compared.
 */
export function pixelDiff(fileA, fileB, budget = { left: MAX_TOTAL_PIXELS }) {
  const none = { pixels_changed: 0, pixels_changed_pct: 0, pixels_box: null };
  if (fileA.equals(fileB)) return none;
  const unjudged = (why) => ({ pixels_changed: null, pixels_changed_pct: null, pixels_box: null, pixels_why: why });
  const a = decodePng(fileA, budget);
  const b = decodePng(fileB, budget);
  if (!a || !b) return unjudged(budget.left < 0 ? "budget" : "unreadable");
  if (a.width !== b.width || a.height !== b.height) return unjudged("sizes_differ");
  const channel = (img, i, c) => (c < img.bpp ? img.px[i * img.bpp + c] : 255);
  let changed = 0;
  let box = null;
  for (let y = 0; y < a.height; y += 1) {
    for (let x = 0; x < a.width; x += 1) {
      const i = y * a.width + x;
      if ([0, 1, 2, 3].every((c) => channel(a, i, c) === channel(b, i, c))) continue;
      changed += 1;
      if (!box) box = [x, y, x, y];
      else box = [Math.min(box[0], x), box[1], Math.max(box[2], x), y];
    }
  }
  if (!changed) return none;
  return { pixels_changed: changed, pixels_changed_pct: Math.round((changed / (a.width * a.height)) * 100_000) / 1000, pixels_box: box };
}
