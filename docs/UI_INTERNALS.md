# Lighter UI internals (`crates/lighter-ui`)

How the slab is built: threads, the frame loop, the renderer, the mosaic, text, motion, input,
accessibility, and the seams where the engine and the next UI features plug in. Visual and
behavioural rules live in `DESIGN.md`; this document is about the machinery.

## 1. Modules

| Module | Owns |
| --- | --- |
| `theme` | The closed colour set, group tints, spacing, geometry, opacity and type tokens. |
| `motion` | `Spring` (structure 420/38, direct 900/60), `SpringRect`, `Fade` (ease-out quint), `RollingText` (number roll), stagger, `Clock`. |
| `layout` | `Rect`/`Point`/`PxRect`, tier selection, `resolve` (orientation, tiles, compact, mosaic) with `LayoutMemory`, middle truncation. Submodules: `grid` (§10.2 balanced-row solver, integer px edges, O(1) `tile_at`/`neighbor`), `mosaic` (§10.3 pitch search, fill order, bands, Other merge), `labels` (§10.4/§10.5 title, field, halftone, text scale, label forms, chrome zones), `compartment` (§10.6 plans, rungs, heights, window modes), `loupe` (§10.7). Pure math, no GPU, mirrored by `js/layout.js`. |
| `cells` | `Cell` (the packed `u32` of ARCHITECTURE §5), `CellMirror` (CPU copy + dirty 4 KiB pages + decay ticking). |
| `backend` | The `Backend` trait the engine implements, its data types, `NoBackend`, `Waker`. |
| `text` | cosmic-text shaping of the bundled fonts, glyph atlas (swash rasterizer), lazy system fallback. |
| `preview` | Luma previews: the session's long edge `e` (§10.11 ladder), downsample with ½ and ¼ copies, centroid cover-crop, adaptive veil, atlas packing. |
| `scene` | `Prim` (128-byte instanced primitive), layers, clip stack, mosaic draw description. |
| `render` | wgpu device, pipelines, uploads, the frame encoder, GPU timestamps, offscreen capture. |
| `raster` | CPU renderer for the full `Scene`, including previews, halftones, packed mosaic cells and the split loupe. Retains the last frame, redraws changed regions in disjoint row bands and shares the glyph atlas with the GPU. |
| `renderer_state` | Hardware and software adapter policy, isolated driver test, local renderer history and startup diagnostics. |
| `dragprobe` | Background count/size walk of dragged folders. |
| `ui` | The state machine: tiers, tiles, mosaic, idle field, the bottom-left label slot (`ui::label`), chrome and its hit targets (`ui::chrome`), the touch/pen recogniser (`ui::gesture`), the compartment's window presentation and its content (`ui::panel`, §9), focus, keys, text scale, posture, notices, accessibility tree. No winit types, so tests drive it headlessly. |
| `app` | winit `ApplicationHandler` for window creation and placement, CPU and GPU presentation, device recovery, live resize, window modes, compartment frames, pacing, AccessKit adapter, IME, picker and probes. |
| `platform` | OS settings (reduced motion, text size, double-click time and slop, title-bar double-click action, tablet mode) and their change watchers; monitors, work areas, atomic window frames, window modes; placement memory (`platform::window_state`); `FramePresenter`, which shows CPU frames (GDI on Windows, a `CALayer` on macOS, `XPutImage` on X11, `wl_shm` on Wayland); the Windows non-client hook (`NcHook`), DWM styling, startup warm-up, pointer kinds, input scope; macOS menus; working-set trim, memory/CPU/start-time readings, reveal-in-folder. |
| `shaders/prim.wgsl`, `shaders/mosaic.wgsl` | All drawing. |

## 2. Threads and startup

```
main ─┬─ spawn warm-up (Windows): OLE, task-bar list, UI Automation; held until the window exists
      ├─ spawn fonts-init: FontSystem over the two bundled fonts only
      ├─ spawn settings: OS settings read (motion, text size, double-click, tablet mode)
      └─ EventLoop → resumed: window (hidden, not activated) → class brush #141415 → NcHook
           → placement (memory or first run, on the monitor under the pointer)
           → AccessKit adapter → DWM corners + border
           → Ui (fonts; settings, waiting ≤ 50 ms; intro skipped) → build → Raster → FramePresenter
           → show, which paints the CPU frame       ← first visible pixels: the IDLE composition
           → optional gpu-init: hardware check → isolated probe or known adapter → device
           │                → Renderer::new: core prim pipeline (sync) ─┐
           │                                  full prim pipeline ── shader-compile thread
           │                → send result, wake loop (AppEvent::GpuReady)
           → activate
           → command-line paths, drops, input, animation and resize run immediately on CPU
           … if a GPU becomes ready
           → surface (Bgra8Unorm, Mailbox) → window shape confirmed → CPU glyph atlas uploaded
           → first GPU frame → second GPU frame → CPU presenter released
```

- The first frame is the real IDLE composition: `Raster` draws the same `Scene` the GPU will
  (same prims and layer order, sRGB-encoded blending into premultiplied 8-bit BGRA, the
  shader's coverage functions, the top-left pixel rule), so `tests/cpu_frame.rs` holds the two
  within one level per channel. A cold start shows the settled composition (`Ui::skip_intro`);
  the radial intro plays when IDLE returns from a session. Dots are drawn per dot (the field's
  value noise and mask once per dot, then only the pixels its disc touches) and rectangle
  interiors are filled without per-pixel coverage, so 920 × 336 @2x takes 2.6 ms.
- Presenters (`platform::FramePresenter`): on Windows a window subclass blits the frame with
  `StretchDIBits` on `WM_ERASEBKGND` (the paint a window gets when shown, resized or uncovered)
  if it matches the client size, and later frames at once through `GetDC`; the window is shown
  without activation and activated right after, because activation first loads the IME and text
  services (30–40 ms) inside `ShowWindow`. The client area is the whole window (§3a), so the
  frame and the swapchain both land on it 1:1. On macOS the frame is a `CGImage` tagged sRGB (the
  colour space wgpu gives the `CAMetalLayer`, which is added above it) in a sublayer of the
  view's layer. On X11 it is `XPutImage` once the window is mapped, on Wayland a `wl_shm`
  buffer attached to winit's surface after the first configure.
- The CPU renderer handles input, animation, live resize and file processing throughout a
  session. Both paths share the frame scheduler, accessibility updates and menus. Changed
  primitives and dirty cell pages invalidate regions of the retained frame. Expensive
  updates can use a separate pool of up to six paint workers. The window-class
  brush still paints `canvas_base` where no frame fits: shown maximized, the first frame (drawn
  at the restored size) is replaced by one at the maximized size right after `ShowWindow`.
- At takeover the surface's alpha modes confirm the window shape (macOS and
  Linux cut the corners in the shader only with premultiplied alpha; `Ui::set_window_shape`),
  the rows of the CPU's glyph atlas that hold glyphs go to the renderer in one upload (the rest
  of its atlas is still zero), and the GPU draws at the last CPU frame's time
  until the presenter is released after the second
  GPU present, since a compositor may show the first one a refresh late.
- The GPU thread starts once the window has shown its first frame and overlaps the activation.
  D3D12 device creation loads the driver (≈ 300 ms on NVIDIA) and contends for the loader lock
  and the CPU; started at launch it delayed the window by 6–30 ms, started after the activation
  it brought the first GPU frame 35–50 ms later (§11). The warm-up thread does the opposite for
  window creation: COM, OLE, the task-bar list winit creates for every window
  (explorerframe.dll) and UI Automation (which AccessKit forces) are set up in parallel with the
  event loop, saving 5–10 ms on the UI thread.
- `LIGHTER_RENDERER=cpu` bypasses GPU discovery. In `auto` mode an unknown driver runs a small
  offscreen scene in a child process with a ten-second timeout. Hardware that passes the
  pixel comparison can take over. The app remembers the result in `renderer.json` alongside
  window placement. `gpu` and `gpu-software` are diagnostic overrides. Device loss restores
  the CPU presenter, rebuilds preview residency and retries in the background. The session,
  its engine and input state remain live.
- Pipelines are lazy where they can be: the mosaic compute/draw pipelines compile on the first
  frame that needs a mosaic; the primitive shader has a core variant (everything except
  `IMAGE`/`DEVELOP`, cut at `// @media-begin` / `// @media-end`) that the first frame waits for,
  while the full variant compiles on its own thread (FXC: core ≈ 70–90 ms, full ≈ 170–190 ms).
