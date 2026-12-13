// WebGPU renderer: dot field, tiles and the instanced mosaic in one render pass.
// Everything per frame is a handful of small buffer writes; cells upload only dirty ranges.

import { CLEAR_RGB, TILE_BYTES, BAND_BYTES } from './scene.js';

const PEAK_WORDS = 64;
const PEAK_SLOTS = 128;
const MAX_LAYERS = 128;
// Preview atlas levels: e plus ½ and ¼ copies, each ≥ 32 px on the ladder.
const LEVELS = 3;
const FIELD_FLOATS = 36;

/**
 * A software WebGPU adapter (a fallback adapter, SwiftShader, llvmpipe, lavapipe, WARP) is never
 * used to draw: Canvas 2D is faster on the same CPU.
 */
export function isSoftwareAdapter(adapter) {
  const info = adapter.info || {};
  if (info.isFallbackAdapter ?? adapter.isFallbackAdapter) return true;
  const name = [info.vendor, info.architecture, info.device, info.description].filter(Boolean).join(' ');
  return /swiftshader|llvmpipe|lavapipe|softpipe|basic render driver/i.test(name);
}

export class GpuRenderer {
  /** Resolves to a renderer, or rejects when WebGPU is unavailable or fails to initialise. */
  static async create(canvas, sources) {
    if (!navigator.gpu) throw new Error('WebGPU unavailable');
    const adapter = await navigator.gpu.requestAdapter({ powerPreference: 'low-power' });
    if (!adapter) throw new Error('no WebGPU adapter');
    if (isSoftwareAdapter(adapter)) throw new Error('software WebGPU adapter');
    const device = await adapter.requestDevice();
    const context = canvas.getContext('webgpu');
    if (!context) throw new Error('no WebGPU canvas context');
    const format = navigator.gpu.getPreferredCanvasFormat();
    context.configure({ device, format, alphaMode: 'opaque' });
    const renderer = new GpuRenderer(device, context, format);
    // Include the GPU name in the About tab when the browser exposes it.
    const info = adapter.info || {};
    renderer.adapterName = info.description || [info.vendor, info.architecture].filter(Boolean).join(' ');
    await renderer.#build(sources);
    return renderer;
  }

  constructor(device, context, format) {
    this.kind = 'webgpu';
    this.adapterName = '';
    this.device = device;
    this.context = context;
    this.format = format;
    this.size = [1, 1];
    this.dpr = 1;
    this.lost = null;
    this.destroyed = false;
    this.previewEdge = 0; // atlas layer edge; 0 while no preview is resident
    device.lost.then((info) => {
      if (!this.destroyed && this.lost) this.lost(info);
    });
    // Validation or out-of-memory errors would otherwise only reach the console; a renderer
    // that cannot draw hands over to Canvas 2D like a lost device does.
    device.addEventListener?.('uncapturederror', (e) => {
      console.warn('WebGPU error:', e.error?.message || e.error);
      this.#fail(e.error);
    });
  }

