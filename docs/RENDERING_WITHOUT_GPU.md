# Rendering without a GPU

Status: binding design, 2026-12-12; reviewed and re-measured the same day (§1.7); revised the same
day to a 60 fps floor on the CPU renderer and re-measured for it (§1.8). The owner's requirement,
verbatim: "yes obviously this should work on non-gpu machines too". The frame-rate rule comes from
the owner's words, verbatim: "no FPS cap... we want 60+ fps without a doubt in cpu only
scenarios", and, on hearing that the earlier design lowered the CPU renderer's frame rate while
compressing: "you are saying a cpu renderer we will use will be less performant than html/css?
how is that even possible?". The standing rule still applies, verbatim: aesthetics matter
"BUT SHOULD NOT COME AT COST OF COMPRESSION/OPTIMIZATION PERFORMANCE". The app must work fully and
still look and move like Lighter on machines without a usable GPU, while GPU acceleration stays
the fast path. Where 60 fps and compression conflict (§4.6), this document states the cost
instead of hiding it or capping the frame rate.

This document decides the renderer ladder, runtime switching, the CPU renderer, parity, budgets,
the web mirror, the codec and failure-path fixes, and how all of it is verified. It overrides
`docs/DISTRIBUTION.md` where that file says the GUI falls back to WARP, llvmpipe or lavapipe and
then shows an error (its "No GPU" row and W9's adapter fallback). §11 lists the edits other
documents need.

Every number below was measured by five probes on 2026-12-11 and 2026-12-12 (method given with
each), unless it is marked *estimate* or *calculated*. Where §1.8 and an earlier section disagree,
§1.8 is the later measurement and wins. Sources for driver and OS facts are listed
at the end.

The historical baseline in §1 predates the retained CPU renderer. The desktop app now runs
the full scene on the CPU, including compression, mosaic, previews and the split loupe.
See [UI internals](UI_INTERNALS.md) for the current startup sequence and live checks.
`LIGHTER_RENDERER=cpu` disables GPU startup. `lighter-app --self-test` runs an offscreen
CPU check and reports isolated adapter tests when GPU discovery is enabled. The budgets
below remain targets to verify on each machine.

## 0. Decisions

1. **Two renderers.** The GPU renderer (wgpu on a hardware adapter, unchanged) and Lighter's own
   CPU renderer (`raster`, extended from the media-free first-frame rasteriser to every primitive,
   layer and the mosaic). Both draw the same `Scene`, so layout cannot differ between them.
2. **No software GPU draws the window.** WARP, lavapipe, llvmpipe, softpipe and SwiftShader
   (`wgpu::DeviceType::Cpu`) are never used for the product window. For the same frame they cost
   25× (lavapipe on one thread) to more than 2,000× (WARP on every core) the CPU renderer's CPU
   time and 4× to 14× its private memory (§1, §1.7). They stay in the project as test oracles
   only (§9).
3. **Selection is automatic.** There is no user setting. `LIGHTER_RENDERER` exists for tests and
   support only (§2.7).
4. **Rendering never ends the process.** No adapter, a surface that cannot present, a failed
   device, a lost device or a stuck swapchain all leave the window on the CPU renderer. The only
   fatal UI error is "no window can be created at all", and it shows a native message (§8.3).
5. **Switching works both ways at any time** (startup, device loss, adapter removal, remote
   session connect and disconnect, driver install) with no visible jump and no lost state (§3).
6. **The CPU renderer never drops below 60 fps and has no frame-rate cap.** In every state,
   compressing or not, it draws with full motion: develop drift, frontier shimmer, springs,
   loupe, live resize. When frames fit the display interval it runs at the display's refresh
   rate (120 or 144 Hz included). Idle draws 0 frames, and a hidden or minimized window draws
   nothing. It fits in the UI's reserved CPU (ARCHITECTURE §4.6) by being fast: damage
   tracking, cached static layers, row-lazy image caches, per-cell DEVELOP and an incremental
   mosaic (§4.2–4.5). Some frames cannot finish on one CPU in time: large windows during a
   full-window develop, a loupe zoom or a live resize, and slow CPUs at 1080p. Those frames are
   split over helper threads, which take CPU time from codec threads for those frames only.
   That cost is measured and stated in §1.8 and N7. On a one-CPU machine every UI millisecond
   comes from the only codec slot: 60 fps of 2–4 ms frames takes 12–24 % of its throughput
   (§4.6). There is no rate limit of any kind, and the renderer never chooses a still form.
7. **One integer hash everywhere.** `hash21` in `prim.wgsl`, its CPU copy and the web shaders
   become one 32-bit integer hash, so CPU and every GPU agree within 2 levels (§5).
8. **Web mirror:** WebGPU on a hardware adapter, otherwise Canvas 2D (no WebGL tier). The
   idle-frame bug is fixed, there is no frame-rate cap, the mosaic is written as dirty blocks
   and the develop dots are filled in batches (§7).
9. **A GPU driver is first tried in a throwaway child process.** The first start after any
   driver, GPU or OS change runs `lighter-app --gpu-probe`, which opens each candidate adapter
   offscreen and checks a canary frame against the CPU renderer (§2.3a). A driver that crashes,
   hangs or misdraws costs that child, never the window or a running session, and a rejected
   adapter leaves no driver code in the app: an in-process attempt that ends in rejection keeps
   26 MB private on Windows and 56–80 MB resident on Linux for the rest of the session (§1.7).

## 1. Evidence

All runs used one machine: AMD Ryzen 9 5950X (16 cores, 32 threads), Windows 11 Pro 26300,
RTX 3090, 144 Hz; Linux numbers from WSL2 Ubuntu 24.04.5 (kernel 6.6.87.2, Mesa 25.2.8 with
LLVM 20.1.2) on the same host. wgpu 31.0.1, Rust 1.94.0, release builds. Three other workflows
kept the machine 65–100 % busy throughout (sampled with `Get-Counter '\Processor(_Total)\%
Processor Time'`), and the project's own `first_frame_cpu_cost` test gave 3.6–7.8 ms here against
the documented 1.6 ms. **Absolute times are inflated 2–5×; the ratios between paths are the
reliable result.** Sizes are physical pixels: "920 × 336 @2x" is 1840 × 672, "1080@2x" is
3840 × 2160.

### 1.1 One idle frame at 1840 × 672, every path

| Path | Wall p50 | CPU per frame | Method |
| --- | --- | --- | --- |
| RTX 3090, DX12 | 0.35 ms (p99 2.8) | 0.3–1.07 ms (all scenes) | warp_probe `frames`: update + build + upload + draw + wait, 120 frames after 10 warm-up, HIGH priority, CPU from `QueryProcessCycleTime` |
| WARP, all 32 logical CPUs | 290 ms (p99 304) | 7.4 s (25.5 cores) | same test, 20 frames after 3 warm-up |
| WARP, affinity 1 core | 1516 ms | 1.22 s | `SetProcessAffinityMask` before the device, 10 frames after 3 warm-up |
| WARP, 31 spinning threads standing in for codecs | 426 ms | 2.18 s (5.1 cores) | spinners in a child process, normal priority, 10 frames |
| lavapipe, default 32 threads | 10.5 ms (p99 16.3) | ≈ 177 ms (16.2 cores) | nogpu_probe, 120 frames after 10 warm-up, pointer moving, `getrusage` |
| lavapipe, `LP_NUM_THREADS=1` | 79.4 ms (p99 87.7) | 86 ms | same, 40 frames |
| `raster.rs` today, 1 thread | 8.1 ms (Windows run), 5.3–9.3 ms (WSL run), 3.40 ms (prototype run) | same as wall | 60 / 30 / 40 draws in the respective probes |
| CPU renderer prototype, 1 thread | 2.22 ms | same | cpu_proto `a_full_frame_costs`, 40 frames at 60 Hz steps |
| CPU renderer prototype, 8 threads | 0.68 ms | about the same total as 1 thread | same, rayon pool of 8, interleaved 16-row bands |

WARP has no documented thread-count setting; holding it to 2 cores costs 1.2 s per frame. Any
per-process limit (affinity, CPU sets, job-object rate) also limits the in-process pure-Rust
codecs (ARCHITECTURE §1.1), so it cannot be used to bound WARP.

### 1.2 Larger scenes

WARP, wall p50 / CPU per frame (same `frames` test as §1.1):

| Scene | 1840 × 672 | 1920 × 1080 | 3840 × 2160 |
| --- | --- | --- | --- |
| Idle | 290 ms / 7.4 s | 416 ms / 11.3 s | 1635 ms / 46.8 s |
| 24 tiles with previews | 610 ms / 16.3 s | 969 ms / 25.8 s | 3700 ms / 106 s |
| 1,000,000-cell mosaic, 2,000 updates per frame | 239 ms / 5.2 s | 395 ms / 9.3 s | 1312 ms / 35.5 s |
| Compartment open | 423 ms / 10.0 s | 805 ms / 21.1 s | 3067 ms / 85.0 s |

lavapipe at 32 threads (CPU per frame): 1080p idle ≈ 263 ms, tiles ≈ 728 ms, mosaic 327 ms
(92.8 ms wall, limited by its single-threaded vertex stage at 55,556 instanced squares); 4K idle
≈ 1302 ms, tiles ≈ 2768 ms.

CPU renderer prototype (cpu_proto, wall p50, full redraw, 40 frames):

| Scene | 1 thread: 1840 × 672 / 1080 / 4K | 8 threads: same sizes |
| --- | --- | --- |
| Idle | 2.22 / 6.40 / 26.5 ms | 0.68 / 1.08 / 8.4 ms |
| 1M mosaic (reduce + fill) | 15.2 / 22.8 / 105.8 | 4.7 / 3.7 / 13.1 |
| 7 groups | 8.9 / 16.7 / 81.0 | — |
| DEVELOP, tap tables | 55.4 / 82.4 / 366 (90.1 / 123 / 438 without) | 7.6 / 12.8 / 49.2 |
| Static image, tap tables | 43.0 / 75.1 / 287 (91.7 / 157 / 662 without) | 6.1 / 10.1 / 34.7 |
| 24-image grid | 42.0 / 67.0 / 291 | 5.3 / 7.6 / 28.5 |

Damage-only frames, 1 thread (bit-identical to a full redraw at every size):

| Flow | 1840 × 672 | 1080@1x | 1080@2x |
| --- | --- | --- | --- |
| 1M mosaic, 2,000 cell updates per frame, 240 frames, 32 px tiles, p50 / p99 | 0.82 / 2.06 ms (8,548 squares) | 1.61 / 4.02 ms (55,556 squares) | 3.90 / 9.56 ms |
| DEVELOP with drift off, progress 11 % → 90 % in 1 % steps, p50 / p99 | 10.97 / 15.46 ms | 10.40 / 14.48 ms | 37.1 / 43.0 ms |

Loupe resample from a 4032 × 3024 source (12 iterations; 200 for the divider): per-pixel 114.6 ms
at 1840 × 672 on 1 thread; separable zoom 1 at 22.7 / 31.0 / 121.8 ms (1 thread) and
6.2 / 7.8 / 23.3 ms (8 threads); zoom 4 at 14.1 / 24.2 / 88.7 ms; a divider move with both sides
cached p50 0.004–0.04 ms, p99 0.18–1.58 ms.

### 1.3 The real app: startup, idle, pacing

| Measure | CPU-only app | App on WARP | App on lavapipe (WSLg) | App on RTX 3090 |
| --- | --- | --- | --- | --- |
| First pixels (CPU frame) | p50 63.4 ms (60.3–65.7), 10 runs | median 75.6 ms (70.9–134.2), 5 runs | 45–50 ms after `main` warm; 263 ms cold (event loop 191 ms) | 55.2 ms median (UI_INTERNALS §11) |
| First GPU frame | — | 566 ms (507–747) | 328–453 ms warm, 934 ms cold | 474 ms median |
| Idle frames in 1.5 s | 0 | 0 | 0 | 0 |
| Idle working set before trim → after trim → after next frame | 24.3 → 0.56 → 4.0 MB | 64 → 5.7 → 13.9 MB | 145 MB (Linux has no trim) | 105 → 0.72 → 9.8–12.5 MB |
| Private bytes | 8.7 MB | 119.5 MB | 42–43 MB | 163–164.5 MB |
| Pointer motion over idle, 3 s | frame p50 1.15–1.23 ms, p99 2.85–3.36 ms incl. present | 58–59 frames (≈ 19 fps), 68.6 CPU-s over 3.8 s (≈ 18 cores) | 179 frames at 60 Hz, ≈ 2.9 cores | 180 frames at 60 Hz, 0.017 ms GPU |

Methods: `LIGHTER_UI_PROBE=startup|idle|pacing` on scratch builds with `LIGHTER_FORCE_CPU`,
`LIGHTER_FORCE_FALLBACK=1` or the default pick, fresh `LOCALAPPDATA`; Linux with `/usr/bin/time`
and `/proc/self/statm`. A Linux run with no adapter peaked at 15.1 MB RSS with the window, UI,
fonts and CPU frame up; lavapipe device creation alone adds about 76 MB resident.

The CPU-only present (full copy plus `StretchDIBits`, 920 × 336 @1x) costs p50 0.39–0.42 ms,
p99 1.65–2.57 ms. Inside the 150 ms `RESIZE_UNPACED` window the CPU path drew about 95 frames
0.9–3.3 ms apart.

### 1.4 Parity

- `raster.rs` against WARP, the 16 `cpu_frame` cases: max 1 level, 98.1–99.5 % of pixels
  identical. Against lavapipe and llvmpipe: max 1. Against NVIDIA: max 1 at 1840 × 672, max 2–3
  at 1080@1x and 4K (17–466 pixels over 1).
- WARP, lavapipe and llvmpipe against the RTX 3090: idle, drag-over and mosaic within 2–3 levels;
  scenes with a developing tile max 47–84 levels on 0.12–0.5 % of pixels, all at DEVELOP halftone
  dot edges. `render_states` passes 16/16 on WARP (191.5 s), lavapipe and llvmpipe.
- Root cause: `hash21` (`fract` of products of large floats) is ill-conditioned. In f32 against
  f64 it differs by more than 0.01 at 863 of 900 lattice points (worst 0.4996). CPU against GPU
  on DEVELOP: max 83 levels, 30,616 of 1,236,480 pixels off by more than 4.
- With the integer hash of §5.1 in both the shader and the CPU: every scene and size within 1–2
  levels, except `single_develop` at 1840 × 672 with max 15 on 2 pixels.

### 1.5 What the product does today without a GPU

| # | Defect (read in code, confirmed by running) |
| --- | --- |
| a | Windows: `GpuContext::new` picks WARP when it is the only adapter (Basic Display Adapter, Hyper-V without GPU-P, RDSH, Haswell). The app runs at ≈ 19 fps using ≈ 18 cores, against the codec budget B = max(1, cpus − 1). |
| b | Any of `NoAdapter`, "the GPU adapter cannot present to this window", a failed device or a failed `recover_device` calls `event_loop.exit()`. Release Windows builds have no console, so the window shows at 91 ms and vanishes at 155 ms with exit code 1. Linux exits with rc 1 in 0.08 s. |
| c | Linux: the instance has no display handle, so a GL adapter cannot present; GL adapters (type `Other`) outrank lavapipe; a GL 3.3 adapter is picked and then fails `request_device` ("max_compute_workgroup_size_z ... allowed 0"), then segfaults. Mali GLES reports 0 vertex storage blocks. |
| d | The CPU rasteriser is consumed at the takeover (`into_atlas`). A swapchain that keeps returning Timeout, Occluded or Validation is retried every 100 ms forever, leaving the last CPU frame frozen. `recover_device` runs adapter enumeration (≈ 0.5 s) on the UI thread. |
| e | `raster.rs` draws no IMAGE, DEVELOP, visible mosaic or loupe; for those scenes it keeps the previous frame. |
| f | Windows: GDI on the same HWND after a DXGI flip-model swapchain has presented is invisible (screen and `PrintWindow` stayed at the old pixel even after `RedrawWindow`); a child HWND is visible over it. |
| g | `hash21` makes DEVELOP differ by up to 83 levels between CPU and GPU (§1.4). |
| h | WARP's glyph branch (`textureSampleLevel` inside the ubershader) dominates its frame: `textureLoad` instead took the idle frame from 301 to 145 ms. |
| i | lavapipe idle working set 145 MB; device creation +76 MB. |
| j | `Ui::needs_frame` is true for the whole time any job is active (shimmer and drift), so the CPU path would draw continuously while compressing. |
| k | `RESIZE_UNPACED` lets the CPU path draw back-to-back frames for 150 ms. |
| l | The Windows presenter copies every frame (`extend_from_slice`), doubling framebuffer memory. |
| m | `cpu_frame`, `render_states` and the perf GPU timings print "skipping GPU test" and pass when no adapter exists, so a GPU-less CI is green without testing anything. |
| n | Web: `Tween.set` restarts a finished tween given the same target (`web/js/motion.js:83`), so a finished session redraws at 60 fps (Canvas 2D) or 144 fps (WebGPU) forever. Canvas 2D on a software browser uses 61–153 % of a core. |
| o | Codecs: the mid-encode hardware failure fallback is untested, the cached hardware selection is not demoted after it, and `gpu_failure` treats every error except Cancelled and Io as a GPU failure. |
| p | X11 without `libxkbcommon-x11.so` makes winit panic before any window (rc 101). The planned deb `Recommends` omits `libxkbcommon-x11-0`. |
| q | macOS has no software Metal adapter, so a macOS VM without paravirtualized graphics gets `NoAdapter` and exits (b). |

### 1.6 Web mirror

Headless Edge 159 with `--disable-gpu` against a mock `lighter serve`, CDP instrumentation, card
920 × 336 CSS px: `navigator.gpu` exists, `requestAdapter()` returns null and the page uses Canvas
2D; WebGL2 is still offered as "ANGLE (... Microsoft Basic Render Driver ...)", which is WARP.

| Scene, Canvas 2D without a GPU | dpr 1 | dpr 2 or 1280 × 800 filled |
| --- | --- | --- |
| 24 tiles live | 60.2 fps, JS p50 1.4 ms, 61–80 % of a core | 55.8–60.3 fps, 107–149 % |
| 1M mosaic live, ≈ 2,000 updates per 16 ms | 60 fps, JS p50 4.3–5.3 ms, 63–77 % | 58.8–61.5 fps, 60–153 % |
| Same with 4× CPU throttling (*estimate* of a low-end machine) | tiles 41 fps, mosaic 24.2 fps | mosaic 8.1 fps, filled 4.5 fps (JS p99 278 ms) |

Idle frames: 0 in every configuration with no session; 181–436 frames in 3 s after a session
finished (the `Tween.set` bug); 0 with the one-line fix. Two Canvas 2D reruns under heavier
contention (7–27 fps) were discarded as unrepresentative.

### 1.7 Review re-measurement

A second pass on the same machine, from a scratch copy of `crates/lighter-ui` with two switches
added (GPU thread never started; `force_fallback_adapter`), release builds. The other workflows
kept the Windows host 36–78 % busy during the runs (`Get-Counter`, 1 s samples). Linux from WSL2
Ubuntu 24.04 with Mesa 25.2.8, release build without LTO.

| Number the design leans on | Method | Design said | Re-measured | Verdict |
| --- | --- | --- | --- | --- |
| CPU renderer, idle frame, 1 thread (decision 2, N4, N5) | `raster.rs` as it is today; idle UI, per frame `update` + `build`, then `draw` timed alone; 200 frames after 20 warm-up, scene time advanced 1/60 s per frame; thread CPU from `GetThreadTimes` | 2.22 / 6.40 / 26.5 ms p50 at 1840 × 672 / 1080 / 4K (prototype) | Windows: p50 2.04 / 5.13 / 19.5 ms, p99 4.78 / 15.5 / 39.2 ms, thread CPU 2.19 / 5.39 / 19.3 ms per draw. WSL: p50 1.50 / 2.52 / 10.8 ms, p99 2.55 / 3.66 / 13.4 ms. Scene build 0.01–0.05 ms p50 | Holds. Today's `raster.rs` already draws the idle frame at the prototype's speed; its 8.1 ms and 5.3–9.3 ms figures in §1.1 were load. p99 under load is 2–3× p50, which N4 must absorb (§6) |
| Software GPU, same frame (decision 2) | `Renderer::draw` into an `Offscreen`, then `wait_idle`; 1840 × 672; 10 frames after 3 warm-up (6 when pinned); process CPU from `GetProcessTimes`; lavapipe by wall time only (Linux `process_cpu_time` is not implemented) | WARP 290 ms wall, 7.4 CPU-s; on one core 1.22 CPU-s; lavapipe on one thread 79.4 ms | WARP 207 ms wall, 4.45 CPU-s per frame (21.5 cores), 118.5 MB private; WARP started with `start /affinity 2`: 949 ms wall, 0.875 CPU-s; lavapipe 5.3 ms wall at its default thread count, 45.6 ms with `LP_NUM_THREADS=1`; RTX 3090 0.50 ms | Holds: 25× (lavapipe, one thread, against 1.73 ms thread CPU on Linux) to 2,000× (WARP, every core) the CPU renderer |
| CPU-only app: first pixels, idle memory (N1, N3) | scratch `lighter-app` with the GPU thread never started; `LIGHTER_UI_PROBE=startup` 10 runs and `idle` 3 runs, each with a fresh `LOCALAPPDATA` under the scratch folder | first pixels p50 63.4 ms (60.3–65.7); working set 24.3 → 0.56 → 4.0 MB, private 8.7 MB | first pixels p50 71.5 ms (62.6–104.1, 1 run of 10 over 100 ms); working set 24.1 → 0.59 → 3.8–4.6 MB, private 9.1 MB; 0 idle frames | Memory holds. N1 is tight on a loaded machine; it is the startup path every machine shares (the CPU frame is always first), not a no-GPU cost |
| Windows preflight (§2.4: *estimate* under 5 ms) | fresh process: `CreateDXGIFactory1`, `EnumAdapters1`, `GetDesc1`, `CheckInterfaceSupport`; then also `D3D12CreateDevice(adapter, FL11_0, NULL)` on the hardware adapter; 5 runs each | under 5 ms | DXGI only 12.9–16.7 ms wall, +0.6 MB private (it loads `dxgi.dll`); with the D3D12 query on the RTX 3090 182–229 ms, +29 MB private (it loads the vendor driver, which the GPU path then reuses) | Estimate was low; harmless off the UI thread (§2.4) |
| A rejected in-process attempt (new) | wgpu instance, `enumerate_adapters`, everything dropped, memory read 0.5 s later | §4.8: "wgpu, drivers: 0" | Windows (DX12 lists RTX 3090 and WARP): private 2.5 MB → 71.5 while alive → 28.9 MB after the drop. WSLg (Vulkan lavapipe, GL llvmpipe): RSS 3.7 → 98.3 → 83.3 MB after the drop, 20.1 MB of it private; Vulkan only: 59.6 MB RSS, 10.1 MB private. The GL enumeration took 9.5 s in WSLg | Breaks N3 for the rest of any session that tried and rejected an adapter. Fixed by the child probe (§2.3a) |
| `hash21` conditioning (§1.4) | numpy, f32 against f64 on a 30 × 30 lattice | 863 of 900 points off by more than 0.01 | 863 of 900 | Holds. The integer hash of §5.1 has mean 0.5003 and standard deviation 0.2879 over 256 × 256 points (uniform: 0.5, 0.2887) |

Not re-measured in this pass: the prototype's mosaic, develop and loupe figures (`cpu_proto` no
longer exists), parity after the integer hash, and the web numbers. §1.8 re-measures the first
and the last on a new prototype.