- The preview atlas is a 1 × 1 texture until the first preview arrives and is released when no
  preview is resident, so the idle process holds only the 1 MiB glyph atlas.

## 3. The frame loop

Rendering is event-driven (`DESIGN §2`):

1. Keys, clicks, drops, resizes, backend wakes (`Waker` → `AppEvent::Wake`, coalesced by an
   atomic flag), picker results and AccessKit actions mark the app dirty. Pointer motion,
   window moves and focus changes do not: they repaint only when `Ui::take_redraw()` reports a
   new hover target (tile or mosaic square) or an animation starts (`needs_frame`), so moving
   the pointer over a settled slab, or dragging the window, renders nothing. `Moved` re-reads
   the refresh interval only when the monitor changes.
2. `about_to_wait` runs `Ui::update(now)`, delivers UI actions (`UiAction`) to the window,
   refreshes the accessibility tree and schedules:
   - dirty or `Ui::needs_frame()` (a spring unsettled, a fade running, a job active, a decay
     pulse live, the idle lens relaxing) → a frame;
   - else `Ui::next_wake()` (notice expiry, mosaic hover linger) → `WaitUntil`;
   - else nothing: `ControlFlow::Wait`. Two seconds after the last frame the working set is
     trimmed once.
   - Minimized (Windows reports it only as a 0 × 0 `Resized`) or occluded (macOS, X11,
     Wayland): no frames at all; the layout keeps its last real size and the backend is still
     polled on every wake. Restoring repaints once.
   - A swapchain that hands out no image (timeout, occluded, validation) or stays outdated is
     retried after 100 ms instead of spinning; outdated/lost surfaces are reconfigured from the
     window's current size.
3. Pacing: with Mailbox, frames are due on a cadence of the monitor's refresh interval that
   advances by whole intervals (`next_due`), so wake-up latency does not stretch the period;
   with FIFO/FIFO-relaxed the swapchain paces. Pacing is off for 150 ms after a user resize
   (`RESIZE_UNPACED`); the `Resized` a compartment frame request causes is an echo and keeps
   pacing.
4. `RedrawRequested` → `Ui::update` → `Ui::build(scene)` → uploads (glyphs, previews, dirty cell
   pages, permutation) → `Renderer::draw` → `queue.present`.

`Renderer::draw` encodes at most one compute pass and one render pass with at most three
draws: the `Surface` layer, the mosaic squares, then every other layer. Prims are uploaded in
layer order (`Layer::ORDER`), so z-order is the upload order.

## 3a. The window (DESIGN §10.6, §10.8–§10.10)

- Placement memory: a machine-local `key=value` file (`%LOCALAPPDATA%\Lighter\window-state`,
  `~/Library/Application Support/Lighter/window-state`, `$XDG_STATE_HOME/lighter/window-state`;
  never `config.toml`). `zoom=<text zoom>` plus up to 8 `entry=setup|monitor|x,y|w,h|maximized`
  lines: `setup` is the sorted `WxH@scale%` list of all monitors, `monitor` adds the monitor's
  desktop origin, the offset is logical px from its work area's top-left. The launch looks up
  the monitor under the pointer: same setup and monitor → exact frame (clamped into the work
  area by `restore_rect`), a monitor of the same geometry elsewhere → the size centred at 40 %,
  nothing → `default_window_rect`. The frame is applied while the window is hidden (two
  `SetWindowPos` when it crosses a DPI boundary), then maximized if saved so, then shown once.
  Saves happen 600 ms after the last move or resize and on close, written by a coalescing
  thread (temp file + rename). Full screen and minimized never save; maximized and snapped
  windows save the frame they restore to (Windows `rcNormalPosition`, elsewhere the last
  normal frame), and an open compartment's growth is left out (`Ui::rest_frame`).
- Live resize: `Resized` derives the mode from the OS (`set_window_mode` before `set_size`),
  updates the placement, reconfigures the swapchain only when the physical size changed and
  then renders inside the event. `Moved` renders nothing: it updates the origin, the refresh
  interval when the monitor changed and the save deadline. A DPI change keeps the logical size
  but clamps it to the destination work area (the monitor of the new scale under the
  pointer). The layout key already carries scale and text scale. A window whose longer side
  passes the adapter's `max_texture_dimension_2d` gets a swapchain of the window × one
  factor `f = limit / longest side` (`render::surface_extent`) and lays out at `s·f`, so the
  whole frame renders and the compositor stretches it (§10.1); pointer input stays at `s`.
- Modes (`platform::window_mode`): full screen, maximized (`IsZoomed` on Windows, so the `Moved`
  that precedes a maximize already sees it), arranged (`IsWindowArranged` through
  `GetProcAddress`, else top and bottom on the work area's edges; macOS: as tall as the visible
  frame), normal. Maximized and full screen draw square corners, set `DWMWA_BORDER_COLOR` to
  none and keep a shader rim at rest alpha 0 (it still carries the drag-over rim). Full screen
  is `Fullscreen::Borderless`; F11 and ⌃⌘F toggle it, the zoom dot and Esc leave it.
- Compartment frames: `Ui::step_compartment` plans grow-down / grow-up / inset
  (`compartment_plan`) and samples the structure spring at the predicted present time
  (`set_present_lead`, one refresh interval). `app.rs` takes the request
  (`take_frame_request`) before building the frame and applies it in one call (`SetWindowPos`,
  `setFrame:display:`, `XMoveResizeWindow`; Wayland only resizes), then builds at the new
  size. The `Resized` that follows is recognised as an echo. Maximizing, snapping or resizing by hand
  cancels unapplied frame requests. Fixed windows also skip minimum-size changes that could
  trigger another Windows resize. A user resize while open freezes
  the window height (the slab takes the change, a rung change during it is absorbed by the
  slab) and reconciles 150 ms after the last resize. A request unanswered for 150 ms switches
  to inset until the compartment closes. Closing returns to the opening frame when the window
  was not moved meanwhile. The min height is raised to `slab_floor + H_c` only while open.
- Windows non-client hook (`platform::NcHook`, `SetWindowSubclass`): `WM_NCHITTEST` answers
  from `chrome::hit_test` through `chrome::nc_code` with the snapshot `render` updates every
  frame (size, posture): edges → `HTLEFT`…, dots → `HTCLOSE` / `HTMINBUTTON` / `HTMAXBUTTON`
  (Snap Layouts and the caption tooltips), strip → `HTCAPTION` (Aero Snap, shake, system menu,
  touch and pen moves), gear and content → `HTCLIENT`, everything `HTCLIENT` in full screen.
  `WM_NCLBUTTONDOWN/DBLCLK/UP` on a dot are consumed (the press is forwarded and the capture
  set, so the release arrives as a client button-up); `WM_NCMOUSEMOVE` / `WM_NCMOUSELEAVE` are
  forwarded as pointer moves and leaves and still reach `DefWindowProc`. `WM_NCCALCSIZE` makes
  the client area the whole window: winit's undecorated frame moves it 1 px down, leaving its
  last row outside the window, and DWM then rescaled every swapchain frame into the rows left
  (a 336-row frame squeezed into 335, text resampled) while GDI drew 1:1. A 1 px
  `DwmExtendFrameIntoClientArea` keeps the OS shadow (Windows 10 draws none without a frame;
  Windows 11 draws the same shadow either way); the hook recomputes the frame while the window
  is still hidden. A maximized window keeps winit's work-area client and leaves 2 px for an
  auto-hide task bar. `WM_SETTINGCHANGE` re-reads the settings, `WM_DISPLAYCHANGE` moves a
  window less than half on screen back into a work area.
  `SetWindowFeedbackSetting` turns off the press-and-hold and right-tap visuals.
- macOS: no automatic window tabbing; menus (app, Edit, Window with Minimize, Zoom and Enter
  Full Screen) are built after the first present and dispatch `Command`s; the zoom dot is
  native full screen, ⌥-click zooms. Linux: app_id / `WM_CLASS` `lighter`. A secondary click
  on the strip opens the window menu (Windows: the native system menu through `HTCAPTION`;
  Wayland: `show_window_menu`; X11 has no request for it).
