// The WebGPU presenter (spec #1024): each decoded VideoFrame is imported as an
// external texture, with no copy, and drawn in the session view's scaling mode
// (the canvas's `data-scaling-mode`, as the <video> has it). Colour needs no code
// here: the import converts by the frame's own colour space, which the decoder
// takes from `hello_ack` `color_space` or the bitstream. Present telemetry is #1035.
//
// When the frame is smaller than the rect it is drawn into, the draw takes an
// upscale + sharpen pass instead of the plain bilinear one (#1349): the bilinear
// stretch is sharpened within the range of its neighbours, so a stream the ladder
// stepped down looks closer to the size it is shown at. A GPU that falls behind the
// frames it is given loses the pass for the rest of the view. `data-upscale-sharpen`
// = "off" on the canvas turns it off (the HUD's switch); 1:1, a downscale and the
// pixel-exact `integer` mode keep the plain path whatever the setting says. The
// strength ramps with the upscale factor (`upscaleSharpenStrength`), so a size that
// drifts past 1:1 never switches the look on.
//
// When the decoded size changes, the newest frame is blended over the previous one for
// at most `CROSSFADE_MS` (`SizeFade`, #1377). The new frame is drawn the frame it arrives, so the
// fade adds no latency. The previous picture is kept as one extra VideoFrame (a clone of
// the last drawn; a decoder surface) or, in the copy fallback, the retired copy target
// for the length of a fade.

import type { ClientHealth } from "../webrtc/clientHealth";

/** How long the adapter and device requests get. A null here ends the session on WebTransport, so
 *  this is longer than the capability probe's bound (a cold GPU can take seconds, a hang never answers). */
export const GPU_REQUEST_TIMEOUT_MS = 5_000;

/** `p`'s value, or null after `ms`. A rejection still rejects, so a refusal keeps its own cause;
 *  a value that arrives after the timeout goes to `late`, which releases it. */
function boundedRequest<T>(p: Promise<T>, ms: number, late: (v: T) => void = () => {}): Promise<T | null> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let timedOut = false;
  void p.then((v) => timedOut && late(v), () => {});
  return Promise.race([
    p,
    new Promise<null>((resolve) => {
      timer = setTimeout(() => {
        timedOut = true;
        resolve(null);
      }, ms);
    }),
  ]).finally(() => clearTimeout(timer));
}

/** The pass turns itself off when this many of the last SHARPEN_WINDOW_S one-second windows were
 *  behind (most of its draws late): one hiccup does not, and a flickering signal still does. */
export const SHARPEN_BEHIND_S = 5;
export const SHARPEN_WINDOW_S = 10;
/** A draw is late when an earlier submit is still not done on the GPU this many stream frame
 *  intervals after it was made: one for the draw, one for a completion callback landing a frame
 *  late (pyrowave/stage.ts), one for jitter. */
export const SHARPEN_LATE_INTERVALS = 3;

/** What the runtime needs of a presenter; a test supplies a fake. */
export interface Presenter {
  /** Draws `frame` and closes it; false when nothing was drawn. */
  present(frame: VideoFrame): boolean;
  /** The device a PyroWave decoder shares, so its output is drawn with no copy. */
  readonly device?: GPUDevice;
  /** Draws a texture of `device` (the PyroWave decoder's rgba8unorm output). */
  presentTexture?(texture: GPUTexture): boolean;
  /** Draws the newest picture again; false when none is held or the device failed. Call it right
   *  before reading the canvas: Chromium reads back blank in any task that drew nothing. */
  redraw?(): boolean;
  /** The stream's frame rate, which a late draw is measured in. */
  setFps?(fps: number): void;
  /** Closes a one-second window. Only `backgrounded_or_hidden` is read from the class: the
   *  degraded ones can be the source's or the network's doing. */
  clientHealth?(health: ClientHealth): void;
  destroy(): void;
}