### 1.8 The 60 fps floor: one CPU, helpers, codec cost (2026-12-12)

**Prototype.** A scratch copy of `crates/lighter-ui` with a `proto` module. It is a
damage-driven CPU renderer that implements §4.2–4.5: diffed prims; row-lazy IMAGE caches with
the 4-tap window; per-cell DEVELOP (cell table and max-coverage splat, the general formula only
in the resolve band); the incremental mosaic with shimmer; the loupe with cached sides and the
gesture filter; helper threads on interleaved 16-row bands. The real `Ui` builds the scenes
(`update` + `build`) from synthetic sessions, and scene time advances 1/60 s per frame. Release
build at the x86-64 baseline; `-C target-cpu=x86-64-v3` gained only 5–10 %.

**Method.** Per frame: the UI thread's CPU time from `QueryThreadCycleTime` (TSC calibrated
over 500 ms; `GetThreadTimes` agrees), each helper's CPU time, and wall time. Paced at 60 Hz,
300 frames after warm-up, p50 and p99. These frame times exclude the present, which Table D
measures separately; §6.1 adds the two. Configurations:

- T1: one thread, no affinity, no codec stand-ins.
- A2 and A4: the process held to 2 or 4 physical cores (SMT siblings excluded), with 31
  normal-priority threads spinning in the process as codec stand-ins.