- OS settings are read off the UI thread at start, on focus and on change notifications
  (Windows registry watcher on `Software\Microsoft\Accessibility`, `WM_SETTINGCHANGE`):
  reduced motion, text size (`TextScaleFactor`, GNOME `text-scaling-factor`), double-click
  time and slop, title-bar double-click action (macOS `AppleActionOnDoubleClick`, GNOME
  `action-double-click-titlebar`), tablet mode.
- Text scale `t = clamp(t_os × zoom, 1, 3)` (`t_os` 1–2.25 from the OS); `Ctrl/⌘ =`, `+`,
  `−`, `0` step the zoom through `TEXT_ZOOM_STEPS` and say "Text 130%". The zoom is stored in
  the window-state file.
- Touch and pen (`ui::gesture::Recognizer`): `pointer_down/move/up/cancel` with a
  `PointerKind` (Windows `GetPointerType`; elsewhere a contact-less move is a pen hovering).
  Tap, scrub (touch slop 10 px, pen 6), long press (0.4 s, woken by `next_wake`) and pinch.
  Three touch presses switch to touch posture, three mouse presses back; Windows tablet mode
  holds it. Touch posture springs the dot gap 8 → 16, makes every target 44 px tall and the
  resize band 12 px.
- IME: allowed only while a text field is focused (`Ui::set_text_field`), the candidate window
  at its caret, a numeric input scope on Windows for number fields. Space, Enter and arrows
  with Alt, Ctrl or Logo held go to the OS.

## 4. Scene and renderer

- `Prim` (128 bytes, `#[repr(C)]` Pod): `rect` (device px), `color`, three parameter vec4s,
  `clip`, `mask` (develop entrance mask), `kind`, `flags`. Kinds: `RECT`, `CIRCLE`, `LINE`,
  `GLYPH`, `SHADOW` (erf box blur), `GEAR`, `IMAGE`, `DEVELOP`, `FIELD` (idle dot matrix),
  `DOT_GRID`. The vertex shader builds a quad from `vertex_index`, clipped to `clip`.
- Layers bottom-up: `Surface` (tile surfaces), `Content` (wireframes, waveforms), `Overlay`
  (labels, hover/focus), `Compartment`, `Loupe`, `Chrome` (dots, gear, rim). The mosaic squares
  draw right after `Surface`.
- Colour: everything blends in sRGB-encoded space with premultiplied alpha, into a non-sRGB
  view of the swapchain, so `canvas_base` is exactly #141415 and a token at alpha `a` lands on
  `mix(canvas, token, a)` like the renders.
- Window shape: Windows draws into an opaque swapchain and lets DWM round the corners and draw
  the 1 px border (`DWMWA_BORDER_COLOR`, also the drag-over rim). macOS and Linux use a
  premultiplied transparent surface; the shader cuts the 10 px corners and draws the rim.
- Device loss: the lost flag is checked each frame; the device, surface and renderer are
  recreated and the glyph and preview atlases re-uploaded on demand.

## 5. Cells and the mosaic

- `Backend::drain_cells` applies the engine's `CellUpdate`s to `CellMirror` (or replaces the
  array after a ring overflow). Changed 4 KiB pages are uploaded with `write_buffer`; growth
  re-uploads everything once.
- `decay_frames` counts rendered frames: `Ui::build` ticks it once per frame.
- With more than one group the UI keeps a counting-sort permutation, rebuilt at most every
  100 ms; with one group (and in the compact fallback) it is the identity. Groups are laid
  out in the permutation by (count descending, group id), so the groups merged into "Other"
  (the smallest, §10.3) are one contiguous suffix that a single band covers; bands are drawn
  in group-id order with Other last. A resize never rebuilds it.
- `MosaicBand` (80 bytes) carries the band's grid and clip (device px), tint, a layout word
  `minor | order << 31` (bit 31: row-major), first square, square count and files per square
  (`k`). `mosaic.wgsl::reduce` (64 threads per group) folds the `k` files of each square into
  one word: state fraction, kind, pip, mean savings, mean luma hash, max decay.
  `vs_square`/`fs_square` draw every square as one instanced draw; a queued square's quad
  includes its own right/bottom gutter strip, painted `hairline_1`.
- Geometry (`layout::mosaic_geometry`) is computed in device pixels so squares, gutters and
  origins land on whole pixels at 125–175% scaling, and is cached per band until the band's
  px rect, scale, count or order changes.

## 5a. Responsive layout (DESIGN §10)

- `Ui::sync_layout` runs when the `LayoutKey` changes: slab px, scale, text scale, tier, N,
  groups hash, permutation generation. It calls `layout::resolve(n, w, h, &mut memory)` in
  logical px (the snapped slab divided by `s`, the same numbers the mirror uses), which applies
  orientation hysteresis, keeps the previous row count while it stays feasible, and returns
  `Tiles(GridSpec)`, `Compact` (N ≤ 100 with no feasible grid: the mosaic with identity order,
  tiles kept but hidden) or `Mosaic`. Tile rects come from `tile_rects_px`
  (`floor((2iL + n)/(2n))` edges, so neighbours share bit-identical edges and cover the slab
  exactly); hover is `tile_at` (O(1)), arrows `neighbor`.
- Springs: a fresh layout, reduced motion, a return from compact and a resize that keeps rows
  and orientation snap; other changes spring. Percent labels are decided once per layout from
  the reference string with 8 px hysteresis (`LayoutMemory::percent_labels`).
- A resize frame never decodes or fetches a preview, uploads cells, rebuilds the permutation or
  rasterises a glyph size outside the discrete title steps: the IDLE title and hint sit on
  whole device pixels at a fixed phase to the dot lattice, so the knockout grid depends only on
  strings, sizes, scale and pitch; up to 8 grids stay cached in their own glyph-atlas regions.
  The adaptive veil is keyed `round(32·ln aspect)` and recomputed 150 ms after the resize
  settles (`VEIL_SETTLE`, scheduled by `next_wake`).
- Label slot (`ui::label::Slot`): one bottom-left slot per slab (a hovered square in GROUPED
  uses its band's area) shows, by priority, a notice, the hovered file (tiles 3–100 and mosaic
  squares, 400 ms linger) or the aggregate, cross-fading 120 ms. Its claim box makes every
  percent, full or band label it meets (+8 px above and below, `LabelMetrics::yield_x` = two
  meta two-space gaps to each side) fade out (`yield_to`). Labels over the mosaic, and the
  slot from three files up, draw `label::Halo::Mosaic` (ink box + 6, σ 10, 0.6); labels on
  their own veiled preview keep the text halo (§1.1). Line pairs take the band
  forms (L2, L2 without `before → after`, L1, hidden) with 8 px hysteresis per form change
  (`FormFade`). Label metrics (`LabelMetrics`) follow the text scale: baseline `20 + 2t`,
  second line `round(1.2 × body)`.
- Previews: `preview_edge(N, work_px)` picks `e` on `FilesAdded` from the monitor's work area
  (`Ui::set_placement`, fallback 1920 × 1080) and `PreviewStore::shrink_long_edge` re-downscales
  stored previews; `e` never grows within a session. Each preview keeps ½ and ¼ copies down to
  32 px; `Resident::uv` picks the level with ≤ 2 texels per device pixel and the shader takes a
  2 × 2 box (4 taps). If the visible previews cannot fit the atlas even when packed from empty,
  `e` drops one ladder step instead of evicting every frame.
- Window integration (for `app.rs`/`platform`, §3a): `set_window_mode` (Normal, Arranged,
  Maximized, FullScreen; a fixed frame insets the compartment instead of resizing; call it
  before `set_size`), `set_placement(origin, work)` (logical, in the window monitor's work-area
  space), `set_present_lead`, `set_text_scale` / `set_text_zoom`, `set_touch_posture` /
  `set_tablet_mode`, `set_compartment(open, H_c)`, `set_compartment_min_height`,
  `compartment_plan()`, and `take_frame_request()` for the frame to apply before building
  (only in Normal mode).

### Layout fixtures