// The upscale + sharpen pass (#1349), drawn only when the frame is smaller than the rect it is
// drawn into: an unsharp mask over the bilinear stretch, bounded to the range of its own taps so
// it draws no halo. texel.z is the gain; at 0 it is plain bilinear.
// Five taps (centre, one source texel each way): the fewest that sharpen both axes.
const SHARPEN_WGSL = /* wgsl */ `
fn upscaleSharpen(uv: vec2f) -> vec4f {
  let dx = vec2f(texel.x, 0.0);
  let dy = vec2f(0.0, texel.y);
  let c = tap(uv);
  let l = tap(uv - dx).rgb;
  let r = tap(uv + dx).rgb;
  let u = tap(uv - dy).rgb;
  let d = tap(uv + dy).rgb;
  let o = c.rgb + (c.rgb - (l + r + u + d) * 0.25) * texel.z;
  let lo = min(c.rgb, min(min(l, r), min(u, d)));
  let hi = max(c.rgb, max(max(l, r), max(u, d)));
  return vec4f(clamp(o, lo, hi), c.a);
}
`;

// shortcut: the 14-tap pass kept only as the lab's A arm (`?sharpen=old`); delete it and the
// switch once the #1449 lab row passes. Catmull-Rom in nine taps, plus (bicubic - bilinear)
// added back, clamped to the four texels around the pixel.
const OLD_SHARPEN_WGSL = /* wgsl */ `
fn upscaleSharpen(uv: vec2f) -> vec4f {
  let ts = texel.xy;
  let sp = uv / ts;
  let tc = floor(sp - vec2f(0.5)) + vec2f(0.5);
  let f = sp - tc;
  let w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
  let w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
  let w2 = f * (0.5 + f * (2.0 - 1.5 * f));
  let w3 = f * f * (-0.5 + 0.5 * f);
  let w12 = w1 + w2;
  let p0 = (tc - vec2f(1.0)) * ts;
  let p3 = (tc + vec2f(2.0)) * ts;
  let p12 = (tc + w2 / w12) * ts;
  let cr =
    tap(vec2f(p0.x, p0.y)) * w0.x * w0.y + tap(vec2f(p12.x, p0.y)) * w12.x * w0.y + tap(vec2f(p3.x, p0.y)) * w3.x * w0.y +
    tap(vec2f(p0.x, p12.y)) * w0.x * w12.y + tap(vec2f(p12.x, p12.y)) * w12.x * w12.y + tap(vec2f(p3.x, p12.y)) * w3.x * w12.y +
    tap(vec2f(p0.x, p3.y)) * w0.x * w3.y + tap(vec2f(p12.x, p3.y)) * w12.x * w3.y + tap(vec2f(p3.x, p3.y)) * w3.x * w3.y;
  let bil = tap(uv);
  let tl = tap(tc * ts);
  let tr = tap((tc + vec2f(1.0, 0.0)) * ts);
  let bl = tap((tc + vec2f(0.0, 1.0)) * ts);
  let br = tap((tc + vec2f(1.0, 1.0)) * ts);
  let o = bil + (cr - bil) * texel.z;
  return vec4f(clamp(o, min(min(tl, tr), min(bl, br)), max(max(tl, tr), max(bl, br))).rgb, bil.a);
}
`;

/** `texture_external` for the zero-copy import; `texture_2d<f32>` for the copy fallback. */
const shader = (texture: string, upscaleSharpen = false, oldSharpen = false) => /* wgsl */ `
@group(0) @binding(0) var s: sampler;
@group(0) @binding(1) var t: ${texture};
// uv scale (xy) and offset (zw): the part of the frame a cover-scaled picture shows.
@group(0) @binding(2) var<uniform> crop: vec4f;
${
  upscaleSharpen
    ? `// One source texel in uv (xy) and the pass's gain (z), for the upscale pass.
@group(0) @binding(3) var<uniform> texel: vec4f;`
    : ""
}
struct V { @builtin(position) p: vec4f, @location(0) uv: vec2f };
@vertex fn vs(@builtin(vertex_index) i: u32) -> V {
  let xy = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
  var o: V;
  o.p = vec4f(xy * 2.0 - 1.0, 0.0, 1.0);
  o.uv = vec2f(xy.x, 1.0 - xy.y) * crop.xy + crop.zw;
  return o;
}
${
  upscaleSharpen
    ? `