  #fail(reason) {
    if (this.destroyed) return;
    const lost = this.lost;
    this.destroy();
    lost?.({ reason: 'error', message: String(reason?.message || reason || '') });
  }

  async #build(sources) {
    const d = this.device;
    const blend = {
      color: { srcFactor: 'one', dstFactor: 'one-minus-src-alpha', operation: 'add' },
      alpha: { srcFactor: 'one', dstFactor: 'one-minus-src-alpha', operation: 'add' },
    };
    const pipeline = async (name, code, topology, withBlend) => {
      const module = d.createShaderModule({ label: name, code });
      const info = await module.getCompilationInfo();
      const errors = info.messages.filter((m) => m.type === 'error');
      if (errors.length > 0) throw new Error(`${name}.wgsl: ${errors.map((m) => `${m.lineNum}:${m.linePos} ${m.message}`).join('; ')}`);
      return d.createRenderPipelineAsync({
        label: name,
        layout: 'auto',
        vertex: { module, entryPoint: 'vs' },
        fragment: { module, entryPoint: 'fs', targets: [withBlend ? { format: this.format, blend } : { format: this.format }] },
        primitive: { topology },
      });
    };
    [this.fieldPipe, this.tilePipe, this.mosaicPipe] = await Promise.all([
      pipeline('field', sources.field, 'triangle-strip', true),
      pipeline('tiles', sources.tiles, 'triangle-strip', false),
      pipeline('mosaic', sources.mosaic, 'triangle-strip', false),
    ]);

    this.fieldUniform = d.createBuffer({ size: FIELD_FLOATS * 4, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
    this.fieldData = new Float32Array(FIELD_FLOATS);
    this.knockSampler = d.createSampler({ magFilter: 'linear', minFilter: 'linear' });
    this.knockout = undefined;
    this.#knockTexture(null);

    this.frameUniform = d.createBuffer({ size: 48, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
    this.frameData = new Float32Array(12);
    this.tileCapacity = 128;
    this.tileBuffer = d.createBuffer({ size: TILE_BYTES * this.tileCapacity, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST });
    this.peakBuffer = d.createBuffer({ size: PEAK_WORDS * PEAK_SLOTS * 4, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST });
    this.sampler = d.createSampler({ magFilter: 'linear', minFilter: 'linear' });
    this.layers = 0;
    this.#atlas(1, 1);

    this.mosaicUniform = d.createBuffer({ size: 48, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
    this.mosaicData = new ArrayBuffer(48);
    this.bandCapacity = 8;
    this.bandBuffer = d.createBuffer({ size: BAND_BYTES * this.bandCapacity, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST });
    this.cellCapacity = 0;
    this.#growCells(1024);
  }

  /** The title knockout distance field (r8), or an empty 1 × 1 texture when there is none. */
  #knockTexture(k) {
    const width = k ? k.width : 1;
    const height = k ? k.height : 1;
    this.knockTex?.destroy();
    this.knockTex = this.device.createTexture({ size: [width, height], format: 'r8unorm', usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST });
    this.device.queue.writeTexture({ texture: this.knockTex }, k ? k.data : new Uint8Array([255]), { bytesPerRow: width, rowsPerImage: height }, [width, height, 1]);
    this.fieldBind = this.device.createBindGroup({
      layout: this.fieldPipe.getBindGroupLayout(0),
      entries: [
        { binding: 0, resource: { buffer: this.fieldUniform } },
        { binding: 1, resource: this.knockTex.createView() },
        { binding: 2, resource: this.knockSampler },
      ],
    });
  }

  /** (Re)create the preview atlas: `layers` layers of `edge` × `edge`, keeping resident layers when only the count grows. */
  #atlas(edge, layers) {
    const levels = edge >= 128 ? LEVELS : 1;
    const texture = this.device.createTexture({
      size: [edge, edge, layers],
      format: 'r8unorm',
      mipLevelCount: levels,
      usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC,
    });
    const old = this.previews;
    if (old && this.layers > 0 && old.width === edge && old.mipLevelCount === levels) {
      const enc = this.device.createCommandEncoder();
      for (let level = 0; level < levels; level += 1) {
        const e = Math.max(1, edge >> level);
        enc.copyTextureToTexture({ texture: old, mipLevel: level }, { texture, mipLevel: level }, [e, e, Math.min(this.layers, layers)]);
      }
      this.device.queue.submit([enc.finish()]);
    }
    old?.destroy();
    this.previews = texture;
    this.levels = levels;
    this.layers = layers;
    this.#bindTiles();
  }

  /**
   * Set the longest preview edge in pixels. Zero releases the atlas.
   * Changing the size clears the stored previews. The stage uploads them
   * again at the new size.
   */
  setPreviewEdge(edge, layers = 1) {
    if (edge === this.previewEdge) return;
    this.previewEdge = edge;
    this.#atlas(Math.max(1, edge), edge > 0 ? Math.min(MAX_LAYERS, Math.max(1, layers)) : 1);
  }

  #bindTiles() {
    this.tileBind = this.device.createBindGroup({
      layout: this.tilePipe.getBindGroupLayout(0),
      entries: [
        { binding: 0, resource: { buffer: this.frameUniform } },
        { binding: 1, resource: { buffer: this.tileBuffer } },
        { binding: 2, resource: this.previews.createView({ dimension: '2d-array' }) },
        { binding: 3, resource: this.sampler },
        { binding: 4, resource: { buffer: this.peakBuffer } },
      ],
    });
  }

  #growCells(capacity) {
    const usage = GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST;
    this.cellBuffer?.destroy();
    this.orderBuffer?.destroy();
    this.cellBuffer = this.device.createBuffer({ size: capacity * 4, usage });
    this.orderBuffer = this.device.createBuffer({ size: capacity * 4, usage });
    this.cellCapacity = capacity;
    this.#bindMosaic();
  }

  #bindMosaic() {
    this.mosaicBind = this.device.createBindGroup({
      layout: this.mosaicPipe.getBindGroupLayout(0),
      entries: [
        { binding: 0, resource: { buffer: this.mosaicUniform } },
        { binding: 1, resource: { buffer: this.bandBuffer } },
        { binding: 2, resource: { buffer: this.cellBuffer } },
        { binding: 3, resource: { buffer: this.orderBuffer } },
      ],
    });
  }

  resize(width, height, dpr) {
    this.size = [width, height];
    this.dpr = dpr;
  }

  /** Upload a preview's luma (long edge ≤ `previewEdge`) and its ½, ¼ copies into atlas layer `slot`. */
  setPreview(slot, luma, width, height) {
    const edge = this.previewEdge;
    if (edge === 0 || width > edge || height > edge || slot >= MAX_LAYERS) return;
    if (slot >= this.layers) {
      let layers = this.layers;
      while (layers <= slot) layers *= 2;
      this.#atlas(edge, Math.min(layers, MAX_LAYERS));
    }
    let level = { luma, width, height };
    for (let mip = 0; mip < this.levels; mip += 1) {
      if (mip > 0) level = halve(level);
      this.device.queue.writeTexture(
        { texture: this.previews, origin: [0, 0, slot], mipLevel: mip },
        level.luma,
        { bytesPerRow: level.width, rowsPerImage: level.height },
        [level.width, level.height, 1],
      );
    }
  }

  get previewSlots() {
    return MAX_LAYERS;
  }

  get peakSlots() {
    return PEAK_SLOTS;
  }

  /** 256 peak bytes for waveform slot `slot`. */
  setPeaks(slot, peaks) {
    if (slot >= PEAK_SLOTS) return;
    const bytes = new Uint8Array(PEAK_WORDS * 4);
    bytes.set(peaks.subarray(0, bytes.length));
    this.device.queue.writeBuffer(this.peakBuffer, slot * PEAK_WORDS * 4, bytes);
  }

  /** Upload cells [from, to), and the band order when `order` is given (it changed). */
  /** The title knockout distance field (js/knockout.js), uploaded when it changes. */
  setKnockout(k) {
    if (k === this.knockout) return;
    this.knockout = k;
    this.#knockTexture(k);
  }

  setCells(cells, count, from, to, order) {
    if (order) this.order = order;
    if (count > this.cellCapacity) {
      let cap = this.cellCapacity;
      while (cap < count) cap *= 2;
      this.#growCells(cap);
      from = 0;
      to = count;
      order = this.order;
    }
    if (to > from) {
      this.device.queue.writeBuffer(this.cellBuffer, from * 4, cells.buffer, cells.byteOffset + from * 4, (to - from) * 4);
    }
    if (order) {
      this.device.queue.writeBuffer(this.orderBuffer, 0, order.buffer, order.byteOffset, Math.min(order.length, count) * 4);
    }
  }

  render(scene) {
    if (this.destroyed) return;
    const [w, h] = this.size;
    // A collapsed stage (minimized window, zero-size layout) has nothing to show; WebGPU refuses
    // zero-sized surfaces, so skip the frame instead of drawing into a 1 px stand-in.
    if (!(w >= 1 && h >= 1)) return;
    try {
      this.#render(scene, w, h);
    } catch (err) {
      // getCurrentTexture() throws on a canvas whose context was lost or never configured.
      console.warn('WebGPU frame failed:', err);
      this.#fail(err);
    }
  }

  #render(scene, w, h) {
    const d = this.device;
    // The stage sizes the backing store (exact device-pixel box where the browser reports it).
    const { width: pw, height: ph } = this.context.canvas;

    const enc = d.createCommandEncoder();
    const pass = enc.beginRenderPass({
      colorAttachments: [
        {
          view: this.context.getCurrentTexture().createView(),
          clearValue: { r: CLEAR_RGB[0], g: CLEAR_RGB[1], b: CLEAR_RGB[2], a: 1 },
          loadOp: 'clear',
          storeOp: 'store',
        },
      ],
    });

    if (scene.mosaic && scene.mosaic.squares > 0) {
      const m = scene.mosaic;
      if (m.bandCount > this.bandCapacity) {
        while (this.bandCapacity < m.bandCount) this.bandCapacity *= 2;
        this.bandBuffer.destroy();
        this.bandBuffer = d.createBuffer({ size: BAND_BYTES * this.bandCapacity, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST });
        this.#bindMosaic();
      }
      d.queue.writeBuffer(this.bandBuffer, 0, m.bands, 0, m.bandCount * BAND_BYTES);
      const f = new Float32Array(this.mosaicData);
      const u = new Uint32Array(this.mosaicData);
      f[0] = pw;
      f[1] = ph;
      f[2] = scene.time;
      u[4] = m.bandCount;
      f[5] = scene.motion;
      f[6] = this.dpr;
      f[7] = scene.hair;
      u[8] = m.squares;
      d.queue.writeBuffer(this.mosaicUniform, 0, this.mosaicData);
      pass.setPipeline(this.mosaicPipe);
      pass.setBindGroup(0, this.mosaicBind);
      pass.draw(4, m.squares + Math.max(0, m.bandCount - 1));
    }

    if (scene.tileCount > 0) {
      if (scene.tileCount > this.tileCapacity) {
        while (this.tileCapacity < scene.tileCount) this.tileCapacity *= 2;
        this.tileBuffer.destroy();
        this.tileBuffer = d.createBuffer({ size: TILE_BYTES * this.tileCapacity, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST });
        this.#bindTiles();
      }
      d.queue.writeBuffer(this.tileBuffer, 0, scene.tiles, 0, scene.tileCount * TILE_BYTES);
      const f = this.frameData;
      f[0] = w;
      f[1] = h;
      f[2] = this.dpr;
      f[3] = scene.time;
      f[4] = scene.motion;
      f[5] = scene.hair;
      f[6] = this.levels;
      f[7] = 0;
      const hv = scene.hoverRect;
      f[8] = hv ? hv.x : 0;
      f[9] = hv ? hv.y : 0;
      f[10] = hv ? hv.w : 0;
      f[11] = hv ? hv.h : 0;
      d.queue.writeBuffer(this.frameUniform, 0, f);
      pass.setPipeline(this.tilePipe);
      pass.setBindGroup(0, this.tileBind);
      pass.draw(4, scene.tileCount);
    }

    if (scene.field && scene.field.fade > 0) {
      const fl = scene.field;
      this.setKnockout(fl.knockout);
      const fd = this.fieldData;
      fd.set([pw, ph, fl.center[0], fl.center[1], fl.radii[0], fl.radii[1], fl.pointer[0], fl.pointer[1]], 0);
      fd.set([fl.pitch, fl.radius, fl.scale, fl.time, fl.lens, fl.gather, fl.alpha, fl.fade, fl.intro, scene.motion, fl.knockLo, fl.knockHi], 8);
      fd.set([fl.knockRange, 0, 0, 0], 20);
      fd.set(fl.kbox, 24);
      fd.set(fl.quad0, 28);
      fd.set(fl.quad1 || [0, 0, 0, 0], 32);
      d.queue.writeBuffer(this.fieldUniform, 0, fd);
      pass.setPipeline(this.fieldPipe);
      pass.setBindGroup(0, this.fieldBind);
      pass.draw(4, fl.quad1 ? 2 : 1);
    }

    pass.end();
    d.queue.submit([enc.finish()]);
  }

  destroy() {
    if (this.destroyed) return;
    this.knockTex?.destroy();
    this.destroyed = true;
    try {
      this.context.unconfigure();
    } catch {
      /* already gone */
    }
    this.device.destroy();
  }
}

/** A luma plane at half size (2 × 2 box average, odd edges repeat the last texel). */
export function halve({ luma, width, height }) {
  const w = Math.max(1, Math.ceil(width / 2));
  const h = Math.max(1, Math.ceil(height / 2));
  const out = new Uint8Array(w * h);
  for (let y = 0; y < h; y += 1) {
    const y0 = Math.min(height - 1, 2 * y);
    const y1 = Math.min(height - 1, 2 * y + 1);
    for (let x = 0; x < w; x += 1) {
      const x0 = Math.min(width - 1, 2 * x);
      const x1 = Math.min(width - 1, 2 * x + 1);
      out[y * w + x] = (luma[y0 * width + x0] + luma[y0 * width + x1] + luma[y1 * width + x0] + luma[y1 * width + x1] + 2) >> 2;
    }
  }
  return { luma: out, width: w, height: h };
}