`crates/lighter-ui/tests/fixtures/layout_fixtures.json` is written by
`tests/layout_tables.rs` from the Rust layout functions and checked byte for byte on every
test run; the mirror (`js/layout.js`, `js/rungs.js`, `js/format.js`) must reproduce it, and
`web/test/fixtures.test.mjs` replays every section (it fails, never skips, when the file is
missing). Label forms, rungs and tabs are fixed on injected widths, so the comparison checks
decision logic, not font shaping. Regenerate after an intended change with
`LIGHTER_UPDATE_FIXTURES=1 cargo test -p lighter-ui --test layout_tables`. Logical px unless a
key ends in `_px`. Top-level keys:

| Key | Entries |
| --- | --- |
| `schema` | `version`, `generated_by`, `doc` |
| `grids` | fresh `resolve` per size × N 1..100: `w, h, n, orientation` (`landscape`/`portrait`), `rows` (tiles per row, or `null`), `compact` |
| `sequences` | resize paths with memory carried: `n`, `steps[{w, h, orientation, rows}]` |
| `walks` | width walks 120 → 700 → 120 at fixed `n, h` with memory carried (rows hysteresis across the 24/20/28 px edges): `steps [[w, orientation, rows or null] …]` |
| `tiles` | `w, h, s, n, area_px [x, y, w, h], rects_px [[x, y, w, h] …]` |
| `mosaic` | `w_px, h_px, s, count, order` (`column-major`/`row-major`), `pitch, cell, gutter, minor, major, k, squares, origin_px` |
| `bands` | `w_px, h_px, s, orientation, groups [[id, count] …], bands [[id, count, [x, y, w, h]] …]`; id −1 is Other |
| `slabs` | `w, h, field_r [rx, ry], title_win, halftone_pitch` |
| `text` | `base, t, size, line_box` |
| `hairline` | `s, px` |
| `preview` | `work_px [w, h], n, e` (`null` above 100 files) |
| `labels.lines` | `t, cap, baseline, second, line, block` (label block heights) |
| `labels.full` | widths `w, h, name, name10, sizes, after, pct, gap, line, block`; `cases [[current, from, form] …]` (forms 0 one line … 5 hidden, `current` `null` or a form); `clear [[current, blocked forms, form] …]` (chrome hand-off) |
| `labels.band` | `w, h, title, pct, second, gap, baseline, second_gap, cap`; `cases [[previous, from, form] …]` (0 L2, 1 L1, 2 hidden); `clear [[previous, blocked forms, form] …]` |
| `labels.percent` | `min_w, min_h, error_w, baseline, cap, previous, fit` |
| `labels.slot` | `w, h, title, sizes, pct, gap, baseline, second_gap, cap, line`; `cases [[current [form, short] or null, blocked [[form, short] …], form, short] …]` |
| `labels.chrome` | `w, touch, zones [[x, y, w, h] …]` |
| `title.sizes` | `w, h, t, c, win, size` with the title's widest word `c × size` wide (`size` `null` when hidden) |
| `title.walk` | `[S, win]` with the window size carried (hysteresis) |
| `title.baselines` | `[size, title, hint]` |
| `hits.tiles` | `n, rows, w_px, h_px`, `points [[x, y, index or −1] …]`, `neighbors [[i, left, right, up, down] …]` |
| `hits.squares` | `w_px, h_px, count, s, order`, `points [[x, y, rank or −1] …]`, `origins [[rank, x, y] …]` |
| `truncate` | `chars [[text, keep, result] …]` (middle truncation to `keep` code points) and `fit [[text, max, result] …]` with the width of a string `Σ (code point mod 7 + 4)` |
| `compartment.slab_floor` | `[t, F]` |
| `compartment.heights` | `t, rows, own_line, session, global, filter` |
| `compartment.scopes` | `scope, header, apply` (or `null`), `params [{label, value, strip or null} …]` |
| `compartment.rungs` | `scope` (index into `scopes`), `wc, current, rung, rows [[from, to] …], strips, width, measure` |
| `compartment.tabs` | `header, more, widths`, `cases [{active, wc, current, form, shown, hidden} …]` (form 0 beside, 1 own line, 2 paged) |

## 6. Text

- Inter (variable, `opsz` 14–32 set from the size) and JetBrains Mono are `include_bytes!`;
  the font database starts with only these two. A missing glyph (shaped to glyph id 0) starts
  a background load of the system fonts once; when it lands the strings are reshaped.
- Every string is shaped once per (text, style) and cached; glyphs are rasterized by swash into
  a 1024² R8 atlas at four horizontal subpixel positions; colour glyphs become luma masks.
- Mono numbers use `tnum`; `RollingText` animates changed digits (6 px, 140 ms).

## 7. Input, chrome and accessibility

- Hit-testing order (`chrome::hit_test` with `HitParams`): resize band (6 px, 12 in touch
  posture, corners twice that; only in Normal and Arranged mode) → control dots → gear → drag
  strip (32 px, 44 in touch posture) → content; in touch posture the controls win over the
  band. Mouse targets: each dot owns a pitch-wide cell from y 9 to 43 (the outer cells 8 px
  wider), the gear 40 × 40. In IDLE the whole slab drags after 4 px of travel (mouse; touch
  scrubs the lens instead); a shorter press opens the picker (rfd, on its own thread, files and
  folders on macOS, files elsewhere). A strip double-click follows the OS: time and slop from
  the settings, action zoom / minimize / window menu / none.
- Keyboard: Tab / Shift+Tab cycle close, minimize, zoom, gear, the compartment's stops (filter
  input, chips, tabs, Reset/Inherit, Discard, Apply all, each parameter or About action, `+N`), then slab or
  tiles; arrows/Home/End move between tiles (with a tile's `FILE` scope open they move that
  selection); Enter/Space activate (not with Alt, Ctrl or Logo held); Esc cancels an edit,
  then returns the filter's selected type or file to `SESSION · ALL`, then closes the
  compartment (and its selection), then clears focus, then leaves full screen; `Ctrl/⌘+O` picker, `Ctrl/⌘+,` Global Defaults, `Ctrl/⌘+K`/`F` filter,
  `Ctrl/⌘+A` `SESSION · ALL`, Delete/Backspace remove the focused tile from the session,
  `Ctrl/⌘+W` close, `Ctrl/⌘+Z` / `Shift+Z` undo/redo, `Ctrl/⌘ = + − 0` text zoom, F11 (⌃⌘F
  on macOS) full screen. Inside the compartment ←/→ step a strip or value or move between
  tabs and chips, ↑/↓ cycle filename matches, Enter types into a number or size (Enter
  commits, Esc cancels). Shortcuts match the physical key when the layout's character is not
  ASCII. Characters go to a focused text field instead of shortcuts. Focus is a 1 px
  `primary_ink` underline.
- AccessKit: window → buttons (Close, Minimize, Zoom, Settings) → slab (a button "Drop files
  here, or activate to choose files" in IDLE, a list of tiles named like
  `hero_a.png, 18.4 MB → 2.1 MB, −89%`, or a group per band with its bounds in the mosaic
  tiers) → a polite live status that changes only with the phase (`Compressing 40 files`, then
  `Done. 40 files, 184.0 MB → 21.3 MB, −88%`, or a notice) → while running, a progress
  indicator (0–100, whole percent) that screen readers read on demand instead of hearing every
  tick → while open, the compartment: a group named by its header (`SESSION · Docs (100)`,
  `FILE · hero_a.png`, `Global defaults`) holding the filter `SearchInput` (placeholder
  `Filter 100 types or 7,940 files`), a `File types` toolbar of toggle buttons (`SVG, 42
  files`) and `Show 95 more types`, a `TabList`, Reset/Inherit (disabled with nothing to
  reset), `Discard all changes`, `Apply all changes to 4,210 files`, the About buttons (`Copy version`, `Open third-party
  notices`, `Show settings file`, `Open releases page`), and per parameter a `RadioGroup` of
  `RadioButton`s (strips) or a `SpinButton` with its value, range and step, Increment /
  Decrement / Click and, for numbers and sizes, SetValue (typed text such as `1.5 MB`); each
  parameter's description is its help text plus `set here` or `inherited`. Tiles and bands
  carry `expanded` (true while their FILE / SESSION scope shows) with Expand / Collapse (UIA
  ExpandCollapse), and a band's Click opens its session scope. Totals, tile state/progress and notice expiry mark the tree dirty.
  Focus and click actions route back into `Ui`. Bounds are physical pixels. Tree updates are throttled to one
  per 250 ms; a deferred one is sent by a scheduled wake.