fn tap(uv: vec2f) -> vec4f { return textureSampleBaseClampToEdge(t, s, uv); }
${oldSharpen ? OLD_SHARPEN_WGSL : SHARPEN_WGSL}`
    : ""
}
@fragment fn fs(v: V) -> @location(0) vec4f {
  return ${upscaleSharpen ? "upscaleSharpen(v.uv)" : "textureSampleBaseClampToEdge(t, s, v.uv)"};
}`;

/** The largest rect of the frame's aspect that fits the canvas, centred. */
export function containRect(
  cw: number,
  ch: number,
  fw: number,
  fh: number,
): { x: number; y: number; w: number; h: number } {
  const scale = Math.min(cw / fw, ch / fh);
  const w = Math.round(fw * scale);
  const h = Math.round(fh * scale);
  return { x: Math.floor((cw - w) / 2), y: Math.floor((ch - h) / 2), w, h };
}

/**
 * Where a frame is drawn and which part of it, for the session view's scaling modes
 * (`SCALING_MODES`): what `object-fit` does to the <video> of a WebRTC session. `integer`
 * is contain with nearest sampling there (`image-rendering: pixelated`), so it is here too;
 * an unknown mode is contain. Mouse scaling (mouseScale.ts) assumes exactly this.
 */
export function presentGeometry(
  mode: string | undefined,
  cw: number,
  ch: number,
  fw: number,
  fh: number,
): { rect: { x: number; y: number; w: number; h: number }; crop: [number, number, number, number] } {
  const full = { x: 0, y: 0, w: cw, h: ch };
  if (mode === "stretch") return { rect: full, crop: [1, 1, 0, 0] };
  if (mode === "cover") {
    const scale = Math.max(cw / fw, ch / fh);
    const [ux, uy] = [cw / (fw * scale), ch / (fh * scale)];
    return { rect: full, crop: [ux, uy, (1 - ux) / 2, (1 - uy) / 2] };
  }
  return { rect: containRect(cw, ch, fw, fh), crop: [1, 1, 0, 0] };
}

/**
 * How much smaller the frame is than the rect it is drawn into, per axis, in that
 * mode's geometry. 1 is 1:1; above 1 is upscaling.
 */
function upscaleFactor(mode: string | undefined, cw: number, ch: number, fw: number, fh: number) {
  const { rect, crop } = presentGeometry(mode, cw, ch, fw, fh);
  return { x: rect.w / (fw * crop[0]), y: rect.h / (fh * crop[1]) };
}

/**
 * Whether the upscale + sharpen pass draws this frame (#1349): only when the frame is
 * smaller than the picture on BOTH axes, so the pass never touches 1:1 or a downscale.
 * `integer` is pixel-exact by definition (a game drawing at 1:1 or a pixel-art look), so
 * it never takes the pass whatever the size. The 1% floor keeps a rounded layout — a
 * 1:1 frame in a canvas that reports a pixel more — from switching it on for nothing.
 */
const UPSCALE_SHARPEN_MIN_SCALE = 1.01;

/** texel.z at full strength. SHARPEN_GAIN matches the old pass's edge energy at 1.33x, 1.5x and 2x. */
const SHARPEN_GAIN = 1;
const OLD_SHARPEN_GAIN = 2;

/** The upscale factor from which the pass runs at full strength. */
export const UPSCALE_SHARPEN_FULL_SCALE = 1.5;

/**
 * The pass's strength for an upscale factor: 0 at 1:1 or below, 1 from
 * `UPSCALE_SHARPEN_FULL_SCALE`, a smoothstep between. At 0 the pass is bilinear, so it
 * meets the plain path with no step.
 */
export function upscaleSharpenStrength(scale: number): number {
  const t = Math.min(1, Math.max(0, (scale - 1) / (UPSCALE_SHARPEN_FULL_SCALE - 1)));
  return t * t * (3 - 2 * t);
}

/**
 * A size-change fade lasts `CROSSFADE_MS` from the first change and never longer. The
 * previous picture must have been drawn within `CROSSFADE_STALE_MS` of the new frame (about
 * two frames at the lowest fps a session runs): after a stall, a reconnect or a hidden tab it is
 * old news, so the size change cuts.
 */