- R4: 2 physical cores with both SMT siblings, so 4 logical CPUs (a 4-vCPU runner's shape),
  with 31 spinners.
- MM: as A2 or A4, with the UI thread and helpers also registered with MMCSS.
- Codec cost: B threads at normal priority running miniz_oxide deflate, level 6, on 256 KiB
  chunks of a photo-like stream. Throughput is in MB/s, plus codec CPU (the sum of the workers'
  thread CPU time).

Other workflows kept the host 30–69 % busy (`Get-Counter` samples during the runs). Repeated runs vary by
20–50 %, and a few runs under heavier load doubled frame costs. Ranges below are repeats.
DEVELOP was checked against a per-pixel reference of `develop_color` on 300–7,000 pixels per
scene: p50 0, p99 1, max 1 level, with the same result at 1, 2 and 4 threads (the 1 px front
line is excluded; the reference omits it).

**Scenes.**

- `idle`: the empty-state field breathing, with the lens moving.
- `develop1`, `develop3`, `develop7`, `develop24`: that many image files, all active, tiles
  filling the window, fronts rising from about 0 %, drift on. With B slots, `developB` is the
  worst case (§4.6).
- `mosaic`: 1,000,000 cells, 2,000 finishing per frame along the frontier, shimmer on the
  active squares. `mosaic-scatter`: the same 2,000 updates spread over the whole mosaic.
- `loupe-drag`: the divider moving. `loupe-zoom`: a zoom step every frame over a 4032 × 3024
  source.
- `compartment`: opening and closing every 45 frames.
- `resize-tiles`, `resize-develop`, `resize-mosaic`: the window size changes every frame.

**Sizes** in physical pixels: S = 1840 × 672 (920 × 336 @2x, 1.24 Mpx); M = 1920 × 1080 @1x
(2.07 Mpx); L2 = 3840 × 2160 (1080p @2x); L1 = 3840 × 2160 @1x (8.29 Mpx each).

**Table A.** One thread (T1), thread CPU p50 / p99 in ms. The delivered fps is given where it
fell below 60. Wall time was within 0.3 ms of thread CPU.

| Scene | S | M | L2 | L1 |
| --- | --- | --- | --- | --- |
| idle | 1.57 / 2.25 | 2.82 / 4.30 | 9.48 / 12.85 | 2.75 / 4.21 |
| develop1 | 5.39 / 7.27 | 6.34 / 11.39 | 18.2 / 28.0 (50 fps) | 17.5 / 28.2 (51) |
| develop3 (A4) | 5.53 / 7.26 | 9.80 / 13.65 | 22.8 / 32.6 (38) | 26.7 / 35.1 (27) |
| develop7 (8 CPUs, no spinners) | 8.29 / 10.37 | 17.1 / 19.1 (51) | — | 42.2 / 47.4 (22) |
| develop24 | 8.69 / 12.47 | 17.2 / 23.5 (54) | 36.0 / 55.5 (25) | 44.4 / 62.7 (21) |
| mosaic | 0.51 / 1.05 | 0.59 / 1.08 | 0.68 / 1.25 | 0.98 / 1.56 |
| mosaic-scatter | 2.43 / 3.99 | 3.28 / 4.68 | 3.62 / 5.35 | 3.50 / 5.17 |
| loupe-drag | 0.45 / 4.06 | 0.75 / 7.28 | 1.44 / 3.30 | 1.49 / 3.21 |
| loupe-zoom | 5.54 / 13.1 | 9.41 / 24.9 (57) | 36.8 / 76.6 (23) | 27.7 / 63.7 (30) |
| compartment | 0.16 / 4.68 | 0.19 / 6.19 | 0.26 / 17.6 | 8.04 / 48.0 (38) |
| resize-tiles | 14.7 / 18.3 (59.5) | 16.8 / 25.0 (54) | 53.5 / 67.5 (19) | — |
| resize-develop | 12.4 / 14.5 (8.6 after the 4-tap ring) | 19.7 / 30.5 (47) | 56.1 / 69.2 (18) | — |
| resize-mosaic | 4.71 / 7.14 | 7.91 / 11.5 | 19.6 / 27.9 (49) | — |

**Table B.** With codec stand-ins on every allowed CPU and MMCSS: wall p50 / p99 in ms, and
the delivered fps. "Helpers" is the helpers' CPU per frame (p50).

| Scene | Size | CPUs | Threads | Thread CPU p50 / p99 | Helpers | Wall p50 / p99 | fps |
| --- | --- | --- | --- | --- | --- | --- | --- |
| idle | S | A2 | 1 | 2.04 / 3.65 | — | 2.05 / 3.66 | 60.0 |
| develop1 | S | A2 | 1 | 5.80 / 9.05 | — | 5.81 / 9.08 | 60.0 |
| develop24 | S | A2 | 1 | 9.8–10.1 / 13.9–14.1 | — | 9.8–10.1 / 14.0–14.2 | 60.0 |
| loupe-zoom | S | A2 | 1 | 6.84 / 14.0 | — | 6.86 / 15.1 | 60.0 |
| resize-develop | S | A2 | 1 | 11.9 / 15.4 | — | 12.0 / 18.8 | 59.7 |
| develop1 | M | A2 | 1 | 6.35 / 11.0 | — | 6.36 / 11.0 | 60.0 |
| develop3 | M | A2, A4 | 1 | 9.6–9.8 / 12.6–13.4 | — | 9.7–9.8 / 12.6–13.4 | 60.0 |
| develop3 | M | A2 | 2 | 5.4–5.5 / 7.7 | 4.9–5.0 | 5.5–5.6 / 7.7–9.3 | 60.0 |
| compartment | M | A2 | 1 | 0.18 / 5.84 | — | 0.18 / 5.85 | 59.9 |
| loupe-zoom | M | A2 | 2 | 7.04 / 14.1 | 6.74 | 7.25 / 16.2 | 60.0 |
| resize-develop | M | A2, A4 | 2 | 10.6–10.8 / 14.8–15.3 | 9.1–9.2 | 10.7–11.0 / 16.7–17.9 | 59.9–60.0 |
| mosaic | L1 | A2 | 1 | 1.35 / 1.97 | — | 1.35 / 1.98 | 60.0 |
| mosaic-scatter | L1 | A2 | 1 | 3.52 / 6.37 | — | 3.52 / 6.39 | 60.0 |
| develop1 | L2 | A2 | 2 | 10.3 / 16.7 | 9.59 | 10.6 / 20.8 | 59.3 |
| develop3 | L2 | A4 | 2 | 12.0 / 16.4 | 11.6 | 12.6 / 20.6 | 59.1 |
| develop3 | L1 | A4 | 2 / 3 / 4 | 14.8 / 21.2; 10.7 / 14.8; 9.0 / 13.5 | 13.8; 19.3; 24.1 | 18.6 / 26.5; 10.9 / 16.6; 11.3 / 17.2 | 52.6; 60.0; 59.8 |
| develop24 | L1 | A4 | 4 | 13.5 / 17.0 | 34.6 | 17.4 / 21.4 | 56.4 |
| loupe-zoom | L2 | A4 | 2 | 15.7 / 29.3 | 15.5 | 19.8 / 37.5 | 43.2 |
| loupe-zoom | L1 | A4 | 4 | 15.4 / 22.5 | 45.7 | 19.7 / 28.8 | 49.8 |
| resize-develop | L1 | A4 | 4 | 15.8 / 21.6 | 38.4 | 20.0 / 28.3 | 49.0 |

R4, the runner's shape, without MMCSS: S develop3 7.11 / 8.30 thread CPU on one thread; M
develop3 12.5 / 14.7 on one thread and 6.93 / 8.38 (helper 6.50) on two; S develop24 6.61 /
7.39 on two. With an SMT sibling busy, frames take 1.2–1.3× as long as on A4.

**Table C. Priority on Windows.** Same 2 cores, 31 spinners, develop24 at S, 600 frames, two
pairs of runs:

| UI thread | Thread CPU p99 | Wall p99 | fps |
| --- | --- | --- | --- |
| ABOVE_NORMAL | 12.5, 17.1 ms | 43.8, 48.6 ms | 51.0, 52.1 |
| ABOVE_NORMAL + MMCSS "Games" | 11.0, 16.5 ms | 11.1, 19.0 ms | 60.0, 59.7 |

Without MMCSS, every A2, A4 and R4 run had wall p99 of 22–45 ms whatever its thread CPU.

**Table D. Present** (`SetDIBitsToDevice` 1:1 from the framebuffer, above-normal thread, CPU
time p50 / p99): 1840 × 672 1.67 / 3.20 ms (1.35 ns/px); 1920 × 1080 1.94 / 3.42 ms
(0.94 ns/px); a 1840 × 64 strip 0.32 / 0.62 ms. 3840 × 2160 could not be measured (the host's
displays are 1920 × 1080); at 0.94 ns/px it is *estimated* at 7–8 ms.

**Table E. Codec cost.** Throughput relative to the window minimized (`off`), with MMCSS.

| CPUs (B) | Window | UI CPU, cores | UI frame p50 / p99 (ms) | Codec MB/s; codec CPU |
| --- | --- | --- | --- | --- |
| 1 CPU (B = 1); off: 15.3–16.1 MB/s, codec 0.92–0.96 cores | mosaic, 920 × 336 @1x | 0.024–0.028 | 0.36–0.43 / 0.83–1.18 | +1 %; 0 % |
| | develop1, 920 × 336 @1x | 0.14–0.16 | 2.2–2.6 / 3.6–3.7 | −19 to −23 %; −16 to −21 % |
| | mosaic, 920 × 336 @2x | 0.038 | 0.58 / 1.45 | −3 %; −2 % |
| | develop1, 920 × 336 @2x | 0.37 | 5.85 / 10.8 | −36 %; −36 % |
| | develop1, 1920 × 1080 @1x | 0.39 | 5.5 / 12.7 | −37 %; −38 % |
| | idle field, 920 × 336 @1x | 0.056–0.062 | 0.88–0.95 / 1.75–2.06 | −5 to −8 %; −5 to −7 % |
| 4 cores (B = 3); off: 46.9–48.5 MB/s | develop24 at S, UI thread alone | 0.51–0.57 | 8.5–9.4 / 11.7–12.8 | −1.6 to +3.8 % (noise) |
| | develop3 at M, UI thread alone | 0.50–0.56 | 8.9–10.2 / 13.4–18.2 | +0.3 to −6.5 % |
| | develop3 at M, UI + 1 helper | 0.50 | 8.8–9.2 / 13.1 | −5.5 to −7 % |
| | develop3 at L1, UI + 2 helpers | 1.36–1.41 | 27–29 / 43–44 | −19 to −20 % (under heavier load: frames took 2.5× their Table B time, so 60 fps would cost more) |
| | mosaic at L1, UI thread alone | 0.06–0.07 | 0.91–0.95 / 1.4–1.7 | −1.6 to +3.7 % (noise) |
| 2 SMT cores, 4 logical (B = 3, the runner's shape); off: 40.4 MB/s | develop3 at S, UI thread alone | 0.45–0.46 | 7.5–7.6 / 9.1–9.8 | −2.8 to −3.6 % |
| | develop24 at S, UI thread alone | 0.76–0.78 | 12.8–13.1 / 14.3–15.4 | −4.1 to −6.1 % |
| | develop3 at M, UI thread alone | 0.68–0.69 | 12.4–12.8 / 15.5–16.7 | −5.5 to −5.9 % |
| | develop3 at M, UI + 1 helper | 0.68 | 12.4–12.6 / 15.2–15.4 | −13.0 to −13.6 % |
| 4 SMT cores, 8 logical (B = 7); off: 86.7–88.0 MB/s | develop7 at M, UI + 1 helper | 0.99–1.01 | 16.9–17.0 / 19.4–20.5 (total of both threads) | −8.8 to −11.8 % |
| | develop7 at L1, UI + 3 helpers | 2.4–2.5 | 50–52 / 55–61 (not 60 fps under that load) | −26 to −28 % |

What Table E shows:

- MB per codec CPU-second stayed within 2 % on cores without an SMT sibling. So a codec
  loses exactly the CPU time the UI takes from it, and nothing more.
- On SMT machines the UI's reserve shares a core with a codec thread. The UI then costs 3–6 %
  even without helpers, and per-CPU codec efficiency drops 3–5 %.
- On one CPU the loss equals the UI's share of the CPU.

**WSL (Linux, CFS/EEVDF).** WSL2 Ubuntu 24.04 (kernel 6.6, EEVDF), the same prototype built for
Linux, thread CPU from `CLOCK_THREAD_CPUTIME_ID`, paced, 300 frames. Wall p50 / p99 in ms:

| Configuration | Scene, size | Wall p50 / p99 | fps |
| --- | --- | --- | --- |
| one thread, no codecs | idle S; develop3 S; develop3 M; mosaic L1; loupe-zoom S; resize-develop S | 2.64 / 3.68; 6.36 / 9.61; 9.20 / 11.4; 0.96 / 1.14; 5.26 / 12.3; 9.94 / 10.9 | 60 in all |
| B = cpus − 1 codec threads at nice 0 (the product's count): 2 cores with 1, 4 cores with 3 | develop3 S; develop3 M; develop3 M with 1 helper | 5.62 / 6.34; 8.18 / 8.99–9.04; 8.27 / 9.12 | 60 in all |
| 31 codec threads on 2 cores, nice 0 | develop3 S; develop1 M; develop3 M with 1 helper; mosaic L1 | 22.3 / 126; 101 / 178; 132 / 171; 0.84 / 1.25 | 24.3; 10.6; 7.5; 48.2 |
| same, codecs at nice +10 | same four | 10.1 / 18.2; 14.3 / 28.0; 17.6 / 30.5; 0.72 / 0.91 | 59.5; 52.4; 49.7; 60 |
| same, codecs at nice +19 | develop3 S; develop1 M | 5.40 / 11.9; 5.93 / 7.63 | 60; 60 |

Linux shares CPU by weight, not strict priority. With the product's B threads the UI keeps a
CPU to itself at nice 0. Once codec threads outnumber the CPUs, only nice +19 kept 60 fps.

**Canvas 2D in headless Edge `--disable-gpu`.** Headless Edge 159 with `--disable-gpu` (Canvas 2D; `requestAnimationFrame` at 60 Hz). A harness
page drives the repository's `render-2d.js` with scene records like `stage.js` builds: 180
warm-up frames, then 300 measured. JS time is the render call. The renderer process's CPU comes
from per-process CPU deltas over the run. Two runs each; the second pair ran under heavier host
load.

| Scene | CSS size, dpr | Today's `render-2d.js`: fps; JS p50 / p99 (ms); renderer process (cores) | Variants tried |
| --- | --- | --- | --- |
| mosaic, 1M cells, 2,000 updates per frame | 920 × 336, 1 | 60.3–60.4; 6.3–7.1 / 8.8–14.4; 0.40–0.49 | dirty 64 px blocks: 60.2–60.3 fps; 8.5–8.7 / 11.9–13.1 |
| | 920 × 336, 2 | 60.0–60.2; 11.9–12.0 / 15.5–20.1; 0.78–0.82 | dirty blocks: 53.0–60.0 fps |
| | 1920 × 1080, 1 | 30.2–30.3; 31.5–31.7 / 42.7–62.1; 1.00 | dirty blocks: 14.0–25.6 fps |
| develop24, fronts 2–39 % | 920 × 336, 1 | 59.2–60.1, then 33.4–51.3; 6.4–13.4 / 8.2–18.9; 1.00–1.03 | one `Path2D` per grey: 35.3–46.8 fps; disc sprites: 33.3–35.0 fps |
| | 920 × 336, 2 | 40.4–48.7, then 24.7–41.1; 6.4–13.8 / 12.0–19.3; 1.01–1.04 | `Path2D`: 24.2–27.7 fps; sprites: 27.1–34.6 fps |
| develop1, front near 0 % | 920 × 336, 1 | 37.9–50.3; 8.1–11.8 / 10.8–16.1; 1.00–1.05 | sprites: 29.4–51.4 fps |
| | 920 × 336, 2 | 39.2–40.2; 7.5–7.7 / 12.6–13.1; 1.05–1.06 | sprites: 26.1–26.8 fps |
| | 1920 × 1080, 1 | 21.7–24.3; 13.9–15.5 / 19.1–19.9; 1.02–1.03 | sprites: 14.9–20.3 fps |

Where JS time is low but the rate misses (develop), the renderer process is at a full core
rasterising the dots. At the same 1840 × 672 physical pixels, the desktop prototype draws
develop24 in 8.7 ms and develop1 in 5.4 ms on one thread, at 60 fps (Table A). The browser's
Canvas 2D path is the slower one, which answers the owner's question: a CPU renderer that
writes pixels directly beats per-dot vector drawing. §7 item 4 takes that route for the web.

**What holds 60 fps where.** Worst state while compressing, with N = B files developing. Frame
= thread CPU p99 plus present p99. Single-thread ratios to the reference 5950X are *estimates*
from published benchmarks, listed under Sources:

- AMD EPYC 7763 (the usual GitHub runner CPU): 0.72× by PassMark.
- Intel i5-4200U (a 2013 Haswell U laptop): 0.37× by PassMark, 0.34× by Geekbench 6.
- Raspberry Pi 5: 0.34–0.35× by Geekbench 6.

| Machine | S (default window, up to 2x) | M (1080p maximized at 1x) | L (4K, or 1080p at 2x) |
| --- | --- | --- | --- |
| Reference: Ryzen 9 5950X class, B = 31 (measured) | every state at 60 fps. The reserve alone carries develop with up to 3 tiles, the mosaic, the compartment and hover; 1 helper carries live resize, a 24-tile develop and the loupe zoom at p99 | every state at 60 fps with at most 1 helper (2 for a 24-tile develop, *estimate*) | develop at 60 fps with 2–3 helpers. **Not met:** loupe zoom (43–50 fps) and live resize of a developing window (49 fps) with up to 4 threads; R1 item 7 is the planned fix (§12) |
| GitHub 4-vCPU runner, EPYC 7763, B = 3 (*estimate*: R4 × 1.39) | every state; the 3-tile develop is 10–14 ms plus present, so it may take 1 helper at p99 | every state with 1 helper | not a CI target |
| 2013 Haswell U, 2 cores and 4 threads, B = 3 (*estimate*: R4 × 2.7–2.9) | every state at the default 1x size on the reserve | everything except the full-window develop, loupe zoom and live resize, which need R1 item 7 and nearly all 4 threads (*estimate* 45–50 fps without it) | not met |
| Raspberry Pi 5, 4 cores, B = 3 (*estimate*: A4 × 2.9) | every state at the default 1x size on the reserve | as Haswell, with 4 real cores: the full-window develop at 13–16 ms with 3–4 threads (*estimate*) | not met |

## 2. Renderer ladder and selection

### 2.1 The ladder

| OS | Rung 1 | Rung 2 | Last rung (always works) | Never used to draw |
| --- | --- | --- | --- | --- |
| Windows 10/11 | Hardware D3D12 adapter (wgpu DX12) passing §2.2 | — | CPU renderer, GDI presenter | WARP (Microsoft Basic Render Driver); no D3D11 or GL backend |
| Linux (X11, Wayland) | Hardware Vulkan adapter passing §2.2 | Hardware GL adapter passing §2.2, instance created with the display handle | CPU renderer, `XPutImage`/MIT-SHM or `wl_shm` presenter | lavapipe, llvmpipe, softpipe, SwiftShader |
| macOS | Metal device passing §2.2 | — | CPU renderer, CALayer presenter | — (macOS has no software Metal adapter) |
| Web mirror | WebGPU hardware adapter | — | Canvas 2D | WebGPU fallback adapters, WebGL |

Within a rung adapters are ordered DiscreteGpu, IntegratedGpu, VirtualGpu, Other (wgpu's
`HighPerformance` order), and on Linux Vulkan before GL of the same type. The CPU renderer draws
the first pixels on every machine (UI_INTERNALS §2) and stays until a GPU is proven (§2.5).

Why the rungs are what they are:

- **Software GPUs are dropped**, not bounded. The CPU renderer draws the same idle frame for
  2.2–9.3 ms of one core against 86 ms (lavapipe on 1 thread), 177 ms (lavapipe default) and
  1.2–7.4 s (WARP); it holds 8.7 MB private against 42–120 MB; and it presents with no shader
  compile (FXC alone is 121–236 ms on WARP). There is nothing a software GPU draws that the CPU
  renderer cannot.
- **No D3D11 or GL backend on Windows.** wgpu 31 has no DX11 backend, and its GL backend needs
  GL 4.3-class storage buffers and compute for our pipelines, which Ivy Bridge and Sandy Bridge
  lack. VMware and VirtualBox Windows guests expose D3D11 and GL 4.3-class virtual GPUs; whether
  they expose D3D12 is unverified (§12). Those machines get the CPU renderer.
- **GL stays on Linux** because real Linux machines are GL-only (vmwgfx/SVGA3D and virgl guests at
  GL 4.3, older Radeons, Crostini without Venus). With the capability checks and the present
  proof below, a GL adapter that cannot draw or present costs a background attempt and lands on
  the CPU renderer, never on an exit.

### 2.2 Eligible GPU adapter

An adapter is eligible only if all of these hold, checked on the GPU thread:

1. Not software: `device_type != Cpu`, and as a backstop the name does not contain `llvmpipe`,
   `softpipe`, `SwiftShader` or `Basic Render Driver` (case-insensitive), and on DX12 the DXGI
   adapter does not carry `DXGI_ADAPTER_FLAG_SOFTWARE`.
2. It can present to this window: `adapter.is_surface_supported(&surface)` is true with at least
   one surface format. The surface is created on the UI thread, only once the GPU thread has a
   candidate that passed checks 1 and 3–6 (one `AppEvent` round trip), and is moved to the GPU
   thread (`wgpu::Surface` is `Send`): wgpu 31 builds the Metal layer through
   `raw-window-metal` 1.1.0 `Layer::from_ns_view`, which panics off the main thread, and a
   machine with no candidate never gets a Metal layer over its CPU layer. The child probe
   (§2.3a) has no window and leaves this check to the app.
3. Its downlevel flags contain `VERTEX_STORAGE` and `COMPUTE_SHADERS`, and `request_device` with
   the limits `from_adapter` asks for succeeds.
4. `Renderer::new` (core pipeline) runs inside `push_error_scope(Validation)` and
   `push_error_scope(OutOfMemory)` with no error popped.
5. It is not in the machine record's `bad` list (§2.6) for the same driver version.
6. The child probe passed it for the current fingerprint (§2.3a), or the record's `last_ok` names
   it for that fingerprint.

Today's single `request_adapter(HighPerformance, compatible_surface: None)` is replaced by
`enumerate_adapters` with these filters. On Linux the instance is created with winit's
`OwnedDisplayHandle` (`InstanceDescriptor::with_display_handle`) so GL can present.

### 2.3 Selection sequence

1. `main` reads `LIGHTER_RENDERER` (§2.7). The window is created and the CPU renderer paints the
   first frame inside `ShowWindow`, exactly as today.
2. After the first frame the `lighter-gpu-init` thread starts (as today) and runs the **preflight**
   (§2.4). If the preflight finds no hardware candidate, or the machine record says this
   fingerprint has no eligible adapter, the thread ends: no wgpu instance is created and the
   window stays on the CPU renderer for the session.
3. Otherwise, when the record has no `last_ok` for this fingerprint (first start, a driver, GPU
   or OS change, or a failure since), it runs the child probe (§2.3a) and keeps only the
   adapters the probe passed; with none it records `no_eligible` and ends as in step 2. Then it
   writes the `attempt` marker (§2.6), enumerates, filters by §2.2 in rung order, creates the
   device and the core pipeline for the first eligible adapter, and sends `GpuReady`. An
   adapter that fails a check is logged with the reason and the next one is tried.
4. The UI thread takes over as today (surface configured, window shape confirmed, GPU draws at
   the last CPU frame's time) but **keeps the CPU renderer and its presenter** until the GPU is
   proven (§2.5). The glyph atlas is no longer handed over: one CPU-side atlas is the source for
   both renderers (§4.8).
5. Proven: the CPU presenter is hidden or released, the framebuffer is dropped, `attempt` is
   cleared and the adapter fingerprint is stored as `last_ok`.
6. Not proven, or any init error: the CPU renderer simply continues, the GPU objects are dropped
   on the GPU thread, the failure is counted (§2.6) and logged at `warn`. Nothing is shown to the
   user (DESIGN §7: no chrome for system state; the CPU renderer looks the same).

### 2.3a Child probe: first contact with a driver

The first time Lighter meets a driver it does so in a child process, as Firefox does with its
`glxtest` process (a bad driver can crash just creating a context).

- **When:** the record has no `last_ok` for the current fingerprint (§2.6). Later starts with
  the same fingerprint go straight to the in-process path, so the common start pays nothing.
- **What:** the GPU thread runs the app's own executable as `lighter-app --gpu-probe` with no
  window, no event loop and no core (on Linux it opens its own display connection so the GL
  instance gets a display handle, as the app's does). The probe creates the instance with the
  app's backends, enumerates, applies §2.2 checks 1, 3 and 4 in rung order and, for each adapter
  that passes, draws a fixed canary scene offscreen (rects, a hairline, glyphs of the bundled
  font, a circle, a shadow, a patch of the dot field; 256 × 96 px), reads it back and compares
  it with the CPU renderer's frame of the same scene. More than 4 levels on any channel (twice
  the §5.2 bound: the canary is for broken drivers, not rounding) rejects the adapter. It
  writes one JSON line per adapter to stdout, the adapter's identity first, before it opens
  the device.
- **Bounds:** 10 s wall for the whole probe, then the child is killed and reaped. A crash, a
  timeout or a canary mismatch puts the adapter the last line named into `bad` at once (§2.6):
  the probe cannot have hurt the user, so there is no second try for that driver.
- **Cost:** one process start plus one device and core pipeline per candidate, off the UI thread,
  once per fingerprint (*estimate* 0.5–1.5 CPU-s; device and pipelines took 0.66 s wall on the
  RTX 3090 in §1.7). The app's memory is untouched. The in-process init that follows a good
  probe adds the usual 0.4–0.6 s before the GPU takes over, which the CPU renderer covers.
- **What it does not cover:** presenting (no window in the child), so §2.2 check 2 and the
  2-present proof (§2.5) stay in the app, and a driver that passes the probe but crashes later
  in the app is caught by the `attempt` marker as before.

### 2.4 Preflight (cheap, no driver load)

| OS | Hardware candidate exists when | Fingerprint for the record |
| --- | --- | --- |
| Windows | `CreateDXGIFactory1` + `EnumAdapters1` lists an adapter without `DXGI_ADAPTER_FLAG_SOFTWARE`, not VendorId 0x1414 / DeviceId 0x8C, for which `D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, IID_ID3D12Device, NULL)` succeeds (with a null device pointer it only reports whether creation would succeed) | per adapter: VendorId, DeviceId, SubSysId, UMD driver version (`CheckInterfaceSupport(IDXGIDevice)`), plus the OS build |
| Linux | `/dev/dri/renderD*`, `/dev/nvidiactl` or `/dev/dxg` exists | DRM `vendor:device` of each render node, kernel release, names, sizes and mtimes of the Vulkan ICD manifests in the standard directories |
| macOS | always (Metal enumeration is cheap) | OS build (`kern.osversion`) |

The preflight decides only whether to try; the probe and §2.2 decide what draws. Measured on
Windows (§1.7, fresh process): the DXGI part 13–17 ms and +0.6 MB private; the D3D12 query loads
the vendor's driver (180–230 ms and +29 MB on the RTX 3090), which the GPU path then reuses. On
a GPU without D3D12 (Haswell since Intel removed it, Ivy Bridge and older, and, if they lack
it as expected, the SVGA adapters of VMware and VirtualBox guests and the indirect-display
adapters of remote sessions, §12) the query fails before wgpu or WARP is loaded, so those
machines never reach the probe. On a machine whose only
adapter is the Basic Render Driver it saves the 430–480 ms DX12 enumeration and keeps WARP's
DLLs out of the process. Linux and macOS are a directory listing and a `sysctl` (*estimate*:
under 1 ms, not measured).

On Linux machines where a GPU exists and lavapipe is also installed, the Vulkan loader loads
lavapipe's ICD (and LLVM) at instance creation. W2 measures the resident cost; if the instance
keeps more than 5 MB of it, `main` sets `VK_LOADER_DRIVERS_DISABLE=*lvp_icd*` before any thread
starts, unless the user already set a `VK_LOADER_DRIVERS_*` variable or `LIGHTER_RENDERER=
gpu-software` (Vulkan loader built against headers 1.3.234 or later; older loaders ignore it).

### 2.5 Timeouts and proofs

| Situation | Rule |
| --- | --- |
| GPU init duration | No deadline in the app. The CPU renderer is already drawing, so a slow init (cold disk: 934 ms first GPU frame on lavapipe) costs nothing visible. A hang never returns `GpuReady`; the `attempt` marker records it (§2.6). The child probe has 10 s (§2.3a). |
| GPU proven | Two successful presents of the GPU surface within 1 s of the takeover's first acquire, with the window visible. Then the CPU presenter is released (today's "second GPU present" rule, now with a deadline). |
| Not proven in 1 s | Revert to the CPU renderer (its presenter was never released), drop the GPU objects, count one failure. |
| Acquire Outdated or Lost | Reconfigure once; a second Lost in a row is a device failure. |
| Acquire Timeout while visible | Retry every 100 ms (`SURFACE_RETRY`) as today; 10 in a row (1 s) is a device failure. |
| Acquire Occluded | Draw nothing, count nothing; re-check when the window becomes visible. |
| Validation or out-of-memory error from any GPU call after takeover | Device failure. |
| Device failure or device lost | Switch to the CPU renderer at once (§3) and retry the GPU after 2 s, 10 s and 60 s. |
| 3 device failures in one run | Record the adapter as bad (§2.6); no further GPU attempts this run unless the adapter set changes (§3.2). |

### 2.6 Remembered per machine

One small file, `renderer.json`, next to the window-state file in `platform::window_state_path()`'s
directory (machine-local: `%LOCALAPPDATA%\Lighter`, `~/Library/Application Support/Lighter`,
`$XDG_STATE_HOME/lighter`). It is written only by the GPU thread, atomically (temp file + rename),
and never read or written on the UI thread.

```json
{
  "version": 1,
  "fingerprint": "<preflight fingerprint, §2.4>",
  "no_eligible": false,
  "bad": [
    { "backend": "dx12", "vendor": 4318, "device": 8708, "driver": "32.0.16.1088",
      "reason": "device lost 3 times", "at": "2026-12-12T10:00:00Z" }
  ],
  "attempt": { "pid": 1234, "started": "2026-12-12T10:00:00Z",
               "adapter": { "backend": "dx12", "vendor": 4318, "device": 8708, "driver": "32.0.16.1088" } },
  "failed_runs": 0,
  "last_ok": { "backend": "dx12", "vendor": 4318, "device": 8708, "driver": "32.0.16.1088" }
}
```

- `attempt` is written before device creation and cleared when the GPU is proven or fails
  cleanly. Found at startup with a pid that is no longer running, it means the previous run died
  or hung during GPU bring-up: `failed_runs` += 1 for that adapter.
- `failed_runs` ≥ 2 for the same adapter, or 3 device failures in one run, adds the adapter to
  `bad`, and so does one crash, timeout or canary mismatch in the child probe (§2.3a). A bad
  adapter is skipped; other adapters stay eligible (a laptop with a broken discrete driver
  still uses its integrated GPU).
- `last_ok` is written only for the current fingerprint; with it the next start skips the child
  probe. A device failure or a failed proof clears it, so the next start probes again.
- `no_eligible` is set when the preflight found a candidate but the probe or §2.2 rejected every
  adapter (a GL-only Mali board, a GL 3.3 VM, a VirtualBox guest whose only Vulkan and GL
  drivers are lavapipe and llvmpipe). With the same fingerprint the next start skips
  enumeration.
- Any fingerprint change (driver update, new GPU, OS update) clears `no_eligible`, `failed_runs`
  and every `bad` entry whose driver no longer matches. A successful run with
  `LIGHTER_RENDERER=gpu` clears the whole record.
- Nothing else is remembered. The renderer is decided afresh on every start.

### 2.7 Overrides and settings

| `LIGHTER_RENDERER` | App | Test harness (`tests/common`) |
| --- | --- | --- |
| unset or `auto` | §2.3 | hardware adapter if present, else a software adapter, else the GPU-dependent tests print `SKIPPED: no adapter` |
| `cpu` | no GPU thread | GPU-dependent tests are not run and say so; CPU tests run |
| `gpu` | ignore the preflight, the child probe and the record; hardware adapters only; on failure the CPU renderer continues and the log says why | a hardware adapter is required: no adapter is a test failure |
| `gpu-software` | allow `DeviceType::Cpu` adapters (`force_fallback_adapter: true`); for support comparisons only | a software adapter (WARP, lavapipe, llvmpipe) is required: the CI oracle |

`LIGHTER_RENDERER` replaces the scratch-only `LIGHTER_FORCE_CPU` and `LIGHTER_FORCE_FALLBACK`.
`WGPU_BACKEND` (read by wgpu's `from_env`) chooses Vulkan or GL in the harness's Linux legs.

**No user setting.** The automatic choice is correct on every machine class in §9.4: a machine
without an eligible GPU cannot be helped by a "use GPU" switch, and "use CPU" only costs more CPU
on a machine whose GPU works. The CPU renderer looks the same at rest, so there is nothing for a
user to compare or decide. Support asks for `lighter-app --self-test` (§9.1).

## 3. Runtime switching

### 3.1 States

```
          first pixels                     GpuReady + takeover            2 presents in 1 s
  ──► Cpu ───────────────► Cpu + GpuStarting ─────────────► GpuProving ───────────────────► Gpu
       ▲                         │ init error / no eligible      │ not proven in 1 s          │
       │                         ▼                               ▼                            │
       └──────────────────── Cpu (retry schedule or none) ◄──────┴──── device failure ────────┘
```

The `Ui`, its scene, springs, cells, previews, text and every piece of interaction state live
outside the renderer and do not change on a switch. Codec jobs run in the core and are never
touched by a switch.

### 3.2 Triggers

| Trigger | Detected by | Action |
| --- | --- | --- |
| Device lost (TDR, driver update or crash, adapter removed) | wgpu device-lost callback (today's `lost` flag); on DX12 additionally a wait thread on a D3D12 fence event set with `SetEventOnCompletion(UINT64_MAX)`, which Windows signals on removal, so a loss while idle (0 frames, no polling) still wakes the loop | GPU → CPU; retry 2 s, 10 s, 60 s |
| Surface failures, validation, out-of-memory | §2.5 | GPU → CPU; retry |
| Adapter set changed (driver installed, eGPU plugged or unplugged, Basic Display Adapter replaced) | Windows: `IDXGIFactory7::RegisterAdaptersChangedEvent`. Linux and macOS: not observed; the next start or the device-lost path handles it | Re-run the preflight on the GPU thread. On CPU with a new candidate: CPU → GPU. On GPU whose adapter vanished: GPU → CPU, then select again. A new set also allows retries after "3 failures" |
| Remote session connect or disconnect, console connect | `WTSRegisterSessionNotification` + `WM_WTSSESSION_CHANGE` (`WTS_REMOTE_CONNECT`, `WTS_REMOTE_DISCONNECT`, `WTS_CONSOLE_CONNECT`) | Same as adapter set changed. Windows 11 client hosts keep the hardware GPU in RDP (user report); RDSH, Citrix and AVD multi-session hosts give sessions the Basic Render Driver unless a policy enables hardware. While disconnected the window is not visible and nothing draws |
| Startup takeover | `GpuReady` | CPU → GPU (§2.3) |

`recover_device` no longer runs on the UI thread: every GPU (re)creation goes through the
`lighter-gpu-init` thread and `GpuReady`.

### 3.3 GPU → CPU without a visible jump

1. Freeze the scene time at the time of the last presented GPU frame (today's `handover_time`,
   used in reverse).
2. Draw a full CPU frame of the current scene at that time, split over helpers by the rule of
   §4.6. Mosaic squares are fully re-reduced from the cell mirror; glyphs are read from
   the CPU-side atlas; preview residency is reset (`reset_preview_residency`, as
   `recover_device` does today), so the frame's build re-uploads the visible previews from
   `PreviewStore` into the CPU preview atlas (§4.4). Nothing is decoded again.
3. Put it on screen above the swapchain content:
   - **Windows:** a child HWND covering the client area (created on first need, `WS_CHILD`,
     disabled, `WM_NCHITTEST` → `HTTRANSPARENT` so mouse, touch and pen go to the parent and its
     non-client hook, no accessibility node). Paint it, show it with `SW_SHOWNA`. Measured: a
     child HWND shows over old flip-model swapchain content, GDI on the parent does not (§1.5 f).
   - **macOS:** in one `CATransaction` with actions disabled, set the CPU layer's contents and hide
     the `CAMetalLayer`.
   - **Wayland:** drop the wgpu surface, then attach the CPU `wl_shm` buffer, damage and commit in
     the same loop turn. The compositor keeps showing the last committed buffer until that commit.
   - **X11:** drop the wgpu surface, then `XPutImage` the full frame in the same loop turn. If W3's
     test shows the old content can survive (Present flips), use a child window as on Windows.
4. Drop the surface, renderer and device on the GPU thread (never block the UI thread on driver
   teardown).
5. Release the time freeze. Springs are closed-form (motion.rs: exact for any frame time), so the
   next frame is at the right positions; the only time-driven pixel at rest, the field's 7 s
   breathing, moves by at most the interval since the last GPU frame.

A TDR itself can blank or flash the screen at the OS level; Lighter's content does not change
across the switch.

### 3.4 CPU → GPU

As the startup takeover: the GPU draws at the last CPU frame's time into its new surface (hidden
behind the Windows child HWND or the macOS CPU layer, or attached on Wayland and X11 with content
equal within the parity bound), and after two GPU presents the child is hidden (Windows), the CPU
layer hidden (macOS) or the shm buffers destroyed after release (Wayland). The framebuffer is then
dropped.

### 3.5 What survives a switch

| State | Where it lives | On switch |
| --- | --- | --- |
| Layout, springs, selection, compartment, loupe position, notices, a11y tree | `Ui` | untouched |
| Jobs, cells, savings | core + `CellMirror` | untouched; GPU re-uploads the cell buffer, CPU re-reduces all squares once |
| Glyphs | one CPU-side R8 atlas (1 MiB) in `TextSystem` | GPU uploads used rows on (re)creation; CPU reads it directly |
| Previews | `PreviewStore` luma levels | residency reset; the next build uploads the visible ones into the new renderer's atlas (GPU texture or CPU R8 buffer) |
| Held drops and command-line paths | `Ui` | delivered immediately on every renderer; the "hold until GPU" path is removed because the CPU renderer draws every state |

## 4. The CPU renderer

### 4.1 Structure

`crates/lighter-ui/src/raster.rs` becomes `crates/lighter-ui/src/raster/`:

| File | Content |
| --- | --- |
| `mod.rs` | `CpuRenderer`: `draw(&Scene, &Damage) -> &[PxRect]`, frame ownership, band scheduling |
| `prims.rs` | RECT, CIRCLE, LINE, GLYPH, SHADOW, GEAR, DOT_GRID, FIELD (today's code, plus region clipping) |
| `media.rs` | IMAGE, DEVELOP, loupe resample, tap tables |
| `mosaic.rs` | square reduce over the permutation, square fill, dirty-page tracking |
| `damage.rs` | scene diff per layer, time-driven damage, 32 px tile grid, rectangle merge |
| `pool.rs` | the helper threads, the frame-cost predictor and the split rule (§4.6) |
| `color.rs` | `hash`, `vnoise`, `erf_approx`, `grade`, sRGB-encoded premultiplied blending, shared tables |

The frame is premultiplied BGRA8 (`0xAARRGGBB` little-endian), blended in sRGB-encoded space like
the GPU path (UI_INTERNALS §4), drawn in the scene's layer order: Surface, mosaic squares, Content,
Overlay, Compartment, Loupe, Chrome. Every primitive is evaluated with the same formula as
`prim.wgsl`/`mosaic.wgsl` at the pixel centre, with the top-left rule on a 1/256 grid. Each draw
call takes a clip rectangle, so any damage rectangle can be redrawn alone.

### 4.2 Primitives

| Kind | Algorithm | Notes |
| --- | --- | --- |
| RECT | rounded-rect SDF coverage on edge rows and columns; interior rows filled without per-pixel coverage | exists; hairlines are rects |
| CIRCLE, GEAR | SDF over the bounding box | small areas |
| LINE | capsule SDF over the segment's bounding box | |
| GLYPH | R8 atlas lookup; integer texel load where the quad is pixel-aligned (baselines and positions are snapped, DESIGN §10.8), bilinear otherwise | the shader's `K_GLYPH` changes the same way (WARP: 301 → 145 ms per idle frame), so both stay exact |
| SHADOW | separable: the erf box blur is a product of an x profile and a y profile, tabulated once per primitive; exact per-pixel evaluation only inside the rounded corners | |
| FIELD, DOT_GRID | per dot: noise, mask, breathing and lens once per dot, then only the pixels its disc covers | exists (2.6 ms at 1840 × 672 in UI_INTERNALS §2) |
| IMAGE | a per-tile cache of the graded image at the tile's size, filled once and then copied. The fill is separable: the two bilinear pairs per axis fold into one 4-tap window with 1/256 weights, a horizontal pass into a 4-row ring, then a vertical pass, then `grade(l, veil, curve, pulse)`. Rows are filled lazily: a developing tile fills only the rows its front has uncovered (front + 2p down), in 64-row tasks | §1.8: live resize of a developing window at 1840 × 672 went from 14.65 to 8.63 ms per frame with the 4-tap ring |
| DEVELOP | per lattice cell (like FIELD): luma, radius `mix(sqrt(lum)·0.48p, 0.75p, below)`, aura, `k` and drift once per cell, in a cell table built in 16-row tasks. The grey dots above the front are splatted per cell: each cell writes `max(coverage · k)` into the pixels of its disc's bounding box, which equals the shader's max over the 2 × 2 neighbour cells. Only the resolve band (front to front + 7p) runs the general per-pixel formula, blended with the IMAGE cache | §1.8: within 1 level of a per-pixel reference of `develop_color` (p99 1, max 1). A per-pixel kernel over 16-pixel runs, even with AVX2, was 1.6–2.5× slower than the splat |
| Mosaic squares | see §4.3 | |
| Loupe | separable resample (mip level, then the 2 × 2 box of bilinear taps), each side cached as its own buffer while the loupe is open; a divider move is a copy. While a zoom or pan gesture moves: nearest texel above 2× magnification, otherwise one bilinear tap from the mip level (§5.2) | measured 5–8× faster than per pixel; §1.8 measures the gesture filter |

### 4.3 Mosaic

- A CPU array of square colours (4 bytes per square; 0.23 MB at 57.6k squares, *calculated*) is
  the CPU twin of the compute pass in `mosaic.wgsl`: per square, the reduce over its k files
  through the permutation, then the colour rule of `vs_square` (queued `#111112`, frontier
  `#FAFAFA`, done tint with the cell's hash and savings, error with the diagonal when the cell is
  at least 6 s, plus the decay pulse).
- Each frame takes `CellMirror::take_dirty_ranges()`, maps the dirty pages to squares, re-reduces
  only those, and damages their rectangles. Squares with a non-zero decay are damaged until it
  reaches 0. The frontier squares (at most B, one per running job) shimmer and are damaged every
  frame.
- A permutation or geometry change (resize, group change) marks every square dirty.
- Measured: 0.82 / 2.06 ms p50 / p99 at 1840 × 672 with 2,000 updates per frame, bit-identical
  to a full redraw. §1.8, with shimmer and paced at 60 Hz: 0.5 / 1.1 ms at 1840 × 672 and
  1.0–1.4 / 1.6–2.0 ms at 3840 × 2160; with the 2,000 updates scattered over the whole mosaic
  2.4 / 4.0 and 3.5 / 6.4 ms.

### 4.4 Previews and preview levels

The CPU renderer keeps its own R8 preview atlas, filled from the same `take_preview_uploads()`
stream the GPU gets, at the size `preview_atlas_size()` reports, and samples it at the scene's
`uv_px` with the shader's taps. It is released when no preview is resident, as the GPU's is, so
it costs nothing at idle (4.19 MB at 2048², 16.8 MB at 4096² while previews exist,
*calculated*).

Sampling `PreviewStore`'s levels directly, with no atlas, is not implementable as the scene
stands: `IMAGE` prims carry atlas coordinates (`ImageParams::uv_px`, from `Resident::uv` in
`ui/tiles.rs`), not a file and level. It would need a scene change in `scene.rs` and
`ui/tiles.rs`, and the CPU would re-derive coordinates the GPU gets from the atlas, a parity risk
for a saving that exists only while previews are on screen. Preview sizing, the session's long
edge and the "no decode for tiles" rule do not change.

### 4.5 Damage tracking

1. **Scene diff.** Prims are compared per layer with the previous frame's prims (128-byte
   records, hashed). A changed, added or removed prim damages the union of its old and new
   bounding boxes, grown by 1 px for anti-aliasing and by the blur extent for SHADOW.
2. **Time-driven prims** damage their bounds every frame they animate: FIELD while breathing or
   the lens moves, the rows of a DEVELOP above its front + 7p (drift and the resolve band; the
   rows below are the static IMAGE cache), mosaic frontier and decay squares, fades and number
   rolls.
3. **Mosaic** damage comes from the dirty pages (§4.3).
4. Damage is collected on a grid of 32 px tiles and merged into at most 16 rectangles by row runs.
   If more than half of the frame is damaged, the whole frame is redrawn.
5. Each rectangle is cleared to `canvas_base` and every prim intersecting it is drawn clipped to
   it, in layer order. A size or scale change, a renderer switch and an expose without a
   framebuffer redraw the whole frame.
6. Only the damaged rectangles are presented (§4.9).

The rule that keeps this honest: **a damage-only frame is bit-identical to a full redraw**, tested
after every step of scripted sequences (§5.3).

### 4.6 Threading and the CPU budget: the reserve and borrowed helpers

ARCHITECTURE §4.6 gives the codecs B = max(1, cpus − 1) slots. The CPU that is left is the
UI's reserve. The CPU renderer's budget follows from that and from the owner's two rules: at
least 60 fps in every state, and compression does not pay. Nothing limits the frame rate.

| Condition | Where the frame runs | Rate | What it costs the codecs |
| --- | --- | --- | --- |
| Nothing time-driven is visible and no input or state change is pending (idle, hidden, minimized, occluded) | nothing | 0 frames | 0 |
| The predicted frame (update + build + draw + present, p99) fits the 12 ms split budget | the UI thread alone | the display's refresh rate if the frame fits its interval; otherwise one frame per frame time; never below 60 | 0 on two or more CPUs without SMT. On SMT machines, the codec on the reserve's sibling slows while the UI runs (§1.8). On one CPU, all of the UI's time |
| The prediction exceeds 12 ms and a codec job is running | the UI thread plus k helpers on row bands. k is the smallest count whose predicted split fits 12 ms, at most min(cpus − 1, 7) | at least 60 fps. Helpers are never used to go above 60 while codecs run | the helpers' CPU time, taken from codec threads for those frames only (§1.8, N7) |
| No codec job is running | the UI thread plus up to min(cpus − 1, 7) helpers, as needed to reach the display's refresh rate | display refresh | 0 |
| Startup before the first pixels | the UI thread alone | — | — |

- **The split budget.** 12 ms is 72 % of a 60 Hz interval. It leaves room for scheduling
  jitter and keeps each thread under MMCSS's 80 % share (below). The budget is the same at
  120 and 144 Hz: above 60 fps the reserve gives whatever rate it can, and helpers are not
  borrowed for it.
- **Prediction.** Each frame kind (develop, loupe, resize, mosaic, other) keeps a running p99
  of thread CPU per damaged megapixel over its last 30 frames, plus the measured present cost
  per megapixel. The frame's damage area times that rate is the prediction, so a frame picks
  its k before it starts. A frame that still ends late (over 16.7 ms) raises k for the next one
  at once. k falls by one only after 30 frames in a row that would have fit with k − 1. The
  first frame of a kind in a process is predicted from §1.8 Table A's rate for that kind,
  scaled by how this machine's frames of other kinds compare with Table A, so it starts with a
  k close to the right one.
- **Helpers.** A pool of min(cpus − 1, 7) threads, created on first need. Between frames they
  wait on a condition variable and never spin. They exit after 2 s unused. The frame is cut into
  interleaved 16-row bands; bands are disjoint, so the output is bit-identical for any thread
  count (tested). Cell tables and image-cache fills split the same way. Helpers run at the UI
  thread's priority, so they preempt codec threads; that preemption is the whole cost.
- **Why it is honest.** The cost is CPU time, counted per thread and reported (§1.8, N7). It is
  paid only while a frame cannot fit the reserve, which needs all of: the window visible, a
  large animated area (a full-window develop at a large size, a loupe zoom, a live resize), a
  CPU too slow for that area, and every CPU busy with codecs. If any CPU is idle (fewer jobs
  than slots, Eco mode's B/2, the end of a batch), the helpers run there and cost nothing. When
  the frame fits again, the helpers stop at once.
- **The develop worst case is bounded by B.** Only Active cells develop, and active jobs ≤ B. So
  with N files and B slots, B/N of the content area develops. The worst case is N = B: the whole
  window developing with every slot busy. `develop1`, `develop3`, `develop7` and `develop24` in
  §1.8 measure it for B = 1, 3, 7 and 24 or more.
- **Priority, Windows.** The UI thread and the helpers run ABOVE_NORMAL and register with MMCSS
  (`AvSetMmThreadCharacteristicsW(L"Games")`) while frames are pending. They revert with
  `AvRevertMmThreadCharacteristics` when the window goes idle, so an idle Lighter holds no MMCSS
  registration. ABOVE_NORMAL alone is not enough. Measured with 31 normal-priority codec stand-ins
  on 2 cores: wall p99 44–49 ms and 51–52 fps, with thread CPU p99 only 12–17 ms. That matches
  Windows' anti-starvation boost, which lifts long-ready normal threads to priority 15 for a
  quantum, above ABOVE_NORMAL. With MMCSS the same run holds 60 fps at wall p99 11–19 ms (§1.8).
  MMCSS lets a registered thread use at most 100 − SystemResponsiveness (by default 80 %) of a
  CPU before it drops the thread to a low priority, so the split budget stays under it.
- **Priority, Linux.** An unprivileged process cannot raise a thread above nice 0 (RLIMIT_NICE
  is 0 and CAP_SYS_NICE is needed), so the codec side lowers itself (`setpriority` on its own
  threads needs no privilege). The UI thread and the helpers stay at nice 0. Measured in WSL
  (§1.8): with exactly B codec threads, the UI keeps its CPU even at nice 0. With 31 codec
  threads on 2 cores, nice 0 gives 7.5–24 fps and nice +10 gives 50–59.5 fps; only nice +19
  holds 60. So codec threads, including a video encoder's own pool (ffmpeg `-threads` set to
  its slot share), stay within B, and they run at nice +19. On an idle machine nice changes
  nothing for the codecs; it only decides who yields when the CPU is contended. R3 measures
  RealtimeKit for the UI and helpers as a replacement (§12 item 13).
- **Priority, macOS.** The UI thread and the helpers use `QOS_CLASS_USER_INTERACTIVE`; codec
  workers use `QOS_CLASS_UTILITY` (*not measured*).
- **One CPU (B = 1).** The UI thread runs above the only codec thread on the only CPU, and no
  helper exists (cpus − 1 = 0). Every millisecond the UI draws is taken from the codec, and
  nothing hides that. 60 fps of 2–4 ms frames is 12–24 % of the CPU (*calculated*), and the
  codec loses that share of its throughput. Measured at 920 × 336 @1x (§1.8): a live mosaic
  takes 2.4–2.8 % of the CPU, and the codec's loss is within the ±1 % noise. A full-window
  develop (one file, the only case with B = 1) takes 14–16 %, and the codec loses 16–21 %. At
  @2x the mosaic takes 3.8 % (codec −2 %) and the develop 37 % (codec −36 %). At 1920 × 1080
  @1x the develop takes 39 % (codec −38 %). Hyper-V Manager gives a new VM one virtual
  processor unless the user changes it, so this is a real machine.
- **Frames are drawn only when something visible changes.** `needs_frame` on the CPU path is true
  while a time-driven prim is visible (§4.5 item 2) or input, a spring or a state change is
  pending. A running job alone does not ask for frames. While jobs run, a frame shows
  their drift and shimmer at full rate. A job whose tile and square are off-screen draws
  nothing. This replaces §1.5 j's "always draw while jobs are active" for the CPU path; the
  GPU path is unchanged.
- **Eco mode** (battery, B/2) leaves B/2 CPUs without a codec. The reserve and the split rule
  are unchanged, and helpers usually land on the idle CPUs at no codec cost.

### 4.7 Frame pacing

- **0 frames at idle** on both renderers: the same event-driven `needs_frame`/`next_wake`, the same
  rule that moving the window renders nothing.
- **Time-based motion:** springs and tweens are sampled at the frame's clock time (closed form), so
  frame timing never changes positions or speeds.
- **No cap and no quantisation.** A frame starts at the later of the previous start plus the
  refresh interval and the end of the previous frame. A frame never waits for a later vsync slot:
  a 9 ms frame on a 144 Hz display gives about 111 fps, not 72. Windows (GDI), X11 and macOS
  (CALayer) presents are not tied to vsync; the compositor shows each frame at its next
  composition. On Wayland a frame callback starts a frame while frames fit the interval. When
  the last frame took longer, the next one starts as soon as the previous commit is done (two
  `wl_shm` buffers), and the compositor latches the newest buffer at its next refresh.
- **The floor is held by the split rule (§4.6), not by lowering anything.** Resolution,
  colour, motion and the frame rate never drop below what the GPU path shows at 60 fps.
- **Resize on the CPU path:** frames are still drawn synchronously inside `Resized`, so the
  content and the window edge move together (DESIGN §10.8), at most one per refresh interval;
  sizes in between coalesce into the next. The split rule applies to resize frames like any
  other (a live resize of a developing window needs a helper at 1840 × 672, §1.8).
  `RESIZE_UNPACED` applies to the GPU path only (§1.5 k).
- **Present overlaps the next draw when it is large.** At 3840 × 2160 a full-frame GDI present is
  *estimated* at 7–8 ms (0.94 ns/px measured at 1920 × 1080, §1.8). When the predicted present
  exceeds 4 ms, frame N is presented from its own buffer by a helper while frame N + 1 is drawn
  into a second buffer. That buffer exists only while such frames run and is freed at the
  idle trim (§4.8).
- Hidden, minimized or occluded windows draw nothing (as today).

### 4.8 Memory (idle budget 25 MB)

| Item | Size | Rule |
| --- | --- | --- |
| Framebuffer | 4.95 MB at 1840 × 672, 8.29 MB at 1080p, 33.2 MB at 4K (*calculated*) | dropped at the 2 s idle trim where the OS presenter keeps the pixels (Windows DWM redirection surface, Wayland after `wl_buffer.release`, X11 with a compositor); kept on macOS (CALayer contents) and X11 without a compositor. Redrawn from the scene on the next frame or expose |
| Windows presenter copy | equal to the framebuffer today | removed: the presenter paints from the renderer's framebuffer (§1.5 l) |
| Wayland shm buffers | 2 while animating, 1 attached at rest | after `wl_buffer.release` the attached one is destroyed and unmapped: destroying a buffer after its release does not change the surface contents (Wayland protocol) |
| Glyph atlas | 1.05 MB | kept (shared by both renderers) |
| Mosaic square colours | 0.23 MB at 57.6k squares | kept while the mosaic exists |
| Preview atlas | 4.19 MB at 2048², 16.8 MB at 4096² (*calculated*) | only while a preview is resident (§4.4) |
| Loupe side buffers | 2 × loupe area × 4 B | only while the loupe is open |
| Helper threads | thread stacks | exit 2 s after last use (§4.6) |
| Second framebuffer for an overlapped present | equal to the framebuffer (33.2 MB at 4K) | only while presents predicted over 4 ms run (§4.7); freed at the idle trim |
| wgpu, drivers | 0 | not loaded when the preflight or the child probe rules the GPU out; an in-process attempt ending in rejection would keep 26 MB private (Windows) or 56–80 MB resident (Linux) for the session (§1.7) |

Measured on the CPU-only build: working set 24.3 MB before trim, 0.56 MB after, 4.0 MB after the
next frame; private 8.7 MB; Linux with no adapter 15.1 MB peak RSS. The budget is checked at the
default window up to 2x (§6); a maximized 4K window on macOS or on X11 without a compositor keeps
its 33 MB framebuffer by necessity, and the probe reports it separately.

### 4.9 Presenters

| OS | Before any swapchain presented on this window | After a GPU surface has presented | Dirty rectangles | Pacing |
| --- | --- | --- | --- | --- |
| Windows | parent HWND, painted on `WM_ERASEBKGND` and through `GetDC` (today) | child HWND (§3.3) | `SetDIBitsToDevice` per rectangle, 1:1 | interval timer |
| macOS | CALayer sublayer, `CGImage` tagged sRGB, premultiplied-first (today) | same layer, Metal layer hidden | whole image per present (*estimate* ≈ 0.5 ms at 1840 × 672). Every Mac draws at 2x, so a maximized window on a 5K display is a 59 MB frame (*calculated*): R3 measures the present cost and the footprint there, and switches to two IOSurfaces as layer contents (damage written into the back one, as Firefox's macOS layers do; undocumented by Apple but widely used) if a present exceeds 2 ms or the footprint exceeds 1.5 × the framebuffer | interval timer |
| X11 | `XPutImage` ZPixmap; `XShmPutImage` when MIT-SHM is present on a local connection | same (verified in W3) or a child window | one request per rectangle, split under the maximum request size | interval timer |
| Wayland | `wl_shm` ARGB8888 premultiplied on winit's surface | same | `wl_surface.damage_buffer` per rectangle | `wl_surface.frame` |

Dirty-rectangle presents also cut Remote Desktop and xrdp traffic, which carry GDI and X11 updates
as bitmaps.

### 4.10 Window shape

| OS | CPU renderer | GPU renderer |
| --- | --- | --- |
| Windows | opaque frame; DWM rounds the corners and draws the 1 px border (unchanged) | same |
| macOS | premultiplied frame with the 10 px corners cut and the rim drawn (`window_mask`), non-opaque window | same (Shader shape) |
| Wayland | premultiplied ARGB, Shader shape | Shader shape when the surface offers premultiplied alpha |
| X11 | Shader shape only when the window has a 32-bit ARGB visual and a compositing manager owns `_NET_WM_CM_S<screen>`; otherwise Os shape (square corners, rim drawn by Lighter) | the same rule (today's GPU rule only looks at the surface's alpha modes, which can give black corners without a compositor) |

`Ui::set_window_shape` is called with the presenter's answer before the first frame on the CPU
path and again on every switch; a switch never changes the shape on the same session and display.

### 4.11 HiDPI

The CPU renderer draws in physical pixels from the same snapped layout (DESIGN §10.8: integer px,
hairline `max(1, floor(s + 0.25))`, dots `round(12·s)`), and presenters blit 1:1. macOS sets the
layer's `contentsScale` to the backing scale factor. On Wayland the buffer is the physical size,
with `wl_surface.set_buffer_scale` for integer scales and `wp_viewporter` with
`wp_fractional_scale_v1` for fractional ones (as winit configures the window). A scale change is
one full redraw; glyphs re-rasterise lazily; previews are resampled from their levels.

## 5. Visual parity

### 5.1 Prerequisite: one hash

Every call site of `hash21` passes a lattice point. It becomes, in `prim.wgsl`, the CPU renderer
and the web shaders (`field.wgsl`, `tiles.wgsl` `hash2`) and their Canvas 2D twins:

```wgsl
fn hash21(p: vec2<f32>) -> f32 {
    let i = vec2<i32>(p);
    var h = (bitcast<u32>(i.x) * 0x8da6b343u) ^ (bitcast<u32>(i.y) * 0xd8163841u);
    h = (h ^ (h >> 16u)) * 0x7feb352du;
    h = (h ^ (h >> 15u)) * 0x846ca68bu;
    h = h ^ (h >> 16u);
    return f32(h >> 8u) * (1.0 / 16777216.0);
}
```

The CPU copy uses `u32::wrapping_mul`, and the Canvas 2D copy `Math.imul` with `>>> 0` for every
product and shift (a plain JavaScript `*` rounds products above 2^53 and loses the low bits).
Every call site passes an integral lattice point (after `floor`), so the conversion to `i32` is
exact. The hash is then bit-identical on CPU, GPU and web, and any remaining difference comes
from the float math that uses it.

It changes the random pattern of the field and the develop halftone for every user (same
statistics, different dots); §12 asks the owner to accept that.

### 5.2 What must be identical and what may differ

**Identical** (the same `Scene`, so geometry is bit-identical; pixels within the bound below, at
rest and for any frame at the same scene time): layout, tokens and colours, text, hairlines, dots,
the field and its lens, previews and grading, the mosaic, the compartment, the loupe at rest,
shadows, window shape and rim, every state of DESIGN §3 and every size of the §10.13 matrix.

Bound: max 2 levels per channel on every pixel, except in scenes with a developing tile, where
max 2 holds on at least 99.99 % of pixels and no pixel differs by more than 16 (sub-pixel dot
edges; measured max 15 on 2 pixels).

**May differ, CPU renderer only, never at rest:**

| What | When | How |
| --- | --- | --- |
| Frame rate | a frame that does not fit the display's refresh interval (large windows, slow CPUs) | the display's refresh rate while frames fit; otherwise one frame per frame time, never below 60 fps, with the helpers of §4.6 holding the floor. Positions and speeds are the same at any rate (closed-form motion). There is no cap, and the renderer never switches to the still forms |
| Loupe filter during a zoom or pan gesture | while the gesture moves | nearest texel above 2× magnification, otherwise one bilinear tap from the mip level; the full 2 × 2 box replaces it 150 ms after the gesture settles (§1.8 measures the gesture frames) |
| The first frame at a new size during a live resize | until that frame lands (at most one frame interval) | the new area shows `canvas_base` (the window's background brush on Windows) |

With the OS reduced-motion setting on, both renderers use the still forms, as the GPU path always
has: that is the user's choice. The CPU renderer never chooses them itself. Nothing about
resolution, colour, layout, text or motion degrades.

### 5.3 Parity tests

| Test | Asserts |
| --- | --- |
| `tests/cpu_parity.rs` (replaces `cpu_frame.rs`) | every `render_states` scenario (idle, drag-over, single tile, 24 tiles, 100 files, mosaic 1M, 7 groups, compartment, develop mid-progress, loupe, notices, reduced motion, hover, lens, mid-intro) at 920 × 336 @1x and @2x, 1920 × 1080 @1x, 3840 × 2160, compact, wide, text scale 1.5 and 2, both window shapes: CPU frame against the GPU offscreen frame at the same scene time, bound of §5.2. GPU reference: hardware, else the software oracle (§9.3) |
| `tests/raster_damage.rs` | scripted sequences (mosaic with 2,000 updates per frame and shimmer, develop 0→100 % with drift, hover sweep, lens path, compartment open and close, notice fade, loupe divider): after every frame the damage-only framebuffer equals a full redraw bit for bit |
| `tests/raster_threads.rs` | 1, 2, 4 and 8 threads give bit-identical frames for every parity scenario |
| `tests/switching.rs` | GPU→CPU and CPU→GPU at mid-animation scene times: the frame before and after the switch within the §5.2 bound; the scene and `Ui` state hash unchanged across the switch |
| `ui::tests::scene_is_renderer_independent` | `Ui::build` output (prims hash) is identical whatever the renderer, with jobs running or not |
| `shaders` (naga) | the integer hash compiles in `prim.wgsl` core and full, and in the web shaders |

## 6. Budgets on the no-GPU path

Budgets are release builds. "CI" means the GPU-less runners of §9.3 (4-vCPU Windows and Linux,
3-vCPU macOS), where shared hardware makes p99 noisy, so CI asserts the p99 values below and the
reference figures are tracked, not asserted.

| ID | Budget | Value | Basis (measured unless marked) | Asserted by |
| --- | --- | --- | --- | --- |
| N1 | First pixels | < 100 ms p95 on every path and OS | CPU-only p50 63.4 ms (60.3–65.7); review p50 71.5 ms (62.6–104.1, 1 of 10 runs over, host 36–78 % busy, §1.7); WARP machine 75.6 ms median; WSLg 45–50 ms warm. Tight under load on every machine, GPU or not: the CPU frame is always the first | `LIGHTER_UI_PROBE=startup`, 10 runs per CI leg |
| N2 | Idle frames | 0 in 1.5 s after settling, also after a finished session, on both renderers | 0 measured on CPU-only, WARP, lavapipe and GPU | `probe=idle` |
| N3 | Idle memory, default window ≤ 2x | working set / RSS < 25 MB 3 s after the last activity and after one hover frame; private < 16 MB | 0.56 MB after trim, 4.0 MB after a frame, 8.7 MB private; review 0.59 / 3.8–4.6 / 9.1 MB; Linux 15.1 MB peak. Holds only if no rejected adapter was opened in the app (§1.7, §2.3a); the probe asserts it on a machine whose only adapters are software | `probe=idle` |
| N4 | 60 fps floor, CPU renderer, every state | In every 1 s window with frames pending: at least 60 frames presented, and frame wall time (update + build + draw + present) p99 ≤ 16.7 ms. This covers every state of §1.8 and DESIGN §3, compressing or not, with full motion. It holds at every size class of §6.1 on the reference machine, and at S and M on the CI runner. No cap, no still forms | §1.8 Tables A and B; §6.1 | `perf` (offscreen, per size class, codec stand-ins on every other CPU) and `xtask ui nogpu` (the app with the reference corpus compressing) |
| N5 | Display refresh | When the frame's wall p99 fits the refresh interval, the delivered rate equals the refresh rate within 1 %. Example: 144 Hz at S for the mosaic, hover and compartment, with thread CPU p99 of 1.1–4.7 ms. A late frame never quantises the rate below one frame per frame time | §4.7; Table A | `probe=pacing` with the interval held at 6.94 ms and at 16.7 ms |
| N6 | The default window fits the reserve while compressing | At S, on the reference machine and the CI runner, these states run on the UI thread alone, with no helper started (k = 0): develop with up to 3 tiles, the mosaic with frontier or scattered updates, the compartment, hover, loupe drag and number rolls. Each fits the 12 ms split budget at p99, present included | S develop3 7.26 + 3.20 present = 10.5 ms; mosaic-scatter 3.99 ms plus strip presents; compartment 4.68 ms. Runner *estimate*: the 3-tile develop at 12–14 ms, so at p99 it may start 1 helper, which N7 then counts | `perf` (asserts k = 0) |
| N7 | Codec throughput | **Two or more CPUs:** with the window animating at S on the CPU renderer, compressing the reference corpus takes ≤ 3 % longer than with the window minimized (median of 5, 4-vCPU runner). Larger windows whose frames need helpers cost the helpers' CPU time; `xtask` reports that cost as a number, not as pass or fail. **One CPU** (`taskset -c 0`, B = 1): the codec loses the UI's share of the CPU, and `xtask` reports it. The leg asserts the UI's share at 920 × 336 @1x: at most 4 % with the mosaic live and at most 18 % with a full-window develop. It reports the codec's loss beside it | Table E. 4 cores at S: −1.6 to +3.8 % (noise). Runner shape, the 3-tile full-window develop at S: −2.8 to −3.6 %. With helpers: −5.5 to −7 % (4 cores, develop3 at M, 1 helper), −13 % (runner shape, same), −19 to −20 % (4 cores, develop3 at L1, 2 helpers). One CPU: +1 % (mosaic), −16 to −23 % (develop) | `xtask ui nogpu compress` |
| N8 | Mosaic, 1M cells, 2,000 updates per frame with shimmer | thread CPU p99 on one thread: ≤ 2 ms at S and M, ≤ 2.5 ms at L. With the updates scattered: ≤ 6 ms at S and M, ≤ 8 ms at L | Tables A and B: 1.05 / 1.08 / 1.25–1.97 ms; scattered 3.99 / 4.68 / 5.17–6.37 ms | `perf` |
| N9 | Full-window develop, N = B tiles (the worst case) | wall p99 ≤ 16.7 ms including present, using no more threads than §6.1 allows for the size | Table B | `perf` |
| N10 | One full frame: a renderer switch, a scale change, the first frame at a new size | ≤ 16.7 ms wall with up to min(cpus − 1, 7) helpers, any scene, at S and M on the reference machine and the runner. At L this is the R1 target; 4 threads measured 17.4 / 21.4 ms p50 / p99 for a 24-tile develop (*not met*), and 8 threads are *estimated* to meet it | develop3 L1 with 3 threads 10.9 / 16.6 ms; develop24 L1 with 4 threads 17.4 / 21.4 ms | `perf` |
| N11 | Switch | GPU→CPU: the CPU frame is on screen within 2 refresh intervals plus one N10 frame after the loss is seen; no intermediate frame other than the last scene | design | `switching` + `probe=switch` |
| N12 | Present | full-frame present p50 ≤ 2 ms and p99 ≤ 3.5 ms at S and M; dirty-rectangle presents proportional to their area. At L, overlapped with the next draw (§4.7) | `SetDIBitsToDevice` 1.67 / 3.20 ms at 1840 × 672 and 1.94 / 3.42 ms at 1920 × 1080 (Table D); the earlier 0.39–0.42 ms was 920 × 336 @1x | `perf` |
| N13 | Web, no WebGPU | 0 idle frames. While jobs run, on Canvas 2D: at least 60 fps with no cap at the default card at dpr 1 and 2 and at 1920 × 1080 dpr 1; JS p99 ≤ 12 ms; the renderer process below 1 core | §1.8: today 22–50 fps for a full-window develop and 30 fps for the 1080p mosaic, with the renderer process at 1.0 core. §7 item 4 is the fix (*estimate*) | web probe |

### 6.1 Frame budgets per size class

The frame-time limit is the same in every cell: wall p99 ≤ 16.7 ms, present included (N4). The
cells say how many threads the reference machine needs to meet it, and so what it costs the
codecs (§4.6). Sizes are physical pixels: S ≤ 1.3 Mpx (the default window up to 2x), M ≤ 2.1 Mpx
(1080p at 1x), L ≤ 8.3 Mpx (4K, or 1080p at 2x). Larger frames (5K and 6K Macs, which have
Metal) are not measured. Measured values (§1.8) are in brackets: thread CPU p99, plus present
where it is full-frame.

| State, worst case while compressing | S | M | L |
| --- | --- | --- | --- |
| Hover, springs, number rolls, loupe drag, idle field and lens | reserve, ≤ 8 ms (4.1–6.9) | reserve, ≤ 11 ms (7.3–10.7) | reserve at 1x (4.2). At 2x the field needs helpers (12.9 + present *estimated* at 7–8); the field shows only with no job, so they cost nothing |
| Compartment open and close | reserve, ≤ 8 ms (4.7) | reserve, ≤ 10 ms (6.2) | helpers, since the tiles reflow (17.6 at L2 and 48.0 at L1 on one thread) |
| Mosaic, frontier and scattered updates | reserve, N8 | reserve, N8 | reserve, N8 |
| Develop, full window, up to 3 tiles (B ≤ 3) | reserve, ≤ 12 ms (7.3 + 3.2) | reserve or 1 helper (13.4 + 3.4 alone; 7.7 + 3.4 with 1 helper) | 2–3 helpers, present overlapped (wall 16.6 with 3 threads) |
| Develop, full window, 7–24 tiles (B ≥ 7) | reserve or 1 helper (10.4–14.1 + 3.2) | 1–2 helpers (develop7 with 1 helper: 19.4–20.5 thread CPU summed over 2 threads) | 3 or more helpers; *not met* at 4 threads for 24 tiles (wall 21.4) |
| Loupe zoom gesture | reserve or 1 helper (wall 15.1 + the loupe area's present) | 1 helper (wall 16.2) | *not met*: 43–50 fps with 2–4 threads |
| Live resize with developing tiles | 1 helper (9.3–9.4 on 2 threads) | 1 helper (wall 16.7–17.9) | *not met*: 49 fps with 4 threads |

The CI runner's limits are the same 16.7 ms. Its thread counts are *estimated* from the R4 rows
at 1.39× until R6's first runs replace them.

## 7. Web mirror without WebGPU

Selection stays as `app.js attachRenderer` has it (WebGPU, one retry after a lost device, then
Canvas 2D), with these changes:

1. **`Tween.set` fix** (`web/js/motion.js`): return early whenever `target === this.to`, as
   desktop `motion.rs` does. Verified to give 0 idle frames after finished sessions on both
   renderers.
2. **No software WebGPU:** `render-gpu.js` rejects an adapter whose `info.isFallbackAdapter` is
   true and the page uses Canvas 2D, mirroring §2.1. (Chrome ships no fallback adapters today, so
   this is a guard.)
3. **No WebGL tier.** Without a GPU, WebGL2 is ANGLE over WARP or SwiftShader, which is software
   anyway; Chromium is retiring the SwiftShader WebGL fallback and recommends Canvas 2D; and a
   third renderer is a third thing to keep visually in sync.
4. **Canvas 2D cost.** §1.8 measures today's Canvas 2D in headless Edge `--disable-gpu`. It
   holds 60 fps at the default card at dpr 1 for the live mosaic and for 24 tiles at low
   progress. It misses 60 fps for a full-window develop at the worst case (one tile near 0 %):
   38–40 fps at the default card and 22 fps at 1920 × 1080. It also misses for the mosaic at
   1920 × 1080 (30 fps). In every miss the page's renderer process is at 1.0 core. Two cheap
   fixes were measured and rejected:
   - Writing only dirty 64 px mosaic blocks with `putImageData(img, 0, 0, dx, dy, dw, dh)` did
     not help, because the time is in the JavaScript that folds and paints squares.
   - Batching the develop dots, either into one `Path2D` per grey level or as cached disc
     sprites drawn with `drawImage`, was slower than one `arc` per dot.
   So R4 does this:
   - **Develop and mosaic as pixels from the desktop's own kernels.** The per-cell DEVELOP
     splat and the square fold of `raster/` are compiled to WebAssembly (with SIMD128 where the
     browser has it). They write into the canvas's `ImageData`, and only the damaged rows are
     put. This is one implementation with exact parity to the desktop CPU renderer. Natively the
     same work is 5.4 ms (develop, one tile, 1840 × 672) and 0.6 ms (mosaic, 1920 × 1080) on one
     thread (§1.8 Table A). The WebAssembly cost is an *estimate* at 1.2–2× native, which would
     fit 60 fps at every measured size; R4 measures it.
   - The mosaic keeps a precomputed cell-to-band index instead of `bands.find`, and repaints a
     decaying square only when its 8-bit colour changes.
5. **Canvas 2D pacing:** `requestAnimationFrame` at the display's rate, with full motion (drift,
   shimmer) and no frame-rate cap while jobs run. Frames are drawn only while something visible
   animates, and 0 at idle.
6. **Visual drift:** Canvas 2D's develop halftone uses the aligned grid with the bright front row,
   and the doc tile draws the full-tile diagonals, as WebGPU and the desktop do. Layout was already
   identical.
7. **Integer hash** in `field.wgsl`, `tiles.wgsl` and the Canvas 2D noise (§5.1).

## 8. Codecs and the other failure paths

### 8.1 Codecs need no GPU

Confirmed: every pure-Rust codec runs on the CPU, and video falls back to software when no
hardware encoder exists (`hardware.rs` `nothing_works_means_software`, `tests/no_gpu.rs`). Required
fixes in `codec-video`:

1. **Test the mid-encode fallback.** A hardware encoder that passes the self-test and then fails
   mid-encode must produce a correct software encode (the `Err(e) if encoder.is_hardware() &&
   gpu_failure(&e)` arms in `encode.rs`). Add the case with a fake ffmpeg in `tests/common` that
   fails the hardware encoder after N frames.
2. **Demote the cached selection.** After a hardware encoder fails mid-encode, `select`'s slot for
   that (family, depth) becomes `Some(None)` for the rest of the process, so later files start in
   software instead of failing again.
3. **Narrow `gpu_failure`.** Only `Tool` and `Other` errors count, and not when ffmpeg's stderr
   shows an input-side failure (demuxer or decoder errors such as "Invalid data found when
   processing input" or "Error while decoding stream"), so a corrupt input is not encoded twice.
   `Corrupt`, `Unsupported`, `LimitExceeded`, `AlreadyOptimal`, `EngineUnavailable`, `Cancelled`
   and `Io` never retry in software.

### 8.2 The UI never exits for a rendering reason

`init_gpu`, `try_finish_startup`, `recover_device` and `render` lose every `event_loop.exit()` and
`self.error = Some(..)` path that comes from wgpu: each becomes "stay on or switch to the CPU
renderer" (§3). `RenderError::NoAdapter` stays as a typed value for the log and the self-test.

### 8.3 What is still fatal

Only failing to create any window: no display server, winit's event-loop error, a panic inside
winit's backend initialisation (caught with `catch_unwind` around event-loop creation), or a
missing system library. The app then shows a native message where one can be shown (Windows
`MessageBoxW`, macOS `NSAlert`), prints the same message to stderr, and exits with code 2. The
message names the cause in plain words ("Lighter could not open a window: libxkbcommon-x11 is
missing") and points to the `lighter` command line, which needs no window. The X11 case is also
fixed at the source: the packages depend on `libxkbcommon-x11-0` (§11).

## 9. Verification

### 9.1 Switches and support

- `LIGHTER_RENDERER=auto|cpu|gpu|gpu-software` (§2.7), honoured by the app and the test harness.
- `LIGHTER_UI_PROBE` gains `switch`: after 1 s it forces a device loss (`Device::destroy`), waits
  for the CPU frame, then lets the GPU retry come back; it records the timeline, both frames'
  pixels at the switch points, and the frames in between.
- `lighter-app --gpu-probe` (§2.3a) is internal: started only by the app's GPU thread, it prints
  JSON lines and exits; it is not documented for users.
- `lighter-app --self-test [--json]` (DISTRIBUTION V2) prints: the preflight result and
  fingerprint, the child probe's result (run afresh), every adapter with its eligibility or
  rejection reason, the machine record, the
  renderer in use, the presenter and window shape, and one CPU frame's cost at the default size
  (plus one GPU frame if an adapter is eligible). It exits 0 whenever a window could be shown
  (the CPU renderer always works) and 2 for the §8.3 cases.
- The log (`LIGHTER_LOG`) states every renderer decision and switch at `info`, every rejection
  and failure at `warn`.

### 9.2 Tests

| Test | Change |
| --- | --- |
| `tests/common` harness | adapter choice from `LIGHTER_RENDERER`; "skipping GPU test" only when unset and no adapter exists, printed as `SKIPPED`; a CPU-renderer backend for every scenario |
| `tests/cpu_parity.rs`, `raster_damage.rs`, `raster_threads.rs`, `switching.rs` | §5.3 |
| `tests/render_states.rs` | runs on both renderers; GPU part on hardware or the software oracle |
| `tests/perf.rs` | CPU-renderer budgets N4–N10 and N12 per size class (§6.1): thread CPU and wall time, p50 and p99 over at least 300 paced frames, with codec stand-ins (normal-priority threads compressing) on every other CPU and the helper rule of §4.6 live. GPU timestamp budgets are skipped on `DeviceType::Cpu` adapters with a printed reason, since they measure the oracle, not the product |
| `crates/lighter-ui` unit tests | `renderer.json` parse, encode, fingerprint invalidation and the `attempt` rules; eligibility filter on synthetic `AdapterInfo` and downlevel flags; the split rule on synthetic frame costs (prediction, choice of k, raising k after a late frame, hysteresis on the way down, no helpers above 60 fps while jobs run); MMCSS registration only while frames are pending |
| `tests/gpu_probe.rs` (new) | the canary passes on the oracle adapter; a probe that crashes, sleeps past 10 s or returns a wrong canary (test hooks in the probe) puts the adapter in `bad`, leaves the app running and its private memory within 1 MB of before |
| `codec-video` tests | §8.1 |
| web tests (`web/test`) | `Tween.set` keeps a finished tween finished; dirty-block bounds and hover repaint; develop batches draw the same dots as one arc per dot |
| `xtask ui nogpu` | runs the probes (`startup`, `idle`, `pacing`, `switch`), the 60 fps floor with the reference corpus compressing (N4), and the N7 compress comparison; writes JSON, compares with §6 |

### 9.3 CI on GPU-less runners

GitHub-hosted Windows and Linux runners have no GPU. A standard runner has 4 vCPUs in a public
repository and 2 in a private one (GitHub docs); GitHub does not name the CPU model, and AMD EPYC
7763 is the one commonly reported (*estimate*: 0.72× the reference machine's single-thread speed
by PassMark). The perf gates assert the 60 fps floor there. On 4 vCPUs (B = 3) they assert every
N4 state at the S and M sizes and N6's reserve-only states at S. On 2 vCPUs (B = 1) they assert
the floor at S and report M. §1.8 measured the runner's shape (2 cores with their SMT siblings,
codec stand-ins on all 4) and scales it by that ratio. A separate workflow file,
`.github/workflows/ui-nogpu.yml`, so it does not collide with the release workflows that
DISTRIBUTION's W10 owns:

| Leg | Runner | Setup | Runs |
| --- | --- | --- | --- |
| windows-auto | `windows-2025` | none (only the Basic Render Driver exists) | `xtask ui nogpu` with `LIGHTER_RENDERER` unset: asserts the preflight picks the CPU renderer, that neither `d3d12.dll` nor `d3d10warp.dll` is loaded in the app, and §6 N1–N7, N11: the 60 fps floor in every scripted state at the S and M sizes while the reference corpus compresses, MMCSS registered while animating and released at idle |
| windows-warp | `windows-2025` | `LIGHTER_RENDERER=gpu-software` | `render_states`, `cpu_parity`, `switching` with WARP as the GPU reference; `shaders` |
| linux-lavapipe | `ubuntu-24.04` | `mesa-vulkan-drivers`, `VK_DRIVER_FILES=/usr/share/vulkan/icd.d/lvp_icd.json`, `LIGHTER_RENDERER=gpu-software` | same as windows-warp; then `LIGHTER_RENDERER` unset with the preflight's test hook set to "candidate present" (the runner has no render node): the probe rejects lavapipe and llvmpipe, and `probe=idle` asserts N3 (the VirtualBox-without-3D case) |
| linux-llvmpipe-gl | `ubuntu-24.04` | `libgl1-mesa-dri libegl1`, `WGPU_BACKEND=gl`, `LIBGL_ALWAYS_SOFTWARE=1`, `LIGHTER_RENDERER=gpu-software` | `render_states`, `cpu_parity` |
| linux-cpu-x11 | `ubuntu-24.04` | no Mesa, no Vulkan loader; `xvfb-run`; `libxkbcommon-x11-0` | `xtask ui nogpu` (X11 presenter, Os shape without a compositor, the 60 fps floor with codec threads at nice +19), all CPU tests; then the one-CPU run under `taskset -c 0` (B = 1) for N7's one-CPU figures |
| linux-cpu-wayland | `ubuntu-24.04` | no Mesa; `weston --backend=headless` | `xtask ui nogpu` (wl_shm presenter, damage, buffer release) |
| linux-no-xkb-x11 | `ubuntu-24.04` | `libxkbcommon-x11-0` removed | the app exits 2 with the §8.3 message within 1 s |
| macos-cpu | `macos-15` | `LIGHTER_RENDERER=cpu` | `xtask ui nogpu` (CALayer presenter, memory), CPU tests |
| macos-metal | `macos-15` | `LIGHTER_RENDERER=gpu` when Metal is present (GitHub documents GPU acceleration on its Apple-silicon runners; users report Metal failures there, so the leg records which it got) | `render_states`, `cpu_parity` against Metal, `switching` |
| web-canvas2d | `ubuntu-24.04` | headless Chromium with `--disable-gpu` against the mock server | 0 idle frames; at least 60 fps during jobs with no cap; N13 |
| codecs | existing codec jobs | — | §8.1 tests |

Hardware-GPU parity on NVIDIA, AMD and Intel stays a manual pass before releases (no hosted GPU
runners), with `LIGHTER_RENDERER=gpu` so a missing adapter fails instead of skipping.

### 9.4 Scenarios

| Machine | Gets |
| --- | --- |
| Windows 10/11 with a working D3D12 GPU | GPU renderer (DX12); CPU renderer only for the first pixels |
| Windows on the Microsoft Basic Display Adapter (fresh install, vendor driver missing or broken) | CPU renderer from launch, no wgpu loaded; switches to the GPU at runtime when the vendor driver installs (adapters-changed event) |
| Hyper-V VM without GPU-P or DDA; cloud VMs without a GPU | CPU renderer, no wgpu loaded (DXGI lists only the Basic Render Driver). Hyper-V Manager gives a new VM one virtual processor, so the codec pays for every UI frame at 60 fps. At 920 × 336 @1x a live mosaic costs it about 3 %, and a full-window develop 16–21 % (§4.6, Table E). Enhanced Session is an RDP session |
| Windows Server RDSH, Citrix or AVD multi-session without vGPU | CPU renderer (sessions get the Basic Render Driver by default); dirty-rectangle GDI updates keep the remoting traffic small |
| Citrix or Horizon single-session VDI desktop without vGPU | CPU renderer; an indirect-display adapter, if DXGI lists one, fails the D3D12 query (§2.4). Pooled desktops that reset `%LOCALAPPDATA%` at logoff lose `renderer.json`, so each start repeats only the 13–17 ms preflight |
| RDP into a Windows 11 client host with a GPU | GPU renderer if the session keeps the hardware adapter; any loss on connect or disconnect switches to the CPU renderer and back |
| VMware Workstation/Fusion or VirtualBox Windows guest | GPU renderer if the virtual GPU offers an eligible D3D12 adapter (unverified), otherwise CPU renderer; the preflight's D3D12 query decides without loading wgpu |
| Haswell iGPU (Intel removed D3D12), older D3D11-only GPUs; for example a 2013 laptop on Windows 10 with HD 4400 graphics | CPU renderer; the D3D12 query fails, so neither wgpu nor WARP is loaded. Its 2 cores and 4 threads give B = 3, with one logical CPU as the UI's reserve. At an i5-4200U's *estimated* 0.34–0.37× single-thread speed, the default window holds 60 fps on the reserve in every state. A 1080p maximized window holds it everywhere except the full-window develop, loupe zoom and live resize, which need R1 item 7 and nearly all 4 threads (§1.8; §12 item 10) |
| Laptop with hybrid graphics; eGPU unplugged | device lost → CPU frame of the same scene → GPU retry selects the remaining adapter |
| Driver crash or TDR while in use | CPU renderer at once, GPU retried after 2 s, 10 s, 60 s; after 3 failures CPU for the run and the adapter remembered until its driver changes |
| Driver that crashes or hangs during GPU init | the first start on that driver meets it in the child probe (§2.3a): a crash, a hang past 10 s or a wrong canary costs the child, never the window or a session, and the adapter is skipped until its driver changes. A crash in the app after a good probe is caught by the `attempt` marker (2 runs) |
| Linux desktop with Mesa or vendor Vulkan | GPU renderer (Vulkan) |
| Linux GL-only hardware (vmwgfx/SVGA3D or virgl at GL 4.3, older Radeon) | GPU renderer through GL if it passes §2.2 and presents; otherwise CPU renderer |
| Linux server, cloud VM or xrdp session without a GPU, with or without lavapipe/llvmpipe installed | CPU renderer (software Vulkan and GL never draw); with no render node, no wgpu is loaded |
| Ubuntu desktop in VirtualBox or VMware without 3D acceleration | CPU renderer. `vmwgfx` still creates a render node, so the preflight says "try"; the child probe finds only lavapipe and llvmpipe, rejects them, and `no_eligible` stops later starts from trying. The app itself never loads them (in-process they would keep 56–80 MB resident, §1.7). Small guests often have 1–2 vCPUs. With one, the one-CPU cost of §4.6 applies; with two (B = 1), the reserve is its own CPU |
| Linux X11 without a compositor | either renderer with the Os shape (square corners, rim drawn by Lighter) |
| Linux X11 session without `libxkbcommon-x11` | a plain message on stderr naming the library (no dialog is possible without a window), exit 2; the packages now depend on the library |
| WSLg | CPU renderer (lavapipe rejected; the host GPU's d3d12 GL could not present through Wayland EGL in the probe) unless a future WSLg offers an eligible adapter. `/dev/dxg` makes the preflight say "try"; the child probe absorbs the 9.5 s GL enumeration measured there (§1.7) |
| Raspberry Pi 4/5 (v3dv Vulkan 1.2/1.3) | GPU renderer if v3dv passes the probe and §2.2 (untested on a device), otherwise CPU renderer. 4 cores, so B = 3 and the UI keeps its own core. A Pi 5 core is *estimated* at 0.34–0.35× the reference by Geekbench 6. The default window holds 60 fps on the reserve; at 1080p maximized the full-window develop needs 3–4 threads (§1.8). N4–N10 still need a run on a Pi 5 (§12) |
| Raspberry Pi 3 and older (VC4, GLES 2); Mali boards with GLES only (0 vertex storage blocks) | CPU renderer; Mali with PanVK Vulkan can use the GPU renderer |
| ChromeOS Crostini | Venus Vulkan: GPU renderer; virgl GL: GPU if it passes the probe and presents, otherwise CPU renderer, presenting `wl_shm` buffers through Sommelier with damage rectangles. Without GPU support the container is expected to have no render node, so no wgpu is loaded (unverified); if it has one, the probe rejects llvmpipe |
| Apple-silicon Mac; macOS VM on Apple silicon with paravirtualized Metal | GPU renderer (Metal) |
| macOS VM on an Intel Mac (VMware Fusion, Parallels, VirtualBox) without Metal | CPU renderer (CALayer). Metal lists no device, so `no_eligible` is recorded and later starts load nothing GPU-related. The guest's WindowServer composites in software too; Lighter adds 0 frames at idle and damage-limited drawing, though each present still hands over the whole image (§4.9) |
| GitHub-hosted CI runners | CPU renderer in `auto`; WARP, lavapipe and llvmpipe only as forced test oracles |
| Browser without WebGPU, or without a GPU (VDI, `--disable-gpu`) | web mirror on Canvas 2D: 0 idle frames, no cap, at least 60 fps during jobs once §7 item 4 lands (§1.8 measures today's gaps) |
| Browser offering only a software WebGPU adapter | Canvas 2D |
| Codecs on any of the above | unchanged; video uses hardware encoders where they work and software otherwise, with the §8.1 fixes |

## 10. Implementation workstreams

They start after the current desktop-startup work in `crates/lighter-ui` has landed. R1, R3, R4
(apart from §7 item 4, which needs R1's kernels) and R5 can run in parallel; R2 needs R1 and R3; R6 needs R1–R3. `docs/DISTRIBUTION.md`'s W9 owns
some of the same files (`render.rs`, `app.rs`, `main.rs`, `platform/*`): its "GPU adapter
fallback" deliverable is replaced by R2 and R3, and whichever of W9 and R2/R3 lands second rebases
onto the other (§12).

`crates/lighter-ui/Cargo.toml` has one owner at a time: R3 until it lands (the platform
features it needs: DXGI, Direct3D 12, WTS session notifications, MIT-SHM, the macOS layer
bindings), then R2. R1 adds no dependency (the helpers are `std::thread`), so R1 and R3 never
touch the same file. With the CPU preview atlas of §4.4, R1 needs no change to `preview.rs`,
`scene.rs` or `ui/tiles.rs`.

| ID | Name | Owns | Depends on | Deliverables | Verify |
| --- | --- | --- | --- | --- | --- |
| R1 | cpu-renderer | `crates/lighter-ui/src/raster.rs` → `crates/lighter-ui/src/raster/**`; `crates/lighter-ui/src/shaders/prim.wgsl`; `crates/lighter-ui/src/text.rs` (shared glyph atlas); `crates/lighter-ui/tests/cpu_frame.rs` → `tests/cpu_parity.rs`; new `tests/raster_damage.rs`, `tests/raster_threads.rs`; `crates/lighter-ui/tests/common/**` | desktop-startup work landed | integer hash (§5.1) in shader and CPU; glyph texel load; every primitive incl. IMAGE (tap tables), DEVELOP (per cell), SHADOW (separable), mosaic reduce and fill, loupe; region drawing; damage (§4.5); the helper pool, predictor and split rule (§4.6) and the overlapped present buffer (§4.7); the frame-rate optimisations listed below the table; a CPU R8 preview atlas fed by `take_preview_uploads()` (§4.4); one CPU-side glyph atlas; the canary scene and its CPU frame for the probe (§2.3a); no new dependency | `cargo test -p lighter-ui --release --test cpu_parity --test raster_damage --test raster_threads --test shaders`; parity bound of §5.2 on hardware and WARP; N4–N10 per size class (§6.1) in a local perf run with codec stand-ins on every other CPU |
| R3 | presenters-and-os-hooks | `crates/lighter-ui/src/platform/{mod,windows,macos,linux}.rs` and any new `platform/*` files; `crates/lighter-ui/Cargo.toml` until R3 lands | desktop-startup work landed | presenter API `present(&Frame, &[PxRect])`, `cover_gpu(bool)`, `release_pixels()`; Windows child HWND, `SetDIBitsToDevice` per rectangle, no frame copy, D3D12 removal fence wait, adapters-changed and WTS session events; macOS layer ordering, and the CGImage-or-IOSurface measurement and choice of §4.9; X11 MIT-SHM and rectangle puts, ARGB + `_NET_WM_CM_S` shape query; Wayland double buffering, damage, release-then-destroy, frame callbacks, fractional scale; preflight per OS with the D3D12 support query on Windows (§2.4) and a test hook that reports "candidate present"; thread and process CPU time per OS (Linux `process_cpu_time` returns `None` today); thread priority hooks for §4.6 (MMCSS register and revert on Windows, QoS classes on macOS) | unit tests for rectangle merge and shape rules; `probe=switch` on Windows (both directions, pixel at the client centre via screen DC and `PrintWindow`); X11 under Xvfb with and without a compositor; Wayland under headless weston |
| R2 | selection-and-switching | `crates/lighter-ui/src/render.rs`, `crates/lighter-ui/src/app.rs`, `crates/lighter-ui/src/main.rs`, new `crates/lighter-ui/src/renderer_state.rs`, `crates/lighter-ui/src/ui/mod.rs` (`needs_frame` policy only), `crates/lighter-ui/tests/switching.rs`, new `crates/lighter-ui/tests/gpu_probe.rs`, `crates/lighter-ui/Cargo.toml` once R3 has landed | R1, R3 | eligibility filter (§2.2) with the surface created on the UI thread and moved to the GPU thread, enumeration with display handle on Linux, the child probe `--gpu-probe` with its canary, timeout and reaping (§2.3a), selection sequence (§2.3), timeouts and proofs (§2.5), `renderer.json` (§2.6), `LIGHTER_RENDERER` (§2.7), state machine and triggers (§3), GPU (re)creation only on the init thread, no exit paths (§8.2), CPU pacing and the `needs_frame` rule (§4.6–4.7), `probe=switch`, renderer part of `--self-test`, §8.3 native message | `cargo test -p lighter-ui` (unit + `switching`); app with `LIGHTER_RENDERER=cpu`, `gpu`, `gpu-software` on Windows; forced loss with `probe=switch`; the window never closes when wgpu fails (scratch fault injection for each §1.5 b path) |
| R4 | web-mirror-no-webgpu | `crates/lighter-server/web/js/{motion,render-2d,render-gpu,stage}.js`, `crates/lighter-server/web/app.js`, `crates/lighter-server/web/shaders/**`, `crates/lighter-server/web/test/**`, new `crates/lighter-server/web/wasm/**` (the `wasm32-unknown-unknown` build of R1's develop and mosaic kernels) | R1 for §7 item 4 only; items 1–3 and 5–7 need nothing | §7 items 1–7 | `node --test` in `web/test`; headless Chromium `--disable-gpu` probe: 0 idle frames after finished sessions, at least 60 fps during jobs with no cap, N13; WebGPU on hardware unchanged |
| R5 | codec-gpu-fallback | `crates/lighter-codecs/codec-video/src/{encode,hardware}.rs`, `crates/lighter-codecs/codec-video/tests/**` | none | §8.1 items 1–3 | `cargo test -p codec-video` including the new mid-encode failure, demotion and corrupt-input cases |
| R6 | nogpu-verification | `crates/lighter-ui/tests/perf.rs`, `crates/lighter-ui/tests/render_states.rs`, `xtask/src/ui.rs` (`ui nogpu` subcommand), new `.github/workflows/ui-nogpu.yml` | R1, R2, R3 | CPU budgets in `perf` (§6), `render_states` on both renderers, `xtask ui nogpu` probes, the 60 fps floor per 1 s window with the reference corpus compressing (N4), the N7 compress comparison on 4 vCPUs and on one CPU, the CI legs of §9.3 including the auto run behind the preflight hook, the measured tables for UI_INTERNALS §11 | the workflow green on all legs; a planted regression (full redraw instead of damage, or helpers disabled) fails N4 and N8 |

**What the 60 fps guarantee depends on (R1 requirements, each gated by `perf`).** These are
measured in §1.8 unless marked:

1. Damage tracking with per-layer prim diff; only damaged rows are drawn and presented (§4.5).
2. Static layers cached: IMAGE tiles as graded caches at the tile's size, filled row-lazily
   behind the develop front with the 4-tap window and row ring (§4.2). Without them a live
   resize at 1840 × 672 costs 14.65 ms instead of 8.63 ms.
3. Per-cell DEVELOP: a cell table built once per frame in 16-row tasks, a max-coverage splat
   for the grey dots, and the general formula only in the 7p resolve band. It must stay
   within 1 level of `develop_color` (measured p99 1, max 1).
4. The incremental mosaic: dirty pages and frontier squares only (§4.3).
5. The loupe: cached sides, and the gesture filter while a zoom or pan moves (§5.2).
6. The helper split with bit-identical bands, and MMCSS registration on Windows (§4.6).
7. Not yet in the prototype, needed for L-size loupe zoom and live resize (§1.8 measured 43–50
   fps there with 2–4 threads): a SIMD bilinear resample (AVX2 and NEON) for the loupe and
   cache fills (*estimate* 2–3× on that kernel), reuse of each cell's luma and radius across
   frames so that only the drift is recomputed (the cell table took 2.6–4 ms per 4K frame),
   and the overlapped present of §4.7 (*estimate*: 7–8 ms at 4K taken off the critical path).
8. Compiler autovectorisation alone (`-C target-cpu=x86-64-v3`) gained only 5–10 %, and a
   per-pixel AVX2 develop kernel lost to the splat. So the guarantee does not rely on
   hand-written SIMD except item 7. The release build stays at the x86-64 baseline with
   runtime feature detection.

Packaging changes (§11, DISTRIBUTION) belong to that document's own workstreams.

## 11. Edits other documents need (after R1–R6 land)

**DESIGN.md**

- §2 Motion: both renderers show the same motion in every state, compressing or not. The CPU
  renderer runs at the display's refresh rate when frames fit and never below 60 fps, with no
  cap. The still forms appear only with the OS reduced-motion setting, on both renderers. On the
  CPU renderer a visible time-driven prim requests frames; a running job alone does not.
- §3.1 and §3.5: the noise comes from the integer lattice hash.
- §1.4 / §10.9: window shape on X11 depends on an ARGB visual and a compositing manager, on both
  renderers.
- §7: no notice is shown for the renderer in use.
- §8 Performance contract: both renderers. For the CPU renderer: the 60 fps floor and the frame
  budgets per size class (§6.1); the reserve and the helper rule, with the codec cost stated
  (§4.6, N7), including one CPU, where every UI millisecond comes from the codec. The UI thread
  and helpers register with MMCSS on Windows while animating. Keep the GPU numbers for the GPU
  renderer.
- §9 Web mirror: WebGPU on a hardware adapter, otherwise Canvas 2D; no WebGL; no frame-rate cap;
  dirty-block mosaic and batched develop dots.
- §10.8: CPU resize frames paced at the refresh interval; the CPU budgets of §6 beside the GPU
  ones.
- §10.11: the CPU renderer keeps an R8 preview atlas fed by the same uploads, released when no
  preview is resident, as the GPU's is.
- §10.13: every row of the acceptance matrix holds on both renderers.

**UI_INTERNALS.md**

- §1 module table: `raster/` as the CPU renderer, `renderer_state.rs`, the presenter API.
- §2 Threads and startup: preflight (with the D3D12 support query), the child probe at first
  contact with a driver, eligibility (surface created on the UI thread), the proof with its 1 s
  deadline, the CPU renderer kept until proven, one shared glyph atlas (no `into_atlas`), held
  drops removed, `renderer.json`.
- §3 Frame loop: pacing per renderer (no vsync quantisation on the CPU path), the split rule and
  helpers, MMCSS registration while animating, the overlapped present, `RESIZE_UNPACED` GPU-only.
- §3a Window: the Windows child HWND for CPU frames after a swapchain, X11 shape rule.
- §4 Scene and renderer: replace the device-loss paragraph with §3 of this document; the integer
  hash; glyph texel loads.
- §10 Verification: the new tests, `LIGHTER_RENDERER`, `probe=switch`, the CI legs.
- §11 Measured: the no-GPU numbers from R6's runs.

**ARCHITECTURE.md**

- §0 / §1.1: `lighter-app` needs no GPU; rendering failures are never fatal.
- §4.6 CPU budget: the CPU left over by B = max(1, cpus − 1) is the UI's reserve. The CPU
  renderer may preempt codec threads with helpers only for frames that cannot fit the reserve,
  and that cost is stated (this document §4.6, N7). With one CPU every UI millisecond comes from
  the only slot. Thread priorities: the UI thread above normal plus MMCSS on Windows; codec
  threads, a video encoder's own pool included, within B and at nice +19 on Linux (an
  unprivileged process cannot raise the UI instead); QoS utility on macOS. §4.6 does not state the UI thread's above-normal priority today; DESIGN §8
  does. The codec worker pool's owner applies the Linux and macOS part.
- §10 Server: the web mirror's renderer selection.
- §11 Packaging (another workflow is editing it now): the GUI needs no Mesa software drivers.

**DISTRIBUTION.md** (owned by another workflow)

- "No GPU" row and the limits rows "macOS VMs without a paravirtualized GPU" and "Linux hosts
  without any GPU driver or Mesa": the GUI runs on the CPU renderer; remove them from the
  unsupported list.
- W9: drop "GPU adapter fallback (hardware, fallback adapter, then a native error)"; point to R2
  and R3; `--self-test` as in §9.1 of this document.
- V2: `--self-test` prints the renderer and exits 0 on the CPU renderer.
- deb and rpm: add `libxkbcommon-x11-0` / `libxkbcommon-x11` as a dependency; drop
  `mesa-vulkan-drivers` and `mesa-dri-drivers` from `Recommends` (the GUI no longer uses
  lavapipe or llvmpipe; hardware drivers come with the desktop).

## 12. Open questions

1. The integer hash changes the field and develop dot patterns on every machine (same statistics).
   The owner should accept that once; nothing else in this design changes the GPU look.
2. VMware Workstation/Fusion and VirtualBox Windows guests: is an eligible D3D12 adapter exposed?
   If not they get the CPU renderer, which is correct; a GL 4.3 rung on Windows is only worth
   adding if those users report the CPU renderer as too slow.
3. Every frame time comes from one 32-thread machine that other workflows kept 30–69 % busy.
   The runner, the 2013 Haswell laptop and the Raspberry Pi 5 figures in §1.8 are scaled by
   published single-thread benchmark ratios (*estimates*). N4–N10 need confirming on a 4-vCPU
   GPU-less VM (Hyper-V and an RDSH session), a 2-core Haswell U laptop and a Raspberry Pi 5;
   R6's CI runners give the first such data.
4. macOS: CALayer present cost and how CoreAnimation accounts the layer contents in the idle
   footprint are unmeasured; R3 decides between `CGImage` and double-buffered IOSurfaces by the
   rule in §4.9.
5. X11: whether `XPutImage` shows over content a Vulkan swapchain presented with the Present
   extension (decides between the same window and a child window, R3).
6. At the L size the prototype held 60 fps for a full-window develop (3 threads) but not for a
   loupe zoom gesture (43–50 fps with 2–4 threads) or a live resize of a developing window (49
   fps with 4 threads). R1's item 7 (SIMD resample, cell reuse, overlapped present) is
   *estimated* to close the gap. If it does not, more helpers are the remedy (up to 7), never a
   cap. On a 4-core machine that can mean most of the codecs' CPU while such a gesture lasts.
7. Order of R2/R3 against DISTRIBUTION's W9, which owns the same files.
8. The Vulkan loader's resident cost with lavapipe installed on a GPU machine (decides
   `VK_LOADER_DRIVERS_DISABLE`). The Windows preflight is now measured (§1.7); Linux and macOS
   are not. A related lead: in WSLg the Vulkan instance alone left 59.6 MB resident after it was
   dropped, most of it lavapipe and LLVM.
9. GitHub's Apple-silicon runners: GitHub documents GPU acceleration, users report Metal
   failures; the macos-metal leg records which it gets.
10. The owner's two rules conflict in three places, and this design follows "60+ fps without a
    doubt" in each. The owner should confirm these costs, which §1.8 measures or estimates:
    (a) One CPU: every UI millisecond is codec time. A live mosaic costs about 3 %, and a
    full-window develop 16–21 % at 920 × 336 @1x and 36–38 % at @2x or 1080p.
    (b) A 4-core machine with a maximized 4K window and a full-window develop: the helpers need
    about 1.2 cores (*calculated*), so codecs lose about 40 % while that view is up.
    (c) A 2013 dual-core laptop at 1080p maximized during a full-window develop: 60 fps needs
    nearly the whole machine (*estimate*), so codecs nearly stop while that view is up.
    The renderer never chooses still forms or caps the rate to avoid these costs. A smaller
    window, or minimizing it, removes them at once.
    **Decided 2026-12-12:** accepted as written. The owner's later rule ("no FPS cap ... 60+
    fps without a doubt in cpu only scenarios") governs while the window is visible and
    animating; the costs end when it is idle, hidden or minimized, and the 3 % budget holds on
    machines with 4 or more cores.
11. Child probe cost (*estimate* 0.5–1.5 CPU-s once per fingerprint) and its effect on pooled VDI
    desktops that lose `renderer.json` at each logoff: there the probe runs at each start when a
    hardware candidate exists. Measure in R2.
12. A driver that passes the probe and presents without error but shows nothing (some remote or
    indirect-display paths) is not detected: the 2-present proof sees API results, not pixels.
    The only remedy today is `LIGHTER_RENDERER=cpu` from support. A screen read-back after the
    first GPU presents (for example the Windows `PrintWindow` check R3 builds for `probe=switch`)
    could close it if such reports appear.

13. Linux codec threads at nice +19 (§4.6) yield to any nice-0 program, not only to Lighter's
    UI. On an idle machine that costs nothing, but next to a busy browser or build the codecs
    get much less than at nice 0. The measured alternative is nice 0 with codec threads held
    strictly within B, which keeps 60 fps only while nothing else oversubscribes the CPUs.
    **Decided 2026-12-12:** nice +19 ships, because nice 0 breaks the 60 fps floor whenever
    other programs oversubscribe the CPUs; the codec pool's owner applies it (ARCHITECTURE
    §4.6). R3 also measures the Linux counterpart of MMCSS: asking RealtimeKit
    (`org.freedesktop.RealtimeKit1.MakeThreadHighPriority`, as PipeWire does) to raise the UI
    and helper threads, with codecs left at nice 0. If that holds 60 fps under the Table C
    load, it replaces nice +19 and the codecs stop yielding to other programs; where
    RealtimeKit is absent, nice +19 stays.
14. MMCSS on Windows: `Games` here is `Scheduling Category` Medium, priority 2 (read from this
    machine's registry), and it held 60 fps in Table C. Whether registrations behave the same
    when Lighter's window is not in the foreground, and whether any network throttling follows
    an MMCSS registration on current Windows, is to be checked in R3.

## Sources

- WARP: https://learn.microsoft.com/en-us/windows/win32/direct3darticles/directx-warp
- DXGI_ADAPTER_FLAG_SOFTWARE: https://learn.microsoft.com/en-us/windows/win32/api/dxgi/ne-dxgi-dxgi_adapter_flag
- Flip model and swap effects: https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/dxgi-flip-model, https://learn.microsoft.com/en-us/windows/win32/api/dxgi/ne-dxgi-dxgi_swap_effect
- Adapters-changed event: https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_6/nf-dxgi1_6-idxgifactory7-registeradapterschangedevent
- Device removal fence signalling (UINT64_MAX): https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12device5-removedevice, https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12device-getdeviceremovedreason
- Device lost handling: https://learn.microsoft.com/en-us/windows/uwp/gaming/handling-device-lost-scenarios
- Session notifications: https://learn.microsoft.com/en-us/windows/win32/termserv/wm-wtssession-change
- Thread scheduling priorities: https://learn.microsoft.com/en-us/windows/win32/procthread/scheduling-priorities
- AVD sessions render on the CPU by default: https://learn.microsoft.com/en-us/azure/virtual-desktop/graphics-enable-gpu-acceleration
- RDS sessions and the hardware adapter policy: https://docs.parallels.com/landing/ras-best-practices-guide/remote-access-configuration/configure-remotefx/general-purpose-remotefx-settings/use-the-hardware-default-graphics-adapter-for-all-remote-desktop-services-sessions
- Citrix multi-session GPU: https://docs.citrix.com/en-us/citrix-daas/graphics/hdx-3d-pro/gpu-acceleration-server.html
- Windows 11 RDP host uses the hardware GPU (user report): https://learn.microsoft.com/en-us/answers/questions/1684976/bug-in-win11-rdp-host-hardware-graphics-are-used-b
- NVIDIA vGPU in Windows Server guests: https://docs.nvidia.com/vgpu/19.0/known-issues/bug-no-id-no-gpu-utilization-windows-server-guests.html
- Hyper-V GPU partitioning: https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/partition-assign-vm-gpu, https://learn.microsoft.com/en-us/troubleshoot/windows-server/virtualization/troubleshoot-hyper-v-gpu-assignment-partitioning-passthrough-issues
- Intel Haswell D3D12 removal: https://www.intel.com/content/www/us/en/support/articles/000057520/graphics.html
- Direct3D feature levels by hardware: https://en.wikipedia.org/wiki/Feature_levels_in_Direct3D
- wgpu DX11 backend removal (changelog): https://github.com/SecondHalfGames/wgpu/blob/trunk/CHANGELOG.md
- VMware and VirtualBox guest graphics: https://docs.mesa3d.org/vmware-guest.html, https://docs.mesa3d.org/drivers/svga3d.html, https://docs.vmware.com/en/VMware-Workstation-Pro/17/com.vmware.ws.using.doc/GUID-EA588485-718A-4FD8-81F5-B6E1F04C5788.html, https://docs.oracle.com/en/virtualization/virtualbox/7.0/user/KnownIssues.html
- Mesa llvmpipe and environment variables (`LP_NUM_THREADS`, `VK_DRIVER_FILES`): https://docs.mesa3d.org/drivers/llvmpipe.html, https://docs.mesa3d.org/envvars.html
- Vulkan loader driver selection (`VK_LOADER_DRIVERS_DISABLE`, 1.3.234): https://github.com/KhronosGroup/Vulkan-Loader/blob/main/docs/LoaderInterfaceArchitecture.md
- virgl, Venus and virtio-gpu: https://www.qemu.org/docs/master/system/devices/virtio/virtio-gpu.html, https://www.collabora.com/news-and-blog/blog/2025/01/15/the-state-of-gfx-virtualization-using-virglrenderer/, https://docs.mesa3d.org/drivers/venus.html, https://chromeos.dev/en/posts/improving-vulkan-availability-with-venus
- Raspberry Pi Vulkan: https://www.raspberrypi.com/news/vulkan-update-version-1-2-conformance-for-raspberry-pi-4/, https://www.phoronix.com/news/Mesa-24.3-V3DV-Vulkan-1.3
- Mali GLES vertex storage blocks: https://community.arm.com/support-forums/f/graphics-gaming-and-vr-forum/52064/do-you-have-a-plan-to-support-ssbo-at-vertex-shader-on-opengl-es
- PanVK: https://www.collabora.com/news-and-blog/news-and-events/panvk-reaches-vulkan-12-conformance-on-mali-g610.html
- macOS virtualization and Intel-host Metal: https://developer.apple.com/documentation/virtualization/virtualize-macos-on-a-mac, https://kb.vmware.com/s/article/81657, https://kb.parallels.com/en/124095
- Compositing manager selection (`_NET_WM_CM_Sn`): https://specifications.freedesktop.org/wm-spec/1.4/ar01s08.html
- Wayland buffer lifetime (destroying after release keeps the surface contents): https://gitlab.freedesktop.org/wayland/wayland/-/blob/main/protocol/wayland.xml
- WebGPU availability and fallback adapters: https://developer.chrome.com/blog/new-in-webgpu-136, https://github.com/gpuweb/gpuweb/wiki/Implementation-Status, https://web.dev/blog/webgpu-supported-major-browsers
- SwiftShader WebGL fallback deprecation: https://chromium.googlesource.com/chromium/src/+/main/docs/gpu/swiftshader.md
- GitHub Apple-silicon runners with GPU acceleration: https://github.blog/news-insights/product-news/introducing-the-new-apple-silicon-powered-m1-macos-larger-runner-for-github-actions/ ; user reports of Metal failures: https://github.com/actions/runner-images/issues/9254
- `D3D12CreateDevice` with a null device pointer tests support without creating a device: https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-d3d12createdevice
- Firefox probes GL drivers in a child process (`glxtest`) because creating a context can crash: https://bugzilla.mozilla.org/show_bug.cgi?id=639842, https://sources.debian.org/src/firefox/148.0-1/toolkit/xre/glxtest/glxtest.cpp ; a hung probe must not block start-up: https://bugzilla.mozilla.org/show_bug.cgi?id=1813500
- Hyper-V Manager provisions a new VM with one virtual processor (third-party report): https://redmondmag.com/articles/2018/03/09/hyper-v-manager-assumptions.aspx
- wgpu 31's Metal surface creation goes through `raw-window-metal` 1.1.0 `Layer::from_ns_view`, which panics off the main thread: https://docs.rs/crate/raw-window-metal/1.1.0/source/src/lib.rs
- IOSurface as `CALayer` contents (works, undocumented, needs double buffering): https://developer.apple.com/forums/thread/666954 ; Firefox's macOS layers: https://searchfox.org/mozilla-central/source/gfx/layers/NativeLayerCA.mm
- Single-thread benchmark ratios behind §1.8's machine estimates. PassMark single thread: Ryzen 9 5950X 3476, https://www.cpubenchmark.net/cpu.php?cpu=AMD+Ryzen+9+5950X&id=3862 ; EPYC 7763 2518, https://www.cpubenchmark.net/cpu.php?cpu=AMD+EPYC+7763&id=4202 ; Core i5-4200U about 1283, https://www.cpubenchmark.net/cpu.php?id=1947 . Geekbench 6 single core: 5950X about 2226, https://www.cpu-monkey.com/en/benchmark-amd_ryzen_9_5950x-geekbench_6_single_core ; i5-4200U about 767, https://www.cpu-monkey.com/en/benchmark-intel_core_i5_4200u-geekbench_6_single_core ; Raspberry Pi 5 764 (4 KB pages) and 774 (16 KB), https://www.raspberrypi.com/news/benchmarking-raspberry-pi-5/
- GitHub-hosted runners (4 vCPUs and 16 GB in public repositories, 2 vCPUs and 8 GB in private ones, no GPU, CPU model not stated): https://docs.github.com/en/actions/reference/runners/github-hosted-runners
- MMCSS (task registration, the 80 % default share from `SystemResponsiveness`, priority ranges): https://learn.microsoft.com/en-us/windows/win32/procthread/multimedia-class-scheduler-service , https://learn.microsoft.com/en-us/windows/win32/api/avrt/nf-avrt-avsetmmthreadcharacteristicsw . The anti-starvation boost of normal threads to priority 15 is described in *Windows Internals*, 7th edition, part 1, chapter 4 (not online); §1.8 Table C measures its effect
- Linux nice limits for unprivileged processes (`RLIMIT_NICE`, `CAP_SYS_NICE`): https://man7.org/linux/man-pages/man2/setpriority.2.html , https://man7.org/linux/man-pages/man7/sched.7.html
- macOS quality-of-service classes: https://developer.apple.com/library/archive/documentation/Performance/Conceptual/EnergyGuide-iOS/PrioritizeWorkWithQoS.html