## 8. The engine seam (`Backend`)

`Box<dyn Backend>` is passed to `app::run`. `lighter-app` runs `engine::EngineBackend`, an
adapter over `lighter_core::Engine` and one `Session` per window; `NoBackend` stands in for
headless tests (every query empty, `submit` fails with `NotConnected`: release builds only log
it, debug builds show "Engine not connected" and an `ENGINE NOT CONNECTED` label,
`UiOptions::show_backend_status`). Rules for any implementation:

- Every method runs on the UI thread and must return immediately. `totals()` is called whenever
  cells changed (up to once per frame) and must be a cached O(1) answer; `groups()` and
  `codecs()` are called after `GroupsChanged`.
- Call the `Waker` from any thread when events or cell updates are pending; wakes coalesce.
  Nothing pending, no wake: an idle window draws no frames.
- `drain_cells` applies the update ring to the mirror; `poll` appends structural events
  (`FilesAdded`, `FileUpdated`, `SurfaceReady`, `GroupsChanged`, `SessionCleared`, `Notice`).
  Structural events refer to cells already in the mirror, so `drain_cells` runs first.
- `surface(i)` returns the codec's preview frame (any RGBA size; the UI downsamples to luma at
  the tier's long edge) or audio peaks, only for sessions of ≤ 100 files.

### What the configuration compartment and the clipboard read

| Method | Answers |
|---|---|
| `settings_generation()` | A counter that moves whenever anything below may read differently (a write, an apply, codecs assigned, the engine becoming ready). The compartment re-reads its rows when it moves. |
| `global_tabs()` | Global Defaults tabs in order: All, one per registry group (by display name), Shell, About (`scope: None`). Empty until the engine is up. |
| `settings(&Scope)` | Every row of a scope: `ParamDef` (label, kind, range, options, help), current value, the tier it comes from (`Origin`), whether the scope sets it itself (`explicit`: the Reset/Inherit affordance). Session scopes read the Global Defaults until something is submitted. |
| `value(&Scope, key)` | One row's value and origin. |
| `set_override(scope, key, value)` / `set_text(scope, key, text)` | Validate (`ParamDef::validate` / `parse`) and write. `set_text` returns the parsed value for the input field. |
| `reset(scope)` | Removes what the scope sets (Ctrl/⌘+A Reset is `Scope::SessionAll`). |
| `has_overrides(&Scope)` | Whether `reset` would change anything; cached per generation. |
| `pending_apply(&Scope)` | Count of existing files whose effective settings differ across all pending session, group, type and file edits. |
| `has_pending_changes(&Scope)` | Whether any settings or inheritance would change. Global Defaults have no draft. |
| `apply(scope)` | Commits one snapshot of all edits, including a single-file session. Reruns only affected files. |
| `discard(scope)` | Restores settings across all scopes to their last applied values. |
| `codecs()` | The session's codec chips: id, display name, group, files, bytes. |
| `file_names(first, count)` | File names for the filter row's filename matches, in chunks. |
| `codec_members(codec, first, count)` | Which of files `first..first + count` are of that type, ascending: the lit type's squares, scanned in chunks like the names. |
| `about()` | `About`: version, target triple, OS (`Windows 11 26300`), license, `THIRD_PARTY_NOTICES.txt` of the install, `config.toml` path, releases URL (`CARGO_PKG_REPOSITORY/releases`); `version_line(renderer)` is the row's text. |
| `save_settings()` / `reveal_settings_file()` | Write `config.toml` now; show it in the file manager (written first if it does not exist). Global writes are also saved 300 ms after the last one. |
| `output_path(i)` / `output_bytes(i)` | Where a finished file was written (drag-out); the result of an in-memory file (clipboard round-trip). |
| `last_pasted()` | The file the latest `Submission::Bytes` became. |

Scopes: `Global { group }` (Global Defaults: All or a group), `Shell` and `Performance` (the
`[shell]` and `[performance]` tables, as rows with their own `ParamDef`s), `SessionAll`,
`SessionGroup(g)`, `SessionCodec(id)`, `File(i)`. Global Defaults, Shell and Performance
save automatically for future jobs. Other changes remain in one session draft
across compartment switches. Scrubbing, typing, Enter, and Tab never start a
rerun. Invalid text stays open for correction. Escape cancels that entry.
**Apply all** validates the active field and commits the draft. For a selected
file, the action names the pending work (such as **Save GIF** or **Resize**).
Hover or focus it to inspect the steps, affected files and output location.
**Discard** restores the last applied values. Disabled buttons in the file
footer keep the other controls in place.

The file summary shows the original and the last saved result. The result name
and adjacent plus form one button. It selects a ready input for the next edit,
including all parts of a multi-file result. Open and Reveal still use the saved
path while new settings are pending. The toolbar's Add files button opens the
picker without clearing the current selection or edits.
The file tabs keep each control's original schema index across layout changes.
Compress groups quality and size settings. Pages and Convert share the PDF
selection. The export job assembles pages in order, converts the selection and
optimizes the outputs before publishing. A preview request renders just the
first selected page on a worker. The Windows helper isolates the PDF renderer.
Resize and Trim appear only for supported codecs. Advanced holds the remaining
codec options. Output stays in the footer. It cycles between destinations
when both are available. Conversions that require a copy lock this control.
The tooltip and screen reader describe the current choice and how to switch back.
In a short fixed window, scroll or use More settings
to reach subsequent pages.

Opening Trim requests a duration and, for video, one ten-frame strip. A seek
or silent playback also requests samples in the active tile. At most two short
decoded windows are retained for that file. The preview uses the sandboxed
tools off the UI thread and releases its cache on a tab or selection change.
Audio uses the available waveform. Typed positions remain available if the
source cannot be previewed. Dragging the handles edits the same draft as typing.

Every built-in setting has help on its label and value, shared with keyboard
focus and screen readers. The tooltip sits six logical pixels from the control
and uses the space below when there is too little room above. Resize has its
own row. Its modes keep Scale, Width, Height and Smaller only in fixed slots.
Resolution shortcuts set the same mode, width and height as manual edits.
The projected dimensions use the encoder's sizing rules. Inactive fields stay
dim, explain themselves on hover and skip keyboard focus.

The selected visual file can show a source frame while ready, paused or stopped.
Imported copies reuse the thumbnails from the batch loader. One selected GIF can
play from disk, including the actual saved output of a video conversion.
The worker composites GIF frames and sends thumbnails through a two-frame queue.
It caches up to 32 MiB of thumbnails for short loops. Longer animations decode
again on each loop. The panel schedules the next paint from the encoded delay.
Reduced motion holds the first frame. Changing files closes the queue.

Intensity selects a quality preset. Max size accepts bytes or a whole percentage
of each original, from `1%` to `100%`. Output may exceed the target. Some codecs
can lower quality or downscale to meet it. For lossless output leave Max size off.
Resize percentages scale image dimensions independently of file size.

Hovering a file shows the input name, location, result name when available and
any full error. One tooltip is cached for the current file. Wheel scrolling
reveals long messages. Click the error text in the file panel to copy the
original message, including line breaks.

### Desktop batch controls

The controls beside the gear act on the batch. The icons beside the file tabs apply
only to the selected file. Both use `Backend::run_state` and `Backend::run_action`.
The window and native Windows hit test reserve the same space for the controls.
The title shows elapsed time for a single job after two seconds. The moving
pattern uses the frame clock independently of the measured progress. Reduced
motion suppresses the pattern.

Pause holds queued jobs and releases the workers for active jobs. Resume
restarts those jobs from the original inputs. Stop is terminal for those jobs.
Clear removes the specified items from the session and preserves files on disk.
Clearing the batch retires its session so that late worker or folder events
cannot repopulate the next batch.

### The adapter (`src/engine/`)

Threads:

- UI thread: the `Backend` methods. They read caches, atomics and the session's lock-free
  answers, and queue work; none waits for the engine. Global writes go straight to the engine
  (they touch only the in-memory defaults).
- `lighter-engine-init` (`host.rs`): creates the `Engine` (registry, `config.toml`, WebAssembly
  plugins, pools) the first time something needs it: a submission, the compartment asking for
  rows or tabs, a request from another process, or files on the command line (started as
  `main` begins, so it overlaps window creation). The window never waits for it; settings
  calls answer empty, then `settings_generation` moves when it is ready. Without files the
  engine is not created at all, so startup and idle memory are those of the bare window.