export const CROSSFADE_MS = 75;
export const CROSSFADE_STALE_MS = 100;
const CROSSFADE_START = 0.25;

/**
 * The cross-fade over a decoded size change (#1377), bounded in time. `step` is called once
 * per frame and returns the weight of the newest frame: 1 when nothing fades, else it grows
 * linearly from 1/4 at the change to 1 at the deadline (`CROSSFADE_MS` later). The first frame
 * at a new size is already part-new, so nothing waits. A second size change inside a fade cuts
 * (weight 1) and no new fade starts before the deadline, so a burst of changes cannot hold the
 * newest frame at a low weight. The previous frame's weight is 1 − w.
 */
export class SizeFade {
  private w = 0;
  private h = 0;
  private at = -Infinity;
  private from = 0;
  private until = 0;
  /** False once a change inside the fade has cut it; `until` still bars a new fade before it. */
  private live = false;
  /** True when the last `step` began a fade. */
  started = false;

  /** When the running fade must be at full weight (a time of `now`'s clock); 0 when none runs. */
  get deadline(): number {
    return this.until;
  }

  step(w: number, h: number, now: number): number {
    this.started = false;
    if (this.w > 0 && (w !== this.w || h !== this.h)) {
      if (now < this.until) this.live = false;
      else if (now - this.at <= CROSSFADE_STALE_MS) {
        this.from = now;
        this.until = now + CROSSFADE_MS;
        this.live = this.started = true;
      }
    }
    this.at = now;
    [this.w, this.h] = [w, h];
    return this.live && now < this.until ? CROSSFADE_START + ((1 - CROSSFADE_START) * (now - this.from)) / CROSSFADE_MS : 1;
  }

  /** Ends any fade and forgets the size; returns 1. */
  cancel(): number {
    this.until = 0;
    this.live = false;
    this.w = this.h = 0;
    this.at = -Infinity;
    this.started = false;
    return 1;
  }
}

/** The smaller of the two axes' upscale factors: what the strength follows. */
function upscaleScale(mode: string | undefined, cw: number, ch: number, fw: number, fh: number): number {
  const { x, y } = upscaleFactor(mode, cw, ch, fw, fh);
  return Math.min(x, y);
}

export function shouldUpscaleSharpen(
  mode: string | undefined,
  cw: number,
  ch: number,
  fw: number,
  fh: number,
  enabled = true,
): boolean {
  if (!enabled || mode === "integer" || fw <= 0 || fh <= 0) return false;
  const { x, y } = upscaleFactor(mode, cw, ch, fw, fh);
  return x > UPSCALE_SHARPEN_MIN_SCALE && y > UPSCALE_SHARPEN_MIN_SCALE;
}

/** A picture the fade blends from: a clone of a decoded frame, or the copy fallback's retired target. */
interface Held {
  frame?: VideoFrame;
  texture?: GPUTexture;
  w: number;
  h: number;
}

/** The pipelines that can sample one kind of texture. `fade*` blend by the pass's blend constant. */
interface Kind {
  plain: GPURenderPipeline;
  sharpen: GPURenderPipeline | null;
  fadePlain: GPURenderPipeline | null;
  fadeSharpen: GPURenderPipeline | null;
}

/** One picture of a draw: the previous frame of a fade, or the newest. */
interface Layer {
  kind: Kind;
  texture: GPUExternalTexture | GPUTextureView;
  w: number;
  h: number;
}

const BLEND: GPUBlendComponent = { operation: "add", srcFactor: "constant", dstFactor: "one-minus-constant" };

/**
 * Null when the browser has no WebGPU adapter. `onFatal` is called once when the device
 * is lost or reports an error nobody caught; the presenter draws nothing after that.
 */