- `lighter-engine` (`control.rs`): commands one at a time in the order asked: submissions
  (creating the session on first use), immutable settings snapshots from Apply all,
  undo/redo (which waits for running jobs), cancel, removal, the debounced `config.toml` save.
- The pump (`pump.rs`), a task on the engine's runtime: every 8 ms while the session works
  (cells change without events), otherwise asleep until a session event or a command's nudge.
  Each pass reads the session's tallies before locking the pipe, then moves cell updates and
  events into the pipe and wakes the UI once until it drains.

Index space (`pipe.rs`): the canvas only hears of files it draws. A core file gets the next UI
index when its cell first becomes visible (supported, or its provisional group is known), so
files without a codec never enter and `FilesAdded` stays dense and append-only. Core and UI
cells share one bit layout; files without a group are drawn in misc. A drawn file found to
have no codec after all turns into an error cell ("No codec for this file's type"). Removal
renumbers: `SessionCleared` one frame, the remaining files as `FilesAdded { 0, n }` with a
resynced mirror the next. Lost updates (the cell ring overflowed, or the event channel lagged)
resync the mirror from the board.

Totals: `files` is the drawn files; bytes are the session's (unsupported files excluded);
`finished` and `failed` count drawn no-codec files; `skipped` the hidden ones;
`discovering` while folder walks run. Groups come from the registry's display names. Notices:
undo and redo summaries (`Moved 12 originals back`), unreadable folders, a submission that
found nothing to compress, settings that could not be saved.

### One app per user (`src/instance.rs`, ARCHITECTURE §7)

Before the window opens, `main` claims the app's own endpoint (`<shared>-app`): a second
launch hands its files (`Open { mode: slab }`, or `OpenList` for `--from-list`) or a `Focus` to
the first app there and exits. The first app then serves the shared endpoint on its
`lighter-ipc` thread: `open`/`open_list` in Slab mode add the files to the session and bring
the window forward (`AppEvent::Remote`; the sender's `AllowSetForegroundWindow` lets Windows
activate it), `focus` brings it forward, a request without a mode follows `[shell] mode`, and
Instant or Aggressive requests are refused so the sender runs them as a batch with its toast.
When a `lighter --from-list` batch holds the shared endpoint, the app never sends there (the
batch would start the app again); it tries every 2 s and takes the endpoint over once the
batch has finished. `LIGHTER_IPC_ENDPOINT` overrides the shared endpoint as it does for `lighter`.

## 9. The configuration compartment, transfer and split loupe

- Presentation: `Ui::set_compartment(open, height)` sets `H_c`; in Normal mode the window
  grows down or up on the structure spring (frame requests, §3a), otherwise the slab yields
  (`compartment_plan()`, §10.6). The gear turns to 60°; `Ui::compartment_rect()` is the
  area. `layout::compartment` has the rung and tab solvers (`rung_layout`, `tabs_layout`) and
  the heights. The panel asks for its height through `Ui::sync_panel` (only when it changes)
  and for its floor (`set_compartment_min_height`: header and first row).