export async function createWebGpuPresenter(
  canvas: HTMLCanvasElement,
  onFatal: (message: string) => void,
  opts: { pyrowave?: boolean; oldSharpen?: boolean } = {},
): Promise<Presenter | null> {
  const gpu = navigator.gpu as GPU | undefined;
  // Bounded: a browser that never answers falls back to WebRTC (null is no_webgpu).
  const adapter = gpu && (await boundedRequest(gpu.requestAdapter(), GPU_REQUEST_TIMEOUT_MS));
  if (!gpu || !adapter) return null;
  // The PyroWave decoder's fast path wants these (pyroWaveDeviceFeatures in pyrowave/decoder.ts,
  // not imported: the decoder loads only for a PyroWave session).
  const requiredFeatures = opts.pyrowave ? (["subgroups", "shader-f16"] as const).filter((f) => adapter.features.has(f)) : [];
  const device = await boundedRequest(adapter.requestDevice({ requiredFeatures }), GPU_REQUEST_TIMEOUT_MS, (d) => d.destroy());
  if (!device) return null;
  const context = canvas.getContext("webgpu");
  if (!context) {
    device.destroy();
    return null;
  }

  let failed = false;
  let destroyed = false;
  const fail = (message: string) => {
    if (failed || destroyed) return;
    failed = true;
    onFatal(message);
  };
  void device.lost.then((info) => fail(`the GPU device was lost (${info.reason}): ${info.message}`));
  device.addEventListener("uncapturederror", (e) => fail(`WebGPU error: ${(e as GPUUncapturedErrorEvent).error.message}`));

  const format = gpu.getPreferredCanvasFormat();
  // Transparent outside the picture: the canvas's CSS background is the letterbox.
  context.configure({ device, format, alphaMode: "premultiplied" });
  const pipelineDescriptor = (module: GPUShaderModule, blend: boolean): GPURenderPipelineDescriptor => ({
    layout: "auto",
    vertex: { module, entryPoint: "vs" },
    fragment: { module, entryPoint: "fs", targets: [blend ? { format, blend: { color: BLEND, alpha: BLEND } } : { format }] },
    primitive: { topology: "triangle-list" },
  });
  const makePipeline = (texture: string) =>
    device.createRenderPipeline(pipelineDescriptor(device.createShaderModule({ code: shader(texture) }), false));

  /** Why the upscale + sharpen pass, or the fade, is unavailable, once one kind says so. */
  let sharpenUnavailable: string | null = null;
  let fadeUnavailable: string | null = null;
  /**
   * An optional pipeline (#1349, #1377): the upscale + sharpen pass, or a blending variant for
   * the fade. Null when it cannot be built, and that feature is then off for this session with
   * every frame drawn the plain way. A shader nobody can run, or a pipeline the device has no
   * memory for, is not a broken session, so everything the device has to say about it is caught
   * here: an error raised on the device would otherwise reach `uncapturederror` and end the presenter.
   */
  const makeOptionalPipeline = async (texture: string, sharpen: boolean, blend: boolean): Promise<GPURenderPipeline | null> => {
    let pipeline: GPURenderPipeline | null = null;
    let why: string | null = null;
    device.pushErrorScope("out-of-memory");
    device.pushErrorScope("validation");
    try {
      const module = device.createShaderModule({ code: shader(texture, sharpen, opts.oldSharpen) });
      const info = await module.getCompilationInfo?.();
      const error = info?.messages.find((m) => m.type === "error");
      if (error) why = error.message;
      else pipeline = await device.createRenderPipelineAsync(pipelineDescriptor(module, blend));
    } catch (err) {
      why = err instanceof Error ? err.message : String(err);
    }
    const raised = [await device.popErrorScope().catch(() => null), await device.popErrorScope().catch(() => null)].find(Boolean);
    why ??= raised?.message ?? null;
    if (why != null) {
      if (sharpen) sharpenUnavailable ??= why;
      else fadeUnavailable ??= why;
    }
    return why != null ? null : pipeline;
  };

  // Every kind up front: the copy fallback below is synchronous, and knowing now whether a
  // pass compiles is what lets it be a fallback rather than a surprise. One after the other:
  // error scopes are a stack, and two builds awaiting at once would pop each other's.
  const buildKind = async (texture: string, plain: () => GPURenderPipeline): Promise<Kind> => {
    const sharpen = await makeOptionalPipeline(texture, true, false);
    const fadePlain = await makeOptionalPipeline(texture, false, true);
    const fadeSharpen = await makeOptionalPipeline(texture, true, true);
    return {
      get plain() {
        return plain();
      },
      sharpen,
      fadePlain,
      fadeSharpen,
    };
  };
  const external = makePipeline("texture_external");
  const externalKind = await buildKind("texture_external", () => external);
  /** `texture_2d<f32>`: the copy fallback and the PyroWave decoder's output, one pipeline each. */
  let texture2d: GPURenderPipeline | null = null;
  const textureKind = await buildKind("texture_2d<f32>", () => (texture2d ??= makePipeline("texture_2d<f32>")));
  if (sharpenUnavailable != null) {
    console.warn("presenter: the upscale+sharpen pass is unavailable; drawing without it", sharpenUnavailable);
  }
  if (fadeUnavailable != null) {
    console.warn("presenter: the size-change cross-fade is unavailable; changing size without it", fadeUnavailable);
  }

  // Set once an import fails (seen on Chrome's software adapter, SwiftShader): from then on
  // each frame is copied into `copy.target`. The zero-copy import stays the normal path.
  let copy: { target: GPUTexture | null } | null = null;
  const linear = device.createSampler({ magFilter: "linear", minFilter: "linear" });
  let nearest: GPUSampler | null = null;
  // One uniform pair per layer: both are written before the single submit, so they cannot share.
  const uniforms = [0, 1].map(() => ({
    crop: device.createBuffer({ size: 16, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST }),
    texel: device.createBuffer({ size: 16, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST }),
  }));
  delete canvas.dataset?.upscaleSharpenDropped;
  delete canvas.dataset?.upscaleSharpenLate;
  let sharpenDropped = false;
  // The self-disable judges only this GPU, by when each unfinished submit was made. Arrivals in a
  // burst add submits with no age yet, and a slow or stalled source leaves time to finish, so only
  // a GPU behind the frames it is given has an old one. Never judge this by present cadence.
  const unfinished: number[] = [];
  let lateMs = (SHARPEN_LATE_INTERVALS * 1000) / 60;
  let sharpenDraws = 0;
  let lateDraws = 0;
  let behindWindows: boolean[] = [];
  const judgeSubmit = (sharpened: boolean) => {
    // A draw without the pass says nothing about the pass, so it costs no completion callback (#1754).
    if (!sharpened || sharpenDropped || opts.oldSharpen) return;
    const now = performance.now();
    sharpenDraws++;
    if (unfinished.length > 0 && now - unfinished[0] >= lateMs) lateDraws++;
    unfinished.push(now);
    // Submits complete in order. A lost device abandons them: settle either way.
    const done = () => void unfinished.shift();
    void device.queue.onSubmittedWorkDone().then(done, done);
  };
  const cropData = new Float32Array(4);
  const texelData = new Float32Array(4);

  const resize = new ResizeObserver(([entry]) => {
    const dpr = window.devicePixelRatio || 1;
    canvas.width = Math.max(1, Math.round(entry.contentRect.width * dpr));
    canvas.height = Math.max(1, Math.round(entry.contentRect.height * dpr));
  });
  resize.observe(canvas);

  /** The frame as the bind group takes it; `retired` is the copy target a size change replaced. */
  const source = (frame: VideoFrame): Layer & { retired: GPUTexture | null } => {
    const [w, h] = [frame.displayWidth, frame.displayHeight];
    if (!copy) {
      try {
        return { kind: externalKind, texture: device.importExternalTexture({ source: frame }), w, h, retired: null };
      } catch (err) {
        console.warn("presenter: importExternalTexture failed; copying each frame instead", err);
        copy = { target: null };
      }
    }
    let retired: GPUTexture | null = null;
    if (!copy.target || copy.target.width !== w || copy.target.height !== h) {
      retired = copy.target;
      copy.target = device.createTexture({
        size: [w, h],
        format: "rgba8unorm",
        usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST | GPUTextureUsage.RENDER_ATTACHMENT,
      });
    }
    device.queue.copyExternalImageToTexture({ source: frame }, { texture: copy.target }, [w, h]);
    return { kind: textureKind, texture: copy.target.createView(), w, h, retired };
  };

  /** Draws the layers in order into one pass; with two, the last blends over the first by `weight`. */
  const draw = (layers: Layer[], weight = 1) => {
    // Read per frame: the HUD changes the mode mid-session, and it is one attribute read.
    const mode = canvas.dataset?.scalingMode;
    const enabled = !sharpenDropped && canvas.dataset?.upscaleSharpen !== "off";
    const sampler = mode === "integer" ? (nearest ??= device.createSampler({ magFilter: "nearest", minFilter: "nearest" })) : linear;
    const encoder = device.createCommandEncoder();
    let sharpened = false;
    const pass = encoder.beginRenderPass({
      colorAttachments: [
        {
          view: context.getCurrentTexture().createView(),
          clearValue: { r: 0, g: 0, b: 0, a: 0 },
          loadOp: "clear",
          storeOp: "store",
        },
      ],
    });
    layers.forEach((layer, i) => {
      const { rect: r, crop } = presentGeometry(mode, canvas.width, canvas.height, layer.w, layer.h);
      cropData.set(crop);
      device.queue.writeBuffer(uniforms[i].crop, 0, cropData);
      const blend = layers.length > 1 && i === layers.length - 1;
      const { kind } = layer;
      const sharpenPipeline = blend ? kind.fadeSharpen : kind.sharpen;
      const sharpen = sharpenPipeline != null && shouldUpscaleSharpen(mode, canvas.width, canvas.height, layer.w, layer.h, enabled);
      const entries: GPUBindGroupEntry[] = [
        { binding: 0, resource: sampler },
        { binding: 1, resource: layer.texture },
        { binding: 2, resource: { buffer: uniforms[i].crop } },
      ];
      if (sharpen) {
        sharpened = true;
        const full = opts.oldSharpen ? OLD_SHARPEN_GAIN : SHARPEN_GAIN;
        const gain = upscaleSharpenStrength(upscaleScale(mode, canvas.width, canvas.height, layer.w, layer.h)) * full;
        texelData.set([1 / layer.w, 1 / layer.h, gain, 0]);
        device.queue.writeBuffer(uniforms[i].texel, 0, texelData);
        entries.push({ binding: 3, resource: { buffer: uniforms[i].texel } });
      }
      const pipeline = sharpen ? sharpenPipeline : blend ? kind.fadePlain : kind.plain;
      if (!pipeline) throw new Error("no pipeline for this draw");
      pass.setPipeline(pipeline);
      pass.setBindGroup(0, device.createBindGroup({ layout: pipeline.getBindGroupLayout(0), entries }));
      pass.setViewport(r.x, r.y, r.w, r.h, 0, 1);
      if (blend) pass.setBlendConstant({ r: weight, g: weight, b: weight, a: weight });
      pass.draw(3);
    });
    pass.end();
    device.queue.submit([encoder.finish()]);
    judgeSubmit(sharpened);
  };

  // The cross-fade (#1377): `last` is a clone of the newest drawn frame, `prev` what a fade blends from.
  const fade = new SizeFade();
  let fadeBroken = false;
  let last: VideoFrame | null = null;
  let prev: Held | null = null;
  // The newest picture when it is a texture (the external path keeps `last`), for a redraw.
  let newest: Layer | null = null;
  let fadeTimer: ReturnType<typeof setTimeout> | null = null;
  const dropPrev = () => {
    prev?.frame?.close();
    prev?.texture?.destroy();
    prev = null;
  };
  /** Ends the deadline timer and lets go of the picture a fade blends from. */
  const endFade = () => {
    if (fadeTimer != null) clearTimeout(fadeTimer);
    fadeTimer = null;
    dropPrev();
  };
  const dropLast = () => {
    last?.close();
    last = null;
  };

  /** The newest picture at full weight; false when none is held. */
  const drawNewest = (): boolean => {
    const layer = newest ?? (last && { kind: externalKind, texture: device.importExternalTexture({ source: last }), w: last.displayWidth, h: last.displayHeight });
    if (layer) draw([layer]);
    return layer != null;
  };

  /** The fade's deadline passed with no new frame: the newest picture at full weight. */
  const finishFade = () => {
    fadeTimer = null;
    if (failed || destroyed) return;
    try {
      drawNewest();
      dropPrev();
    } catch (err) {
      fail(`the presenter could not draw: ${err instanceof Error ? err.message : String(err)}`);
    }
  };

  return {
    device,
    presentTexture(texture) {
      try {
        if (failed || destroyed) return false;
        endFade();
        const layer = { kind: textureKind, texture: texture.createView(), w: texture.width, h: texture.height };
        draw([layer]);
        newest = layer;
        return true;
      } catch (err) {
        fail(`the presenter could not draw: ${err instanceof Error ? err.message : String(err)}`);
        return false;
      }
    },
    present(frame) {
      try {
        if (failed || destroyed) return false;
        if (fadeTimer != null) clearTimeout(fadeTimer);
        fadeTimer = null;
        const src = source(frame);
        // The fade needs the blending pipeline of this kind; `integer` is pixel-exact and never fades.
        const now = performance.now();
        const canFade = !fadeBroken && src.kind.fadePlain != null && canvas.dataset?.scalingMode !== "integer";
        const weight = canFade ? fade.step(src.w, src.h, now) : fade.cancel();
        if (weight < 1 && fade.started) {
          dropPrev();
          if (src.retired) prev = { texture: src.retired, w: src.retired.width, h: src.retired.height };
          else if (last) prev = { frame: last, w: last.displayWidth, h: last.displayHeight };
          if (prev?.frame) last = null;
          if (prev?.texture) src.retired = null;
        }
        src.retired?.destroy();
        let from: Layer | null = null;
        if (weight < 1 && prev) {
          try {
            from = prev.frame
              ? { kind: externalKind, texture: device.importExternalTexture({ source: prev.frame }), w: prev.w, h: prev.h }
              : { kind: textureKind, texture: prev.texture!.createView(), w: prev.w, h: prev.h };
          } catch (err) {
            // The previous picture is gone (an expired frame): this and later size changes cut.
            console.warn("presenter: the previous frame could not be drawn; changing size without a cross-fade", err);
            fadeBroken = true;
          }
        }
        if (from) draw([from, src], weight);
        else draw([src]);
        if (!from) dropPrev();
        // The newest frame is kept for the next size change (a decoder surface, no GPU work).
        dropLast();
        if (canFade && !copy) {
          try {
            last = frame.clone();
          } catch {
            last = null;
          }
        }
        newest = copy ? src : null;
        // No frame by the deadline: draw the newest picture alone then. One timer, none when nothing fades.
        if (from) fadeTimer = setTimeout(finishFade, Math.max(0, fade.deadline - now));
        return true;
      } catch (err) {
        fail(`the presenter could not draw: ${err instanceof Error ? err.message : String(err)}`);
        return false;
      } finally {
        // Submitted work keeps what it imported; the frame goes back to the decoder now.
        frame.close();
      }
    },
    redraw() {
      if (failed || destroyed) return false;
      try {
        return drawNewest();
      } catch {
        return false;
      }
    },
    setFps(fps) {
      if (fps > 0) lateMs = (SHARPEN_LATE_INTERVALS * 1000) / fps;
    },
    clientHealth(health) {
      // The old arm stays on however far behind: the lab measures it.
      if (sharpenDropped || opts.oldSharpen) return;
      // A hidden tab holds its callbacks back, so its window says nothing about the GPU.
      const behind = health !== "backgrounded_or_hidden" && lateDraws * 2 > sharpenDraws;
      const counted = `${lateDraws}/${sharpenDraws}`;
      if (sharpenDraws > 0) canvas.dataset.upscaleSharpenLate = counted;
      sharpenDraws = lateDraws = 0;
      behindWindows = [...behindWindows, behind].slice(-SHARPEN_WINDOW_S);
      if (behindWindows.filter(Boolean).length < SHARPEN_BEHIND_S) return;
      // For the rest of the view: turned back on after recovering, it would fall behind and flap.
      sharpenDropped = true;
      canvas.dataset.upscaleSharpenDropped = "late_draws";
      console.warn(`presenter: the client fell behind (${counted} draws late in the last second); the upscale+sharpen pass is off for this session`);
    },
    destroy() {
      destroyed = true;
      endFade();
      dropLast();
      resize.disconnect();
      device.destroy();
    },
  };
}