- `ui::panel::Panel` owns what shows: mode (scope, Global Defaults, filter), the scope, rows
  read from the backend (re-read when `settings_generation()` moves or the scope changes),
  the edit (caret text), the press (scrub), hover, chip focus, the `Copied` fade. Gear,
  `Ctrl/⌘+,` and Esc go to `Ui::toggle_global` / `Panel::escape`; clicks on the slab go
  through `Ui::click_slab` (§4's click decisions).
- `panel::layout` turns the rows into positioned texts, hits, focus stops, rules and
  separators for one width and text scale: header and button (FILE names middle-truncate
  before the header takes its own line), the parameter row in the §10.6 rung, Global Defaults
  tabs (beside the title, own line, then a run around the active tab with `+N`), the filter
  row (input ≥ 160, top five chips by count with `+N`, render 11's one-line session row or the
  session block under a `hairline_3` rule), paging with `+N` rows when an inset compartment is
  shorter than the content. Columns are as wide as each value's widest text
  (`controls::reference_texts`), so values never move the row. Layout reruns only when its key
  (width, text scale, touch, rows, generation, query, page, tab, inset height) changes.
- `panel::controls` maps `ParamDef` to controls: strip or cycling value by the scope's strip
  budget, scrub steps (6 px mouse/pen, 12 touch, divided by `1 + d/40` with `d` the pointer's
  distance from the value's line), the byte-size 1-2-5 ladder, edit text.
- `panel::filter` holds the query, caret, chips, page and selection, and scans file names
  and the lit type's members in 512-file chunks for at most 1.5 ms a frame, so a 1,000,000-file
  session filters without a frame over budget.
- `panel::draw` draws into `Layer::Compartment` with existing prims only (RECT, LINE, GLYPH):
  texts staggered in by column (24 ms, rise 6, 8 columns), strip brackets, the edit caret, the
  scrub track, the `Copied` crossfade, the focus underline. The mosaic and tiles draw the
  selection (`MosaicSelection`, `TileSelection`): the rest at 0.35, the group underline grown
  from the centre, the tile frame, lit squares and runs, and band pips read per settings
  generation. All of it draws on the CPU rasteriser too (no mosaic in IDLE's Global Defaults).
- Actions the panel cannot do itself go out as `UiAction`s: `CopyText` (VERSION), `OpenFile`
  (NOTICES), `OpenUrl` (RELEASES). `platform::transfer` offers version text natively through
  Win32, AppKit, X11 or Wayland. The app reports success or failure inline and opens links
  with the default app (`explorer`, `open`, `xdg-open`). The renderer's
  name for the build line comes from `Ui::set_renderer_name` (`CPU` until the GPU frame).
- Ctrl/⌘+V reads an image or file references. The engine adds bytes to the same session as
  the open slab, so even Overwrite leaves clipboard sources alone. Compressed images return
  as image data. File managers need paths, so the app writes file copies in a private
  clipboard cache and expires its paste folders after seven days on a subsequent paste.
  The combined input limit is 1 GiB. Drop directories on the slab for recursive discovery.
- Dragging a finished tile or group beyond mouse or pen slop starts a copy-only native drag.
  The original is the result when a file is already optimal. Delete removes the active
  selection from the session. Ctrl/⌘+Z and Ctrl/⌘+Shift+Z use the engine journal.
- Hold Space over a finished visual file, or long-press it. `ui::compare` resolves the input
  (including originals moved to the Trash) and result on a worker. It reads display-oriented
  images or the first video frame on both sides, using the sandboxed FFmpeg host for native
  decoders. The inspection textures are bounded to 2048 pixels on the long edge. A codec's
  SSIMULACRA2 score takes precedence. If absent, equal-sized decoded frames are scored on
  the comparison worker. `Layer::Loupe` clips the two textures at a shared divider on both
  renderers. Pointer motion or arrow keys move it. Wheel or pinch zooms 1–8× and switches
  to nearest-neighbour sampling above 2×. Release Space or the touch, or press Escape to close.
- `cargo test -p lighter-ui --test transfer` covers real engine submissions and both
  renderers. The Windows native desktop tests require a disposable interactive session
  since they use the system clipboard and pointer. Run
  `cargo test -p lighter-ui --lib platform::transfer::win::tests -- --ignored --test-threads=1`
  there. The X11 and Wayland tests use separate virtual displays.

## 10. Verification

| What | How |
| --- | --- |
| Unit tests (layout at min/default/max and 1..1,000,000 files, truncation, springs/easing, cell packing, mirror, text shaping, previews, chrome hit-testing and non-client codes, mouse and touch targets, focus, a11y tree, core-shader validation; compartment grow down/up, echo, user resize and reconcile, refusal, inset in fixed modes; full-screen keys and the Esc chain, modifiers, text zoom, strip double-click by OS setting, touch taps/scrub/long press, posture votes, text fields; gesture recogniser; placement memory parse/encode/lookup/placement; shortcut fallback to physical keys) | `cargo test -p lighter-ui --lib` |
| WGSL validity (naga) | `cargo test -p lighter-ui --test shaders` |
| §10.13 grid and mosaic tables, path independence, ±2 px jitter, transposition, totality (1 × 1 … 7680 × 4320 at s 1–3), exact coverage, Other merge, compartment plans, fixtures | `cargo test -p lighter-ui --test layout_tables` |
| Offscreen renders of every state at 920 × 336 @1x/@2x with pixel asserts (canvas, hairlines, dots, ink, savings accent, queued cells); CPU scenes of every state at every §10.13 size × scale × text scale (finite, labels inside the slab and clear of the chrome); GPU renders at 360 × 640, 420 × 900, 800 × 800, 360 × 200, 2560 × 360, 1920 × 1080, 2560 × 1440 @1.5 and text scale 2.25; compact fallback, 100-group merge, hover and message slot; 7680 × 4320 @3 against a 4096 texture limit (one factor, whole frame, centred title, both chrome ends) | `LIGHTER_UI_SHOTS=<dir> cargo test -p lighter-ui --test render_states` (PNGs, named `r_<w>x<h>@<s>_t<t>_<state>` for the responsive set, only when the variable is set) |
| 1,000,000 cells with 2,000 updates/frame, GPU timestamps; live-resize sweep 360 → 1920 → 360 (no preview, glyph, cell or permutation work; CPU budgets in release); maximize to 3840 × 2160 px and compartment open (p99 ≤ 8.3 ms) | `cargo test -p lighter-ui --release --test perf -- --nocapture` |
| CPU first frame against the GPU frame that replaces it (≤ 1 level per channel; 16 cases: default window at 1–2x, both window shapes, wide and compact, text scale 1.5 and 2, mid-intro, reduced motion, dot hover, lens; the GPU uses the glyph atlas the CPU hands over); the first frame's CPU cost (release asserts the rasteriser's 10 ms budget) | `LIGHTER_UI_SHOTS=<dir> cargo test -p lighter-ui --release --test cpu_frame -- --nocapture` (both frames as PNGs when the variable is set) |
| Startup timeline (`window_visible_ms`, `first_pixels_ms` and `first_frame_source`, `first_frame_ms` for the GPU, and the milestones), idle frames/CPU/memory, frame pacing | `LIGHTER_UI_PROBE=startup\|idle\|pacing LIGHTER_UI_PROBE_OUT=<file.json> lighter-app` |
| CPU startup, idle, pacing, compartment and simulated GPU loss with recovery | `cargo xtask ui nogpu --out report.json` (add `--check` for timing and memory gates) |
| Matched live and minimized compression trials using temporary SVG inputs | `cargo xtask ui nogpu compress --files 384 --trials 5` |
| CPU incremental redraw, million-cell updates and GPU parity, including split loupe and previews | `cargo test -p lighter-ui --test raster_damage` (add `--release -- --include-ignored --nocapture` for frame cost measurements) |
| Live resize: every `Resized` that changes the size (swapchain reconfiguration + frame) until the window closes; drive it from outside (`SetWindowPos` loop or a mouse drag), then close the window | `LIGHTER_UI_PROBE=resize LIGHTER_UI_PROBE_OUT=<file.json> lighter-app` |
| Compartment presentation on the real window: opens `H_c` 145 at 0.5 s, closes at 2 s; frame before/open/closed, slab while open, every frame request | `LIGHTER_UI_PROBE=compartment LIGHTER_UI_PROBE_OUT=<file.json> lighter-app` |
| Placement memory without touching the real file | run with `LOCALAPPDATA` pointing at a scratch folder (Windows) |
| Settings, journal and scratch without touching the real ones | `LIGHTER_CONFIG_DIR`, `LIGHTER_DATA_DIR` and `LIGHTER_CACHE_DIR` pointing at scratch folders: the engine asks the shell for the known folders, so `APPDATA` / `LOCALAPPDATA` do not move them on Windows |
| Configuration compartment: panel layout per scope and rung, controls, scrub, keyboard, filter scans, About, statuses (`ui::panel` unit tests); the `Ui` driven like a user and a screen reader over a settings store with the engine's cascade: renders 09–12 at 920 × 336 @1x/@2x (window growth, dimming, underline, tile frame and pip, chips and lit sliver, rule, one-line row, tabs, strip budget, About actions, Esc chain), every scope at 560 × 336, 360 × 336, 426 × 216 Arranged, 1920 × 1032 maximized and 1280 × 720 and 1336 × 720 (every node inside the compartment, wide rows spreading across the window), Global Defaults on the CPU rasteriser against the GPU (≤ 1 level), and the CPU cost of opening each scope (release asserts ≤ 1.0 ms a frame with 100 tiles and a 120 Hz frame for all) | `LIGHTER_UI_SHOTS=<dir> cargo test -p lighter-ui --test compartment` (`--release -- --nocapture` for the cost table) |

## 11. Measured (2026-12-11, Windows 11, RTX 3090, 144 Hz, release build, review pass)

| Measure | Result |
| --- | --- |
| Window visible on its `canvas_base` class brush (process creation → shown), 9 runs | median 87.4 ms (72–106): process → `main` 24–45 ms, window creation 26–35 ms, `ShowWindow` 26–45 ms |
| First GPU frame (title, dots, chrome), 9 runs | median 402 ms (366–450): D3D12 adapter enumeration + device ≈ 282 ms (wgpu creates a device on every adapter, WARP included), core pipeline FXC compile ≈ 83 ms |
| Idle: frames / CPU time in 1.5 s after settling | 0 frames; 0.00–15.6 ms CPU (one 15.6 ms accounting tick at most) |
| Minimized for 4 s, then restored | 0 ms CPU and no frames while minimized; one frame on restore |
| Idle working set | 107–121 MB before trim → 0.6 MB after trim → 7.9 MB after the next frame; private bytes 164–171 MB (driver commit) |
| Frame interval while animating (Mailbox, 432 frames in 3 s) | mean 6.933–6.936 ms, p50 6.93, p95 7.41–7.78, p99 7.87–8.28 (refresh 6.944) |
| GPU time per idle-lens frame | 0.018–0.027 ms |
| 1,000,000 cells + 2,000 updates/frame, GPU p50 / p99 | 920 × 336 @2x 0.116 / 0.118 ms; 1920 × 1080 @1x 0.127 / 0.129 ms; @2x 0.404 / 0.406 ms; 3 draws; CPU 0.50–0.80 ms |
| Live resize 360 → 1920 → 360 at 640 tall, CPU `set_size` + `update` + `build` per frame, p50 / p99 (responsive pass) | IDLE 0.004 / 0.005 ms; 24 files 0.024 / 0.040; 100 files 0.065 / 0.191; 1,000,000 files 0.005 / 0.034; 7 groups 0.014 / 0.017. Budgets 1.0 (tiles) and 0.3 (mosaic) |
| Maximize 920 × 336 → 2560 × 1440 at 150 %, then compartment open, CPU per frame p99 | maximize ≤ 0.238 ms, open ≤ 0.381 ms (100 files the worst); budget 8.3 ms |

Window pass (2026-12-11, the real `lighter-app` window driven with Win32 from a script, 1920 ×
1080 at 100 %, 60 Hz monitor, release build):

| Measure | Result |
| --- | --- |
| `Resized` handled inside the event (swapchain reconfiguration + frame), 312 `SetWindowPos` steps 360 ↔ 1600 × 480 plus a 67-step mouse drag | p50 5.40 ms, p95 7.89, p99 9.00, max 9.25; the frame alone p50 0.74–0.87, p99 1.10–1.77 (the DXGI buffer resize is the rest) |
| Mouse drag of the bottom-right corner, 90 moves at 8 ms | 78 sizes, each rendered in its own `Resized`: p50 5.89 ms, p99 7.97, max 8.51 |
| Compartment `H_c` 145 open and close | top at 150: 920 × 336 → 920 × 481 at the same origin and back; top at 650: grows up to y 551 (bottom on the work area's edge) and returns to 650; the slab stays 920 × 336; 34–38 frame requests per open and close |
| Placement memory | first run centred on the monitor under the pointer at 40 % (work-area offset 500, 278); a move is saved 600 ms later; maximize keeps the normal frame with the flag; relaunch shows maximized with that restore rect, and restoring returns to it exactly |
| Modes | Win+← snap reports Arranged (`IsWindowArranged`); maximize → client = work area, square corners; F11 → 1920 × 1080 over the task bar, every hit `HTCLIENT`; Esc → the previous frame; `Ctrl+=` twice → "Text 130%", `zoom=1.3` saved |

Startup pass (2026-12-11, CPU first frame, §2; `LIGHTER_UI_PROBE=startup`, release build, 1920 ×
1080 at 100 %, fresh `LOCALAPPDATA`, the previous build alternated with this one run by run):

| Measure | Result |
| --- | --- |
| First real IDLE pixels (process creation → the CPU frame painted inside `ShowWindow`), 15 runs | median 55.2 ms (49.0–64.6), all 15 under 100 ms; previous build: nothing but the class brush until the first GPU frame |
| Window visible (`set_visible` returned), 15 runs | median 58.2 ms (50.8–68.1); previous build 86.0 ms (74.0–109.3) |
| First GPU frame, 15 runs | median 474 ms (452–550); previous build 446 ms (432–506): the GPU thread now starts after the first frame (≈ 58 ms) instead of at launch |
| Milestones, medians | `main` 22.9, event loop 31.3, warm-up done 38.4, window created 47.3, placed 49.7, `Ui` 50.2, CPU frame 52.3, first pixels 55.2, activated 80.6, adapter 307, device 367, pipelines 463 ms |
| With other agents compiling (12 runs) | first pixels median 69.7 ms, 11 of 12 under 100 ms; the twelfth reached `main` only at 116 ms (process creation → `main` is the loader and injected DLLs: 20–45 ms usually) |
| Takeover, screen and `PrintWindow` just before and just after the first GPU frame (4 runs, one resized to 1180 × 420 before the GPU was ready) | ≤ 1 level per channel, 0 pixels over 1 (outside the rounded corners, where the desktop shows) |
| Takeover before the client-area fix (§3a) | up to 116 levels on 9,300–10,000 pixels: DWM scaled the 336-row swapchain into the 335 rows left visible, so every GPU frame was vertically resampled |
| Non-activating show | `ShowWindow` 45–50 ms → ≈ 9 ms before the first paint: activation loads the IME and text services first (`WM_IME_SETCONTEXT` … `WM_SETFOCUS`, 35–45 ms) |
| Warm-up thread (COM, OLE, task-bar list, UI Automation), paired runs | `main` → first pixels median 51.2 → 45.9 ms; AccessKit adapter 4.1 → 0.2 ms |
| GPU thread start, 15 alternating runs each | after activation: first GPU frame 706 ms, first pixels 73.7; after show (shipped): 659 / 75.9; at window creation: 660 / 73.6 (a busier batch: 868 / 834 / 826 ms GPU) |
| CPU frame cost (`tests/cpu_frame.rs`, release, 920 × 336 @2x) | first raster 2.6 ms (later ones median 1.6), 4.0 ms with creating the `Ui` and its first build |
| Idle working set, 5 alternating runs | 106.0 MB before trim (previous 107.3) → 0.73 MB after trim (0.63) → 9.5–12.6 MB after the next frame (8.0–8.1; the extra pages are D3D12 upload heaps and driver memory, the presenter and rasteriser being freed at the second GPU frame); private 163.3 MB (165.8) |
| Idle CPU in 1.5 s after settling, 11 runs | no frame and 0–31.3 ms CPU (15.6 ms accounting ticks; over 6 s the only thread that ran was an NVIDIA driver thread, in both builds) in 10; one run drew 2 frames (46.9 ms) |
| `lighter-app.exe` size | 10,062,848 bytes, +56,320 (+0.56 %) |

Windows' window-open animation (a system setting) still fades the window in over ≈ 0.25 s from
the first pixels, as for every window. Device creation was not shortened: wgpu's DX12 backend
creates a device on every adapter it lists (WARP included, 20–30 ms) and has no way to list one;
D3D12 device creation on the RTX 3090 is 235–330 ms of driver load; FXC with optimisation off
saved ≈ 30 ms of ≈ 140 ms of pipeline compilation but would ship unoptimised shaders; DXC needs
`dxcompiler.dll` beside the executable or the much larger static DXC build; wgpu's
`PipelineCache` exists only on Vulkan. None of this delays the first pixels any more, and the
takeover changes no pixel, so the GPU's later start only delays work the CPU cannot draw
(mosaic, previews, held drops).

Visual review pass (2026-12-12, release build, 1920 × 1080 at 100 %, other agents compiling):

| Measure | Result |
| --- | --- |
| Matrix renders: 35 sizes (every §10.13 size plus 200 × 120, 40 × 1900, 1900 × 40, 7680 × 4320) × 17 states at t = 1, 8 label states at t = 1.5 and 2.25, s 1.25–3 at three sizes, messages, hover, drag-over, modes and touch, resize sweeps 920 × 336 → 360 × 200 → 336 × 920 and compartment open/close frames | orientation flips once per sweep and never under ±6 px jitter at 600 × 600; no label overlap at rest (only cross-fades overlap); seams exactly `max(1, floor(s + 0.25))` device px at s 1.25–3 |
| Real window (`SetWindowPos` sizes and a 41-step sweep, half work area, maximize and restore, the second monitor; `PrintWindow`) | client = requested size every step; maximized client = work area; interior pixels equal the offscreen render (≤ 2 levels; only the rim differs) |
| First real IDLE pixels, 10 runs | median 66.5 ms (58.8–88.0), all under 100 ms; first GPU frame median 497 ms |
| Idle, 3 runs | 0 frames, 0.0 ms CPU in 1.5 s; working set 0.69–0.72 MB after trim, 9.9–12.2 MB after the next frame |
| `tests/perf.rs` | 1,000,000 cells: GPU p99 0.114 / 0.122 / 0.379 ms (920 × 336 @2x, 1080p @1x, @2x); maximize and compartment open CPU p99 ≤ 0.437 ms; width sweep p99 ≤ 0.143 ms |

Compartment pass (2026-12-12, `ui::panel`, release build, other agents compiling):

| Measure | Result |
| --- | --- |
| CPU `update` + `build` per frame while a scope opens (`tests/compartment.rs`), first / p50 / p99 / max | 100 tiles, FILE 0.067 / 0.040 / 0.061 / 0.067 ms; 100 tiles, GLOBAL DEFAULTS 0.108 / 0.082 / 0.103 / 0.108; 100 tiles maximized 2560 × 1440 @1.5, GLOBAL DEFAULTS 0.164 / 0.175 / 0.278 / 0.290; filter over 100 types (7,940 files) 0.084 / 0.040 / 0.823 / 1.733; filter over 1,000,000 file names 1.694 / 1.571 / 1.694 / 1.813 (the 1.5 ms scan slice per frame). Budgets 1.0 ms with 100 tiles, 8.3 ms for all |
| `tests/perf.rs`, maximize to 3840 × 2160 px at 150 % then compartment open, CPU p99 | maximize ≤ 0.226 ms, open ≤ 0.238 ms (100 files the worst) |
| GLOBAL DEFAULTS on the CPU rasteriser against the GPU frame, @1x and @2x | worst 1 level per channel, 0 pixels over 1 |
| Real `lighter-app`: 6 PNGs of 1600 × 1200 (2.2–2.3 MB each), driven through UI Automation on its own AccessKit tree, scratch config, data and cache | first pass (Balanced) 13.7 MB → 4.5 MB, `facade_0.min.png` 434,096 bytes; window 920 × 336 → 420 (SESSION, FILE), 481 (GLOBAL DEFAULTS), 517 (FILE with its error row) and back |
| FILE · facade_0.png, MAX SIZE typed `200k` | reads `200 KB •`, Inherit enabled, tile frame and pip; only that file re-ran: 434,096 → 154,323 bytes |
| GLOBAL DEFAULTS, INTENSITY Aggressive | `config.toml` holds `[all] intensity = "aggressive"` within 0.3 s; Inherit on facade_0 then re-ran it on the inherited Aggressive: 308,146 bytes |
| SESSION · ALL (6) (the file list's Expand, as Ctrl+A), INTENSITY Aggressive, then Reset | all 6 re-ran: 13.7 MB → 1.9 MB (256,189–458,503 bytes each), `[Aggressive] •`, Reset enabled, nothing written to `config.toml`; Reset re-ran them to the first pass byte for byte and disabled Reset |
| About | `Copy version`, `License: MIT or Apache-2.0`, `Show settings file`, `Open releases page` (NOTICES absent: a development build has no `THIRD_PARTY_NOTICES.txt`) |
