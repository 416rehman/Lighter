# Lighter — Visual, Motion & Interaction Language

Normative for `lighter-ui` and the `lighter serve` web mirror. Extends spec §2–§4 and the 13
reference renders in `visuals/`. The spec's tokens and exclusions are absolute; this file fills
in everything they leave open. Principle: one closed palette, one spring, one easing, three
hairline tiers, and nothing on screen that is not the user's files or a value they can change.

## 1. Tokens

### 1.1 Interface colors
The window and the mirror share these interface colors. Photos retain their own colors. The application icon adds its plate rim (§11).
| Token | Hex | Use |
| --- | --- | --- |
| canvas_base | #141415 | slab surface |
| control_compartment | #111112 | compartment surface, queued cells |
| hairline_1 | #262628 | outer border, tile seams, mosaic error cells, compartment divider |
| hairline_2 | #323235 | hover seams, doc/audio wireframe lines, mosaic Error diagonal |
| hairline_3 | #3E3E42 | scrub track, filter-row rule, focused-but-inactive edges |
| primary_ink | #F4F4F5 | values, explicit overrides, labels, drag-over rim, selection frame |
| muted_ink | #71717A | spec token, kept for non-text muted marks only (audio waveform peaks, §3.4) |
| muted_text | #7E7E87 | inherited values, sub-labels, inactive tabs, hints and secondary text on plain surfaces (§6) |
| muted_on_media | #BBBCC0 | secondary captions over a preview or mosaic |
| savings_accent | #6B9B7B | byte-reduction percentages only (`−88%`) |
| savings_on_media | #94D4AB | byte reductions over a preview or mosaic |
| active_frontier | #FAFAFA | live worker cells, 3 px override pip and narrow filter highlights |
| matte_fill | #1C1C1E | rising matte fill of an active non-visual tile |
| veil | #000000 @ 0.38–0.62 | darkening previews (adaptive, §4.2) |

Group tints (spec ?2) multiply mosaic cells and tile surfaces of each group.

Compositing uses sRGB-encoded space, so a token at alpha `a` over `canvas_base` lands on
`mix(canvas, token, a)`. Dimming sets opacity to 0.35. Color emoji in filenames use
monochrome glyph masks in the label's ink.

Over imagery the controls and gear brighten and a soft shadow follows the two upper
corners. Desktop tile captions extend the canvas 6 px beyond their ink at 0.60 opacity
with a 5 px Gaussian blur. A caption that spans multiple files needs more coverage.
On both desktop and web, the band, hover and aggregate labels extend the canvas
15 px beyond their ink at 0.84 opacity with a 10 px Gaussian blur.

### 1.2 Type
- UI sans: Inter (bundled variable font, `opsz` auto), weights 400/500/600.
- Numeric mono: JetBrains Mono (bundled), `tnum` on; every number is mono, so widths never jitter.
- Scale (logical px): title 44/600/0 at 920 × 336 ("Lighter", "Release"; §10.4 scales it);
  body 15/400 (filenames, group names); value 16/400 (compartment values, Inter for words, mono for numbers);
  meta 14 mono (sizes, percentages); label 11/500/+0.08em uppercase (INTENSITY, MAX SIZE,
  SESSION · DOCS (100)); hint 14 mono muted ("Drop files", "12 files · 184 MB"). Sizes are at
  text scale 1 (§10.10); only the IDLE title also follows the window (§10.4).
- Title evidence (renders 01, 02; the renders are 2× captures): cap height 32.0, `Lighter` ink
  139.0 and `Release` ink 156 wide, which is Inter 600 at 44 px with no tracking (ink/cap 4.34
  measured, 4.34 at 0, 4.17 at −0.02em). The 40/600/−0.02em reading drew it 13 % narrower.
- The other text tokens are kept larger than the renders on purpose. The renders draw them at
  0.87–0.94× these sizes: labels 10/500/+0.08em, values 14, body about 13, meta and hint
  13.0–13.2 in renders 01, 03, 05, 06, 10 and 13 but 10.7 in 07 and 08. The renders do not
  agree with each other. They are also 2× captures, so at 100 % scaling their body would be 13
  device pixels and their labels 10. The reason to differ is legibility: Windows' Fluent ramp
  sets body text at 14, so every reading line here (body, value, meta, hint) is ≥ 14 and the
  tracked uppercase label stays at 11. Text regions are compared with the renders by baseline,
  left edge and colour, not by glyph width.
- Typographic details: `→` U+2192 between sizes, `−` U+2212 for savings, `·` U+00B7 as
  separator with a space each side, `…` U+2026 for truncation (middle-truncate filenames:
  `studio_he…ro.png`), thin space (U+2009) between number and unit is NOT used — a normal
  space matches the reference renders.
- Units: SI decimal. Measured sizes always carry one decimal (`18.4 MB`, `42.0 MB`,
  `412.6 GB`) and both sides of a transition keep their unit (`18.4 MB → 2.1 MB`, renders 03,
  07, 13; render 04's `42.0 → 5.4 MB` is treated as a concept inconsistency). Parameter values
  the user typed drop a trailing `.0` (`2 MB`, `1 MB`, renders 09, 10).

### 1.3 Space (exponential, base 4 × 1.5ⁿ, rounded)
`4 · 6 · 9 · 14 · 20 · 30 · 45`. Slab content inset 20 (text 20 from left and bottom edges);
compartment padding 20 horizontal, 30 top; label→value gap 9; column gap 45; filter row
height 45. Optical correction: the gear is centred on its tooth circle, not its bounding box;
`[` `]` brackets are pulled 1 px toward the word they enclose. The dots get no lift: in every
render their centres and the gear's sit on one line (y 26.0–26.5).
The compartment keeps the slab's 20 inset so slab and compartment text share one left edge
(render 13's labels start at 20.5). Renders 09, 10 and 12 start compartment text at 22.5–23
and end it anywhere from W − 23.5 to W − 30, so they give no single inset to adopt.

### 1.4 Geometry
- Window default 920 × 336 logical, min 360 × 200 (§10.1), borderless, corner radius 10
  (0 when maximized or full screen, §10.9), 1 px `hairline_1` border. Compartment height:
  session/file scope 84, filter scope 45 + 39 = 84 (render 11's one-line session row, §4),
  global scope 145 (render 12: header rule 61 below the divider + one 84 parameter block) —
  the one-row heights at text scale 1; narrower windows reflow per §10.6.
- Windows 11: DWM rounded corners + `DWMWA_BORDER_COLOR` for the 1 px border when the
  swapchain is opaque; when wgpu provides a DirectComposition swapchain, draw the radius and
  border in the shader for an exact 10 px. macOS/Wayland/X11 with compositing: transparent
  surface, shape drawn in the shader. Shadow: OS window shadow only.
  Implemented: Windows uses the opaque DXGI swapchain + DWM path (DWM's round radius is 8 px),
  because the window then shows what GDI paints into it until the GPU is ready: the first
  frames, drawn on the CPU (UI_INTERNALS §2), over the window-class brush in `canvas_base`;
  the drag-over rim is `DWMWA_BORDER_COLOR` too. Windows 10 (no DWM corners):
  square window, border drawn by the shader. Linux has no compositor shadow for undecorated
  windows.
- Windows reserves a 36 px title bar (44 px for touch). Settings is at the left.
  Minimize, maximize or restore, and close each occupy 46 px on the right.
  The maximize area reports `HTMAXBUTTON` for Snap Layouts. macOS and Linux retain the
  three 12 px control dots on the left and settings on the right in a 48 px title bar.
- A centered status shows progress, completed savings or errors. On narrower windows
  the shorter status stays between the buttons. No tile or mosaic square extends into this strip.
  The gear rotates 60° when open. Click it or press Ctrl/⌘+, for global defaults.
- Drag the title bar between the controls to move the window. In IDLE
  the whole slab moves it once the pointer travels > 4 px (shorter press = file picker click).
  Hit targets, double-click and right-click on the strip follow §10.9–§10.10.

## 2. Motion system

- **Structure spring** (spec): stiffness 420, damping 38, mass 1 (critically damped, no
  overshoot). Window height, compartment content, tile reflow, selection frame, group
  underline, gear rotation.
- **Direct spring** (pointer-following): stiffness 900, damping 60. Loupe divider, scrub
  values, dot-matrix pointer lens.
- **Fade**: ease-out quint. In 180 ms, out 120 ms. Hover opacity changes 120 ms.
- **Number roll**: when a mono number changes, changed digits slide 6 px vertically with a
  140 ms cross-fade; unchanged digits stay still. Count-ups (savings on completion) run 420 ms
  ease-out.
- **Stagger**: 8 ms per item, total capped at 200 ms.
- **Reduced motion** (Windows `SPI_GETCLIENTAREAANIMATION` off, macOS
  `accessibilityDisplayShouldReduceMotion`, GNOME `enable-animations=false`): springs snap,
  stagger and dot drift stop, only 80 ms cross-fades remain.
- Render loop is event-driven: frames are produced only while a spring is unsettled, a job is
  active, a decay pulse is non-zero, or the pointer moves over the idle dot field, plus one
  frame per distinct window size or scale (§10.8; moving the window renders nothing). A static
  slab renders zero frames (0% GPU), and the process trims its working set when idle.

## 3. States (spec §3.1) — details the renders leave open

### 3.1 IDLE — reactive dot matrix
- Grid pitch 14 px, dot radius 1.0 px, alpha 0.16 at the centre falling to 0 at the edges
  through an elliptical mask (x radius 0.58 W, y radius 0.52 H), as in render 01. Profile:
  full alpha out to 0.45 of the ellipse, smoothstep to 0 at 0.9. One definition for desktop and
  mirror. Fitted to render 01: lattice pitch 27.9 × 28.2 render px (14 at the 2× capture), mask
  fit 0.585 W × 0.541 H (rms 84, against 87 for 0.58 × 0.52 and 124 for the earlier
  0.46 W × 0.62 H). Alpha comes from each dot's ink energy, not its peak: the central dots carry
  420–460 render-px units, which is alpha 0.150–0.163 at radius 1.0, and a profile fit gives
  r 0.975 / a 0.165. 0.19 was read from JPEG-sharpened peaks and overshoots that energy by
  18–33 %. Those radii are the landscape case of §10.4 (the ellipse turns with the slab and caps
  at 640).
- Knockout hugs the glyphs; it is not a box. A dot's alpha is multiplied by
  `smoothstep(4k, 6k, d)`, where `d` is the distance from the dot centre to the nearest ink of
  the title and hint (counters filled) and `k` is §10.4's title scale. `d` comes from a distance
  field of that text, built once per (title size, text scale, string) and sampled at each dot
  centre (desktop: CPU, cached; mirror: an offscreen canvas, cached). Render 01: every lattice
  dot ≤ 4.2 px from the ink is gone and every dot ≥ 6.0 px away is at full strength (0.97–1.62×
  its unmasked neighbours). Rows 1.75 px above the title's box over the lowercase letters and the
  rows between title and hint stay lit, which a padded box would remove. There is no dark halo:
  the canvas reads 19–20 both next to the ink and far from it.
- Breathing: a 7 s period low-frequency value-noise drift, ±10% alpha, slower than perception
  of motion; it reads as texture, not animation.
- Pointer lens: within 150 px of the pointer (direct spring), dots gain up to +0.22 alpha and
  +0.45 px radius with a smoothstep falloff. Leaving the window relaxes the lens over 400 ms.
- Window open: dots appear from the centre outward over 160 ms (radial stagger); the title
  fades in at 60 ms. Total under 220 ms and never delays input. A cold start shows the settled
  composition in its first frame (drawn before the GPU exists, UI_INTERNALS §2); the intro
  plays when IDLE returns from a session.
- Click anywhere (not a drag): native file picker (multi-select, files and folders where the OS
  picker allows).

### 3.2 DRAG_OVER (render 02)
- Rim cross-fades `hairline_1 → primary_ink` over 120 ms.
- Dot field gathers: the lattice stays put while the mask radii shrink to 0.93× and the alpha
  rises to 2.2× (0.16 → 0.35), both on the structure spring, so the field tightens and brightens
  under the cursor's intent. Render 02 against render 01: same lattice (pitch 27.885 in both),
  mask 0.533 W × 0.493 H (0.92× and 0.95× of §3.1's radii; 0.93 is their mean and §10.4's 7 %),
  central dot energy ×2.29 and peak ×2.13. Moving the dots 7 % would have changed the pitch,
  and +35 % alpha is less than a third of the gain the render shows.
- Text: "Release" + `{count} files · {size}` (mono hint). Count and size roll as the OS reports
  more items; folders are counted recursively on a background walk with a 150 ms budget and
  shown as `{count}+ files` until the walk finishes.
- Dragging out of the window reverses everything over 180 ms.
- Over a session (N ≥ 1, any tier): the files stay and dim to 0.35 (180 ms), the rim lights as
  above, and the title block (`Release` + hint, sized by §10.4) appears centred with the §1.1
  text halo instead of a dot field; dropping appends and reflows (§3.3).

### 3.3 Drop → tiles ("develop")
On drop the field collapses to the centre (120 ms), then tiles appear: each tile starts as a
halftone of its own surface and resolves within 180 ms with the 8 ms stagger. Layout changes
when more files arrive later reuse the structure spring for tile reflow (positions and sizes
interpolate; no tile pops).

### 3.4 Tile surfaces by kind
- **Image / video**: preview from the codec's preview frame (no extra decode). Monochrome
  (Rec. 709 luma), adaptive veil so the 95th-percentile luma under the label band is ≤ 0.45,
  then a mild S-curve. lighter-ui targets 0.25 inside that bound (renders 03–06 measure
  0.16–0.25 there; at 0.45 muted text, luma 0.49, would vanish on bright previews); the veil
  token's 0.38–0.62 range still applies. Cover-fit, centred on the image's luma centroid so faces/subjects stay
  in narrow slices.
- **Docs**: "architectural" hairline drawing: page frame at the document's real page aspect
  (PDF MediaBox; OOXML default page size), margin lines, content-box diagonals, 3–7
  horizontal text rules derived from a hash of the file, `hairline_2` on the docs tint
  (render 04, right). Proportions measured on render 04: the page fits a box inset 10.5% /
  20.8% of the tile; the content box is the tile scaled 0.42 about its centre, so the tile's
  corner-to-corner diagonals pass through its corners (per axis at most 0.84 of the page, so
  on extreme tile shapes it stays inside the page); every frame edge is extended across
  the tile, plus margin lines ~14 px outside; frames at `hairline_2`, construction lines,
  diagonals and text rules at 0.45 of it.
- Tile surfaces (queued and non-visual) are `canvas_base` hue-shifted toward the group tint
  with its luminance kept, so tints read as temperature, never as brightness.
- **Audio**: centred mirrored waveform from codec peaks (256 buckets), 1 px `hairline_3`
  strokes with peaks in `muted_ink`. At any tile shape: one stroke every `max(2, (w − 40)/256)`
  px across `w − 40` (peaks max-pooled per stroke), half-height `0.36·h`. On a tile so short
  that the waveform would reach the tile's own label (its line, or `22 + cap + 9` for a
  percent label), it centres in the space above that label at the same 0.36 proportion, so
  strokes never cross label text.
- **Misc**: sparse 22 px dot grid in `hairline_2` with a 1 px frame inset 14 px.
- Queued: `control_compartment` surface; `···` muted, bottom-centre.

### 3.5 Processing — the develop effect (from the image-generation dot-field reveal)
While a visual file is Active, its tile renders a halftone of the preview: pitch 6 px (up to
12 on large tiles, §10.4), dot radius ∝ sqrt(luma) (max 0.48 × pitch), drifting along a slow
curl-noise field (≤ 0.12 px per frame). A development front rises from the bottom with
progress (spec: "rising matte fill"). Below the front the halftone dots grow and merge into
the continuous veiled preview (dot radius → pitch × 0.75, then a 1-frame swap to the
texture); the front itself is a 1 px
`primary_ink` line at 0.35 alpha with a 6 px band of brighter dots above it. Above the front
the field stays faint (alpha 0.55). Non-visual tiles use the plain rising `matte_fill`.
Previews are stored as Rec. 709 luma (one R8 atlas); only the loupe decodes colour. Decay
frames count rendered frames: the UI decrements them once per frame it draws.
On completion: a one-shot luminance pulse (+18%, decaying over the cell's `decay_frames`),
then the savings label counts up to its value in `savings_accent`. Error: the tile keeps its
surface, gains a 1 px diagonal hairline, and the label reads `Error` in muted text;
AlreadyOptimal reads `0%` muted.

### 3.6 SINGLE_ROW / GRID_WRAP labels (renders 05, 06)
Bottom-centre per tile, 20 px from the bottom: `−XX%` savings accent (done), `XX%` primary
(active), `···` muted (queued); when tiles are too small for them the slab shows the aggregate
label instead (§10.5). DUAL, SINGLE_ROW and GRID_WRAP geometry comes from the §10.2 solver:
balanced rows (counts differ by ≤ 1, short rows last) whose tiles come closest to an
aspect-dependent target (w/h 0.46 at 920 × 336, render 06; 1 in a square window; portrait is
landscape transposed). At 920 × 336 that is the renders: 2 halves, 3–10 full-height slices,
24 as 2 × 12. No row is ever widened to fill holes.

### 3.7 MICRO_MOSAIC (render 07)
- One instanced draw fills the band. A landscape slab fills columns from top to bottom, then
  advances right. A portrait slab fills rows from left to right, then advances down.
  The nominal square pitch selects the number of lines. Each line uses all its space,
  including the final line when the file count does not divide evenly.
- Queued cells use the dark compartment surface. Active cells shimmer in white at
  2.5 Hz, with a phase set by the file hash. On completion, a brief luminance pulse
  decays over 31 frames. A settled batch stops redrawing. Reduced motion disables
  the shimmer and pulse.
- Cells have a hairline gutter on shared edges when pitch reaches 5 logical px.
  Outer edges meet the shell. Queued cells fill their gutters with hairline_1.
- Savings and the group tint control the finished surface. Errors retain a diagonal mark
  where there is room. Hover and selection follow the exact filled bounds.
- When the nominal 2 px minimum cannot fit every file, the band switches to 6 px pitch.
  Each cell aggregates `k = ceil(N / capacity)` consecutive files. Any active job keeps that
  cell busy. A majority of failures shows an error. Successful cells use mean savings.
- Aggregate label bottom-left: `{N} files` (Inter 15 primary) over
  `{before} → {after}  {−pct%}` (mono 14). Hover a cell: its square gets a 1 px
  `primary_ink` rim and the label cross-fades to that file (`name` + sizes); it returns 400 ms
  after the pointer leaves.

### 3.8 GROUPED (render 08)
Bands proportional to `count_g / N`, clamped ≥ 4 px, separated by 1 px `hairline_1`, split
along the slab's long axis: vertical bands in landscape (render 08), horizontal bands stacked
top → bottom in portrait (§10.3). Each band
runs its own layout tier for its count and applies its group tint. GROUPED applies above 100
files with ≥ 2 groups (≤ 100 files stay per-file tiles with tinted surfaces), so every band is
a mosaic band and the whole tier stays one instanced draw. Bands ≥ 90 px wide (and tall
enough, §10.5) show `{count} {Group}` + `{−pct%}` bottom-left. Band order: images, docs,
video, audio, misc, then plugin groups.

### 3.9 SPLIT_LOUPE (render 13)
Hold Space with the pointer over (or selection on) a visual file. Cross-fade 100 ms to a
full-bleed, full-colour, unveiled view (inspection needs truth). Left of the divider is the
original, right is the Lighter output. The divider follows the pointer with the direct spring;
the hollow midpoint node is a 12 px circle (stroke centre radius 5.5), 1 px `primary_ink`
stroke, at the vertical centre, and the divider stops at its ring. Render 13: ring stroke
centre r 5.75, FWHM 1.25, centre y H/2; the 1 px divider is at full `primary_ink` and is absent
inside the ring. Labels:
bottom-left `ORIGINAL {size}`; bottom-right `LIGHTER {size}  {−pct%}  SSIM {score}`
(SSIMULACRA2, computed off the UI thread; `SSIM ···` until ready). Scroll zooms around the
pointer (1× – 8×, nearest-neighbour above 2×) so artefacts can be pixel-peeped; release Space
returns with the reverse fade. Fit, label forms and the divider at any window shape: §10.7.

## 4. Configuration compartment (spec §4)

- Rendering slots (lighter-ui): the compartment draws into its own layer between the slab's
  overlay and the loupe/chrome layers; the slab reports `compartment_rect()` and grows the
  window by the owner's height (`Ui::set_compartment`). The loupe has its own layer above.
  Whether the window grows, grows and moves up, or keeps its size with the slab yielding
  (maximized, snapped, tiled, full screen, mirror) is §10.6, which also reflows the row.
- Opens below a 1 px `hairline_1` divider; window height on the structure spring. Content
  fades/rises 6 px, columns staggered 24 ms. Esc, the gear (when global), or clicking the dimmed
  canvas collapses it. Over IDLE the title and hint recede to 0.7 and the dot field to 0.9
  while it is open. Render 12 against render 01: title and hint ink 0.65×; field energy 0.88×
  at the centre and 0.95× mid-field (about 0.9 overall; the ±10 % breathing blurs it).
- Baselines (renders 09, 10, 12): labels 34 and values 58 below the divider. The global
  header's `hairline_1` rule is 61 below it, and label and value rows repeat at 34 and 58 below
  that rule.
- Header (label style): `SESSION · DOCS (100)` + `Reset`, `FILE · hero_a.png` + `Inherit`,
  `GLOBAL DEFAULTS` + tabs `[All]  Images  Docs  Video  Audio  Misc  Shell  About`. Reset/Inherit are
  muted text buttons that brighten on hover and are disabled (0.3) when nothing is overridden.
- About, the last global tab: where people look for it (Settings → About), with no window,
  menu or chrome of its own. One row in the parameter grammar, read-only values in primary,
  actions as muted text buttons that brighten on hover:
  `VERSION 1.0.0` · `LICENSE MIT or Apache-2.0` · `NOTICES Open` · `SETTINGS Show file` ·
  `RELEASES Open`.
  - `VERSION` (mono): click copies one line for bug reports, `Lighter 1.0.0 · x86_64-pc-windows-msvc
    · Windows 11 26300 · GPU` (`CPU` when the CPU renderer draws, `GPU` and the adapter name
    otherwise; docs/RENDERING_WITHOUT_GPU.md); the value reads `Copied` for 1.2 s, then crossfades back
    (120 ms). No build date: releases are reproducible.
  - `NOTICES Open` opens `THIRD_PARTY_NOTICES.txt` from the install directory in the OS text
    viewer (`ShellExecuteW` open, `open -t`, `xdg-open`). It is the in-app path to the licences
    the bundled LGPL/GPL tools require. Absent from a development build without the file.
  - `SETTINGS Show file` reveals `config.toml` (the spec's tier-1 path) in the file manager
    (Explorer `/select`, Finder reveal, `org.freedesktop.FileManager1.ShowItems`), writing
    the defaults file first if none exists so there is always something to show.
  - `RELEASES Open` opens the GitHub Releases page (`CARGO_PKG_REPOSITORY` + `/releases`), the
    only update channel: no update check, no network access from the app.
  - Keyboard: the tab is reached like the others (←/→ on the tabs, Tab into the row); each
    action is a button with an accessible name (`Copy version`, `Open third-party notices`,
    `Show settings file`, `Open releases page`). Rungs (§10.6) wrap it like any row.
  - macOS also keeps the app menu's About Lighter (§10.9): the standard panel, whose icon and
    version come from the bundle and whose credits are the licence line. The mirror shows the
    same row; there `NOTICES` serves the file at `/notices.txt` and `SETTINGS` is absent.
- Controls are generated from `ParamDef`:
  - Enum → option strip or cycling value, by the scope's strip budget (renders 09, 10, 12):
    file scope none; session scope the first enum with ≤ 4 options; global scope the first
    two. Every other enum, and any with ≥ 5 options (images `FORMAT`'s 7), cycles. Strip:
    selected `[Option]` in primary, others muted; ←/→ cycle. Cycling value: the selected option
    alone, as wide as the widest option so the row never moves; click, ←/→ step. One rule for
    desktop and mirror; §10.6 may collapse strips to cycles, never the reverse.
  - Number → mono value with unit; click to type (inline caret, Enter commits, Esc cancels);
    horizontal scrub `dx × step` with an `ew-resize` cursor and a 1 px `hairline_3` track that
    appears under the value only while scrubbing.
  - ByteSize → mono `2 MB`; typing accepts `500k`, `1.5 MB`, `off`; scrub walks a 1-2-5
    sequence; unset shows `Off` muted.
  - Bool → `On`/`Off` strip.
  - Inherited values muted; explicit overrides primary + ` •` (spec §4.1, render 10:
    `1 MB •` primary, inherited `Balanced` and `Auto` muted). In GLOBAL DEFAULTS every value
    belongs to that tier, so all values draw primary with no `•` (render 12). Render 09 draws
    its session values primary without `•` as well; the spec rule binds, so comparisons with
    render 09 mask value colour. The affected tile/band shows the 3 px `active_frontier` pip
    centred at (right − 11, top + 12). Render 10 puts its pip's centre there (10.9, 12.0) but
    draws it 5.5 px wide; the spec and manifest both say 3 px, so 3 stands.
- All session, group, codec and file edits are drafts. Apply runs the changes together
  and Discard restores the last applied values. Global defaults save automatically.
- The File panel has a row for each available file. Original and Result have
  separate Open, Show in folder and Copy path actions. On wide windows these
  pair a line icon with its label. On narrow windows the same icons have
  hover, keyboard and screen-reader descriptions. An unchanged file uses
  one row. Overwrite points to the new file and explains how to undo the edit.
- An unsupported-only drop keeps a red message on the idle screen until dismissal or a
  new attempt. A mixed batch lists skipped files without interrupting the rest.
- Selection: dimming tweens 180 ms; the selected tile gets a 1 px `primary_ink` frame; a group
  gets a 1 px `primary_ink` underline at its band's bottom that grows from the centre.
- Filter row (`Ctrl/⌘+K`, `Ctrl/⌘+F`, or click the 6 px band just above the bottom resize
  edge, §10.9): single-line input with
  placeholder `Filter {G} types or {N} files…`; right side type chips `PNG 4.2k  PDF 1.8k
  [SVG 42]  +95` (top five by count; `+N` pages: the next chips that fit replace the shown
  ones, the selected chip stays first, `+N` keeps counting the hidden ones — the §10 overflow
  grammar; the row never wraps). Typing
  filters chips and matches filenames (fuzzy, case-insensitive). A type match illuminates its
  band/sliver (`active_frontier` 1 px rim + 1.25× brightness); Enter on a filename match
  selects that cell and opens `FILE · {name}`; ↑/↓ cycle matches. Under the filter row (behind
  a `hairline_3` rule inset 20) the session row takes render 11's one-line form while it fits:
  header + `Reset` left; right, `LABEL: value` pairs (label style, value 6 after the colon,
  every enum cycling) 45 apart with a 1 px `hairline_3` rule, 14 tall, centred in each gap;
  one 39 px line, so the filter scope stays 84 tall. When it does not fit, §10.6's rungs apply.
- Decisions the renders leave open (as built, `ui::panel`):
  - What a click selects: a tile opens its `FILE` scope; in the mosaic tiers a band opens its
    `SESSION · {GROUP}`, and a square opens `FILE` when it holds one file, except in the
    Grouped tier with a mouse (bands are the target there; touch still picks squares). The
    merged Other band opens `SESSION · ALL` (no scope covers a set of groups). A click on what
    the selection dimmed collapses the compartment; a click on another lit target switches.
    With a tile's `FILE` scope open, the arrows move the selection to the neighbouring tile.
  - The type chips' first page keeps count order with the selected chip bracketed in place
    (render 11); it leads the row when it would not fit there, and on every later page.
  - A lit type draws its squares brightened and rims each run of neighbouring squares, so a
    type stored together reads as one sliver (render 11); past 4,096 files the band's rim
    lights instead. The rest dims as for any selected scope.
  - `MAX SIZE` scrub ladder: `Off`, then 10 kB, 20 kB, 50 kB … 100 GB (1-2-5); scrubbing left
    past 10 kB returns to `Off`. Entering `60%` switches to a relative byte
    target. Arrows and scrubbing then adjust the percentage by one point
    (ten with Shift). Clear the field to turn the target off.
  - Every setting explains its effect on hover or keyboard focus. Keep
    the Resize mode and related dimensions in a separate, stable group.
    Dim unavailable values and retain the layout when switching modes.
  - `Reset`, `Inherit`, `Apply`, chips, tabs and About actions keep their case; only labels
    and headers draw upper case. Accessible names keep the text's own case
    (`SESSION · Docs (100)`), and the filter's accessible placeholder has no ellipsis.
  - With nothing to show the parameter area holds one muted line: `Engine not connected`,
    `Loading settings…`, `No settings for this file`, `No settings here`.
  - Assistive tools: tiles and bands are expandable (expanded while their FILE or SESSION
    settings show; Expand opens them, Collapse closes the compartment); a band's Click also
    opens its session scope, a tile's Click is Enter (open the file location); `+N` chips are a
    `Show {N} more types` button.

## 5. Keyboard & input
`Ctrl/⌘+O` open picker · `Ctrl/⌘+,` global defaults · `Ctrl/⌘+K`/`F` filter · `Space` hold
loupe · `Esc` dismiss (compartment → selection → filter → full screen) · F11 / ⌃⌘F full
screen · `Ctrl/⌘+=`/`−`/`0` text size (§10.10) · `Ctrl/⌘+V` clipboard round-trip ·
`Ctrl/⌘+Z` undo last overwrite batch · `Ctrl/⌘+Shift+Z` redo · `Ctrl/⌘+A` select all
(session compartment over all groups) · `Delete` remove selected files from the session (never
deletes from disk) · arrows move the selected tile · `Enter` open file location · `Ctrl/⌘+W`
close window. Focus is drawn as a 1 px `primary_ink` underline, never a glow. OS window keys
(Alt+Space, Win+arrows, Win+Z, macOS Window menu) are never intercepted; ↑/↓ move between
grid rows (§10.2); touch and pen follow §10.10.

## 6. Accessibility
AccessKit tree: slab, groups, tiles (name, size, state, savings), compartment controls (role,
value, inherited/explicit), live region announcing batch completion. All interaction reachable
by keyboard. Contrast (WCAG 2 relative luminance): primary on canvas 16.9:1; muted text
(`muted_text` `#7E7E87`) on canvas 4.58:1 and 4.69:1 on `control_compartment`, so it passes AA at
every size, including the 11 px `Reset`/`Inherit` buttons. Text follows the OS text size and
an in-app text zoom, touch targets are ≥ 44, and AccessKit bounds track every resize so
magnifiers follow focus (§10.10). The spec's `#71717A` is 3.81:1 on `canvas_base`, below AA
4.5:1 for text under 18 px. Desktop and mirror alike use `#71717A` only for non-text marks
(waveform peaks), never for text; the desktop constant for the text colour is `MUTED_TEXT`.
`savings_accent` on canvas is 5.79:1.

## 7. Feedback without chrome
No toasts inside the app, no modals. Transient messages ("Moved 12 originals back") take the
bottom-left label slot for 2.4 s with a cross-fade (§10.5 says what yields to them in every
state and at every size). Errors for a file are read in its FILE
compartment (`ERROR` label + message). Clipboard result: a 1-frame rim pulse plus the label
`Copied · 2.1 MB  −88%`.

## 8. Performance contract (aesthetics never cost compression)
- UI thread owns one reserved core (rayon pool is `num_cpus − 1`); the UI thread runs at above
  normal priority, workers at normal.
- No extra decodes for tiles: previews come from the codec's own decode via
  `ProgressSink::preview`. Video preview is one frame grabbed by the video job. The loupe
  decodes the output only on demand.
- Previews only for N ≤ 100 (one R8 atlas); above that only the mosaic buffer. The long edge
  is chosen once per session from N and the monitor's pixels (§10.11: 2048 for one file on a
  1080p+ monitor down to 256 for 100), never from the window, so resizing never re-decodes;
  the atlas is released when no preview is resident.
- Resizing, snapping, maximizing and DPI changes cost O(N ≤ 100) + O(G) CPU per frame and
  never touch cells, previews or glyphs (§10.8).
- GPU work per frame at 1080p: < 1.5 ms for 1,000,000 cells (one instanced draw + one
  full-screen pass), measured by `cargo xtask bench ui` (which runs
  `cargo test -p lighter-ui --release --test perf -- --nocapture`, GPU timestamp queries).
- Text is shaped once per change; glyphs cached in an atlas. System fallback fonts load on a
  background thread after first paint (cold start < 100 ms).

## 9. Web mirror (`lighter serve`)
Same tokens, type, springs, layout tiers, labels and shaders as `lighter-ui` (the mosaic ports
`mosaic_geometry` and the `mosaic.wgsl` fold); WebGPU with a Canvas 2D fallback. Differences
exist only where the browser owns something the desktop owns. Server contract:
`crates/lighter-server/web/README.md`.
- Page: backdrop `matte_fill`; the slab is centred at the default 920 × 336 (narrower
  viewports: viewport − 40, min height 200) with a CSS shadow standing in for the OS shadow.
  The compartment grows the slab downward; the slab moves up only when the page would overflow.
  This is Floating mode; phones, tablets and small viewports get Page mode, where the slab is
  the whole page (§10.12).
- Dots keep §1.4's look; × clears the session (running sessions are cancelled, `Ctrl/⌘+Z`
  restores the view), − returns to the default size, + fills the viewport.
- Gear: the page cannot write global defaults, so it opens `SESSION` with tabs
  `[All]  Images  Docs …` at the global-scope height (145): title and `Reset` left, tabs right,
  a `hairline_1` rule under the header (render 12). `output` is hidden; the server returns bytes.
  Over IDLE the title and hint recede to 0.7 and the dot field to 0.9 while it is open (§4).
- Download: mono 14 muted text button left of the gear, `Download · 2.1 MB` or
  `Download all · {N} files` (only when every batch is a single file or has a server archive),
  shown once nothing is live and yielding to transient messages. Per-file `Download` sits in the
  FILE compartment header; `Ctrl/⌘+S` does the same.
- Upload progress (bytes still leaving the browser): a 1 px `primary_ink` line at 0.6 along the
  stage bottom; cells take over once the server reports.
- DRAG_OVER hint is `{count} files`: browsers expose neither sizes nor folder contents during a
  drag. Folders are walked after the drop; Shift+click or `Ctrl/⌘+Shift+O` picks a folder.
- Previews: sized by §10.11 (the page sends the monitor's pixels with `POST /sessions` and the
  edge with each preview request). A single file decodes its local copy (image, one video
  frame, audio peaks) as soon as it is dropped, so the halftone already carries the image, and
  waits ≤ 600 ms for it before revealing (else it decodes the output: HEIC in, JPEG out).
  Session files ask the server once Active and decode the local copy at once when it has none.
  Without either the develop runs on a flat luma 0.3 plate. A reattach snapshot starts no
  completion pulses.
- Compartment controls follow §4's strip budget (the gear's tabs scope counts as a session
  scope: one strip; file scope none), so renders 09, 10 and 12 keep one row at the default width;
  narrower slabs step down the §10.6 rungs (`data-rung`) like the desktop.
  Rows sit on the baselines measured on renders 09, 10 and 12: labels (primary ink) 34 px
  below the divider, values 58 px; the tabs header's rule 61 px down, its rows again 34/58
  below it. Widths are measured in the live fonts at the active text scale; rows that do not
  fit page behind `+N` (Floating: the room left above the 200 px slab floor; Page: the
  sheet's 60 % of the visual viewport). The strip budget takes the first enum with ≤ 4 options.
- Auth: on the first 401 an inline `ACCESS TOKEN` field (label style over a mono input with a
  1 px `hairline_3` underline, `primary_ink` when focused) replaces the IDLE hint; no browser
  prompt.
- Motion follows `prefers-reduced-motion`; `prefers-color-scheme` is ignored. Screen readers get
  a listbox of files over the canvas (`aria-activedescendant`) and a polite live region.
- Not in the mirror yet: SPLIT_LOUPE, the filter row, `Delete`, redo.

## 10. Responsive & adaptive layout

The renders define the product at 920 × 336. This section makes every state deliberate at any
size, aspect ratio, scale factor and text size, on the desktop and in the mirror.

Invariants:
1. A bigger window is a bigger canvas, never a zoomed one. Chrome (buttons, gear and title bar),
   insets, the spacing scale and hairlines never scale with the window; content geometry, the
   IDLE title (§10.4) and textures adapt.
2. Full bleed at every ratio: no letterboxing, max-width column or centred island (sole
   exception: the loupe's contain-fit, §10.7, on `canvas_base`).
3. Slices and progress run along the long axis. Landscape is the renders; portrait is the
   renders turned 90°. What turns is the arrangement (N = 2 axis, mosaic fill order and
   frontier, bands); a tile is a picture and never turns: its develop front and matte fill
   rise from the bottom, previews stay upright, and text is always horizontal.
4. No scrollbars anywhere. Overflow has one grammar: a trailing `+N` that cycles hidden items
   into view (filter chips already do, render 11; tabs and compartment rows adopt it).
5. Fixed point: at 920 × 336, scale 1, text scale 1, every state matches renders 01–13.
   Renders 09, 10, 11 and 12 share one 920 × 421 frame. In 09, 10 and 11 that is the 336
   slab over an 84 compartment. In 12 the 145 compartment covers the slab's bottom 60, but the
   slab content is still the 336 layout: its title is pixel-identical to render 01's, centred at
   168 where a 276 slab would centre it at 138. The app grows the window instead (§10.6, to
   481), so render 12 is matched region by region: the slab above the render's divider, and
   the compartment aligned on that divider.
6. Layout is a pure function of (slab px, s, t, N, groups, compartment) plus a small
   `LayoutMemory` (orientation, grid rows per N, compact flag, compartment rung, label forms),
   each with hysteresis: dragging an edge ±2 px back and forth never changes a layout.
7. Resizing, maximizing, snapping, moving to another monitor or changing DPI never decodes,
   never requests a preview, never uploads cells or rebuilds the permutation, and rasterises
   no type size outside the discrete set of §10.4/§10.10. Desktop (`layout.rs`) and mirror
   (`js/layout.js`) compute identical integer geometry; shared JSON fixtures written by the
   Rust tests and read by the JS tests prove it.

Symbols: slab `W × H` logical (window minus an inset compartment), `a = W/H`, `S = min(W, H)`,
`s` scale factor (1–3, fractional), `t` text scale (§10.10), `px` device pixels.

### 10.1 Sizes and minimums
| | Logical | Rule |
| --- | --- | --- |
| First run | 920 × 336 | `w = min(920, work.w − 48)`, `h = clamp(round(w·336/920), 200, work.h − 48)`; monitor under the pointer; x centred, `y = work.y + round(0.4·(work.h − h))` |
| Minimum | 360 × 200 | was 560 × 220; see below |
| Minimum, compartment open (Grow) | 360 × max(200, F + H_c) | F the §10.6 slab floor; set on open and on every `H_c` change, cleared on close |
| Maximum | none | request the adapter's `max_texture_dimension_2d`; a window whose px side exceeds it renders at one uniform factor `f = limit / longest px side` (layout at scale `s·f`, swapchain `f ×` window) and the compositor stretches it: softer, never distorted or cropped |

- 360 × 200 admits every common snap zone: ⅓ of 1920×1080 @150 % (427 × 672), ½ of 1366×768
  @125 % (546 wide), ¼ of 1280×720 @150 % (426 × 216), ¼ of a 1440×2560 @150 % portrait
  (480 × 829). It is the smallest size at which every N ≤ 100 keeps tiles ≥ 24 on both sides,
  and the smallest common phone width, so desktop and mirror share one compact class.
- Content never sizes the window: N, tier and previews never change it; only the user, the
  OS and §10.6 do.
- Below the minimum (tiling WMs ignore size hints) layout stays total for any w, h ≥ 1 (no
  NaN, no negative size, no overlap) and degrades in order: tiles → compact mosaic (§10.2);
  labels by §10.5; the IDLE title when even 32 px fails its width guard (§10.4; the hint
  stays if it fits); h < 72: all labels hidden; w < 160 or h < 64: dots and gear hidden (their
  actions stay on `Ctrl/⌘+W`, `Ctrl/⌘+,`, F11 and the WM's bindings).

### 10.2 Orientation and the tile solver
Orientation is stateful: first layout `a ≥ 1` → Landscape, else Portrait; Landscape → Portrait
when `a < 1/1.15` (0.870); Portrait → Landscape when `a > 1.15`. It sets the N = 2 axis, the
mosaic fill order and the band axis (§10.3), so the whole slab turns at once.

Tier names and label semantics are unchanged (SINGLE and DUAL carry full labels, SINGLE_ROW
3–10 and GRID_WRAP 11–100 carry percent labels); geometry comes from one solver:
- N = 1: the whole slab. N = 2: side by side (`W/2 × H`) in Landscape, stacked (`W × H/2`) in
  Portrait.
- 3 ≤ N ≤ 100: balanced rows.
```
κ = ln(1/0.46) / ln(920/336) = 0.77093
τ(a) = clamp(a, 1/4, 4)^(−κ)        target tile w/h: 0.46 at 920×336 (render 06), 1 in a square,
                                     τ(1/a) = 1/τ(a), so portrait is landscape transposed
rows R = 1..N: k = ceil(N/R); d = R·k − N short rows of k − 1 (valid when d < R and k − 1 ≥ 1);
  full rows on top, short rows last; row height H/R; a row of c tiles splits W into c
cost(R) = [(R−d)·k·|ln(a_full/τ)| + d·(k−1)·|ln(a_short/τ)|] / N + (d > 0 ? 0.5·ln(k/(k−1)) : 0)
feasible ⇔ min(H/R, W/k) ≥ 24
R* = argmin cost over feasible R; ties (|Δ| < 1e−9): fewer rows in Landscape, more in Portrait
remembered R for this N (outside compact): kept while its min side ≥ 20; only an R whose min
  side ≥ 28 and whose cost is more than 0.10 below cost(R_mem) displaces it, so ±2 px jitter
  at the 24 px edge flips nothing; below 20 the solve starts fresh
no feasible R → compact (MICRO_MOSAIC, one square per file, rank order); leave when min side ≥ 28
  (R_mem comes back if its min side ≥ 28 and cost(R_mem) ≤ cost(R*) + 0.10)
```
- ≤ 100 O(1) evaluations per resize frame (≈ 2 µs). This replaces the uniform-cell metric and
  the widened last row, which made N = 11 a 10 + 1 and N = 13 a 12 + 1 at 920 × 336.
- Size only downgrades: tiles → compact mosaic keeps previews resident, and they return when
  the window grows. Size never turns a mosaic into tiles (that would need decodes).
- Edges are integer px, the same expression in Rust and JS: `y_r = y0 + floor(r·H_px/R + 0.5)`,
  `x_i = x0 + floor(i·W_px/c + 0.5)`. Shared edges are bit-identical; seams sit on them.
- Order is reading order in both orientations. ←/→ step the index; ↑/↓ go to the adjacent row
  at the same relative x, `i′ = s(r±1) + floor((i − s(r) + 0.5)·c(r±1)/c(r))`. Hit test is O(1):
  `row = floor(y·R/H)`, `col = floor(x·c/W)`, ±1 against the snapped edges.
- Motion: same R and axis → tiles follow the window, snapped every frame; R, axis or
  orientation change → structure spring from the old rects to the new (reduced motion: snap).
- Switch points by window aspect (no hysteresis): N = 3: column → [2,1] at 0.81 → [3] at 1.16;
  N = 4: column → [2,2] at 0.68 → [4] at 1.48; N = 6: column → 3×[2] at 0.54 → 2×[3] at 1.00 →
  [6] at 1.86; N = 10: column → 5×[2] at 0.41 → … → 2×[5] at 1.29 → [10] at 2.49; N = 24:
  12×[2] → 8×[3] at 0.46 → … → 3×[8] at 1.48 → 2×[12] at 2.19. Full table: §10.13.

### 10.3 Mosaic and bands by orientation
- Fill order: Landscape column-major (cells top → bottom, columns left → right; the frontier
  is a vertical line sweeping right, render 07). Portrait row-major (cells left → right, rows
  top → bottom; the frontier sweeps down). One order for every band of the slab.
- Geometry per band, in px (the §3.7 rules, made symmetric):
```
(L_major, L_minor) = ColMajor ? (w, h) : (h, w)
p_min = max(2, round(2·s));  p0 = max(p_min, floor(sqrt(w·h / count)))
fits(p) ⇔ floor(L_minor/p) > 0 and ceil(count / floor(L_minor/p)) ≤ floor(L_major/p)   (monotone)
fits(p_min): p = largest fitting p in [p_min, p0] (binary search), k = 1
else:        p = round(6·s), k = ceil(count / (floor(L_minor/p)·floor(L_major/p)))
minor = floor(L_minor/p); squares = ceil(count/k); major = ceil(squares/minor)
n = floor(squares/major), extra = squares % major
slots(line) = n + (line < extra)
start(line) = line*n + min(line, extra)
edge(i, length, parts) = floor((i*length + floor(parts/2))/parts)
line edges = edge(i, L_major, major)
slot edges = edge(j, L_minor, slots(line))
```
  920 × 336 at s = 1: 101 files → p 54, minor 6, major 17; 10,000 → p 5; 1,000,000 → p 6,
  minor 56, k 117. 336 × 920 gives the same numbers row-major.
- Bands split the long axis: vertical bands left → right in Landscape, horizontal bands
  top → bottom in Portrait, same group order. Length ∝ count by the existing water-filling,
  minimum `min(round(4·s), floor(L_px/G))` px; edges are cumulative rounded sums and the last
  edge is exactly the slab edge. With `G_max = floor(L_px / round(4·s))`, if `G > G_max` the
  `G_max − 1` largest groups keep their bands (in group order) and the rest merge into one
  trailing band in the misc tint, labelled `{count} Other`. Selecting it opens
  `SESSION · OTHER ({count})` over the parameters its groups share (as `Ctrl/⌘+A` does); a
  filter match on a merged type rims the Other band and lights only that type's squares
  (k = 1) or every square holding one of its files (k > 1).
- Separators: `hairline_1` on the shared edges, across the band. The selected band gets the
  §4 underline on its bottom edge in both flows (Portrait: it replaces the separator below
  that band); other bands dim to 0.35. Filter illumination (render 11) works on either axis.
- Live resize rewrites only per-band uniforms (origin, minor, pitch, cell, k, and the order
  bit packed as `minor | order << 31`): O(G). The vertex shader derives each square from
  `instance_index`; hit testing is the inverse map after a binary search over band edges. The
  cell buffer, the permutation and its 10 Hz rebuild are never touched; the aggregation reduce
  re-runs only for bands whose (k, minor, squares) changed (≤ 0.3 ms GPU at 1,000,000 cells).

### 10.4 Type, title and dot field
- Type sizes are tokens × text scale (§10.10), never × window size, with one exception: the
  IDLE title.
```
T_win = clamp(4·round(11·(S/336)^0.3), 32, 56)          only 32, 36, …, 56 exist
T     = T_win + 16·(t − 1)
```
  S = 200 → 36, 336 → 44 (render 01, exactly), 420 → 48, 600 → 52, ≥ 665 → 56 (steps at
  S 207, 288, 390, 515, 665). `T_win` changes only when `44·(S/336)^0.3` is ≥ 2.5 away from
  it. The title is Inter 600 with no tracking at every size (§1.2). Width guard: step down by 4
  while the wider of "Lighter"/"Release" + 90 > W, so drag-over never resizes the title.
  The title centres on its ink, not its advance: the outer side bearings of "Lighter" differ,
  which put an advance-centred title 4.5 px left of the axis at 44 px (render 01's ink is on
  it within 1 px).
- The title block follows `k = T/44`: title baseline `cy + 6k`, hint (14 mono × text scale)
  baseline `cy + 34k` (render 01: cy + 5.75 and cy + 34.25), knockout
  `smoothstep(4k, 6k, d)` on the distance to the title and hint ink (§3.1). The hint hides when
  its width + 40 > W.
- Dot field: pitch 14 (`max(2, round(14·s))` px), dot radius 1.0, alpha 0.16 (DRAG_OVER 0.35,
  §3.2), breathing and lens (150, +0.22, +0.45) are fixed. The mask ellipse turns with the
  slab and is capped:
```
o  = clamp(0.5 + ln(a) / (2·ln 1.25), 0, 1)              1 for a ≥ 1.25, 0 for a ≤ 0.8
rx = min(W·(0.52 + 0.06·o), 640);  ry = min(H·(0.58 − 0.06·o), 640)
```
  920 × 336 → (533.6, 174.7), exactly §3.1; portrait is render 01 turned; a square gets a
  circle of radius 0.55 × side. Past ≈ 1100 wide or ≈ 1100 tall an axis caps at 640 and the
  field becomes a halo around the title instead of wall-to-wall texture. Profile unchanged;
  DRAG_OVER contracts 7 % of the capped radii, and the lattice does not move.
- The field primitive covers only `centre ± 0.9·(rx, ry)` ∩ slab, plus the lens box (pointer
  ± 150) while the pointer is inside — never the whole slab (≈ 70 % less fill at 3840 × 2160).
- Develop halftone (§3.5): pitch `clamp(round(6·sqrt(min(tile_w, tile_h)/300)), 6, 12)`,
  `round(p·s)` px: 6 at 920 × 336, 11 on a full-HD single tile. It samples the resident luma
  preview only.

### 10.5 Labels and collisions
Labels never scale with the window; each picks the roomiest form that fits. A roomier form
returns only when it fits with 8 px to spare; a tighter form takes over as soon as the current
one stops fitting; changes cross-fade 120 ms (reduced motion 80 ms). Fit uses measured text at
the active sizes, never constant widths. Bottom baseline `20 + 2t` above the edge (22 at
t = 1), second line `round(1.2 × body size)` above it (18), inset 20, halo over imagery.
Renders 03, 05, 06, 10 and 13 put single-line baselines 22.5–22.8 above the edge. Renders 07
and 08 put their two-line blocks at 25.5 / 42.0, but they draw 10.7 px mono that the other
renders do not share (§1.2), so the rule stays 22 / 40.

| Label | Forms, roomiest first |
| --- | --- |
| Full label (N ≤ 2, per tile) | 1. one line `name  before → after  −pct` (render 03) · 2. two lines: name (body) over `before → after  −pct` (meta) · 3. name over `after  −pct` · 4. as 3, name middle-truncated to ≥ 10 characters with `…` · 5. `−pct` only · 6. hidden when `w < 40 + width(status)` or `h < line`. Form 1 needs `h ≥ line = round(20 + 2t + body cap + 10)` (43 at t = 1), forms 2–4 `h ≥ line + round(1.2 × body size)` (61). Priority: status > name > sizes |
| Percent (3–100, bottom-centre) | one decision per layout from the reference string, so all tiles match: shown when `w ≥ width("Error") + 12` (≈ 54; `Error` is the widest status the tier can show, so a failed file never touches its seams and the decision never flips when one fails) and `h ≥ 22 + cap + 9` (≈ 41); otherwise hidden on every tile and the slab shows the aggregate label bottom-left (render 07 form: `{N} files` over `before → after  −pct`). Tile state still reads through fill, develop and the queued surface |
| Mosaic aggregate | render 07, bottom-left; hover swaps it for the file (§3.7). The slot's line pairs (aggregate, hovered file) then take the Band forms with their own second line as the widest line: `before → after  −pct` drops to `−pct` alone when it does not fit `w − 40` (returning with 8 px to spare), then L1, then hidden. A message in the slot is one body line, hidden while the slot is shorter than `line` (43 at t = 1) |
| Band | L2 (render 08): `{count} {Group}` over `−pct`, bottom-left, when `w ≥ max(90, widest line + 40)` and `h ≥ 22 + 18 + cap + 14` (≈ 65). L1: one line `{count} {Group}  −pct`, baseline at the band's vertical centre + cap/2, when `h ≥ 30` and it fits `w − 40` (the two-space gap counts only when a percentage shows). Otherwise hidden (counts stay in the filter chips and the a11y tree) |
| Loupe | §10.7 |

- All desktop file geometry and labels live below the title bar. The web view has its
  own corner exclusions for the download and settings controls.
- One bottom-left slot (the slab's; a file label in GROUPED uses its band's) carries, by
  priority: a transient message (§7), then the hovered or touch-scrubbed file (`name` over
  `before → after  −pct`, tiles 3–100 and mosaic squares; back 400 ms after the pointer
  leaves), then the aggregate label — one at a time, 120 ms cross-fade. While a message or
  file label shows, every per-tile, full or band label whose ink box meets the slot's box
  grown 8 above and below and two meta two-space gaps (34 at t = 1) to each side fades out
  (120 ms) and returns after, so no two labels ever overlap at any size and a tile's `−78%`
  on the slot's own baseline never reads as part of the hovered file's line. In IDLE a
  message replaces the hint line; the loupe holds messages until it closes. A message is one
  body line, cut with `…` at `W − 40`. On N ≤ 2 hover adds only the `hairline_2` seam.
- Touch scrubbing moves the hover label bottom-right while the finger is near it (§10.10).

### 10.6 Compartment reflow and screen-edge behaviour
Measurements at t = 1 (heights grow only through their line boxes, §10.10): padding 20 sides,
30 top, 11 bottom; label line 14; label → value 9; value line 20; column gap 45; strip option
gap 20; row gap 20 (tabs use the strip gap); content width `Wc = W − 40`. A strip is
Σ options + 20·(m − 1) wide; a cycling value is as wide as its widest option, so cycling never
moves the row. Which enums are strips is §4's budget; rungs only ever collapse them.

Rows lay out in the measure `Wm = min(Wc, max(880, w_R0))` from the left inset (`w_R0` = the
scope's natural R0 width): at 920 that is the renders, and on wider windows the compartment
keeps the reference composition at the left instead of pulling a header and its controls a
screen apart; the surface and divider still span the window.

Rungs, tried top-down; the first whose rows all fit `Wc` wins; a less compressed rung returns
only when it fits with 8 px to spare:

| Rung | Arrangement |
| --- | --- |
| R0 | header left, params flush right in `Wm`, one row, gap 45, strips by budget (renders 09, 10, 12; global: params on their own row under the tabs header, render 12) |
| R1 | R0 with gap 30 |
| R2 | R1 with enums collapsed to their selected value (click, ←/→, ↑/↓ cycle; §9 vocabulary) |
| R3 | header on its own line, then one row from the left inset, gap 30, strips |
| R4 | R3 with cycles |
| R5 | R3 with params kept in order and split into the fewest rows (enums measured as cycles); a split with a row wider than `Wc` is skipped; in each row the budgeted strips return in param order wherever the row still fits `Wc` with them; of the splits, the one keeping the most strips, then the narrowest widest row, ties to the split whose earlier rows are fuller (as text wraps) |
| R6 | R5 with every label and value capped at `Wc` and middle-truncated (below the minimum width only); always lays out |

- Heights: session/file `84 + 34·[header on own line] + 63·(rows − 1)`; filter scope
  `45 + 39` while render 11's one-line row (§4) fits `Wm`, else `45 +` the session height;
  global `145 + 29·[tabs on own line] + 63·(rows − 1)`. The 145 is render 12's: header rule
  61 below the divider (978 → 1098 render px), then one 84 parameter block to the window edge.
  Session and file 84 match renders 09 and 10 (1098 → 1263 = 165 render px, 1.971 per
  logical px). Height never grows when the window widens. Render-09 content at 920 is R0 at 84; at 920 the images session (strip `INTENSITY`,
  cycling 7-option `FORMAT`) is R0 too (826 wide); a video session (8 params, 930 wide even
  in R2) is R4 at 118.
- Header: title and `Reset`/`Inherit` share one line, the button 20 after the title in every
  rung (renders 09, 10); a long FILE name middle-truncates before the header moves to its own
  line.
  `Apply · {n} files` (§4) ends the param row in R0–R2 (counted in its width) and the header
  line in R3–R6 and in the global scope, so it never adds a row. A row is as wide as its items
  plus one gap between neighbours; header and `Apply` are items only where they share the
  row, so the global scope's natural width is its params alone. The global scope skips R3 and
  R4: its header always has its own line, so they would repeat R1 and R2.
- Global tabs: beside the title → own line under it (+29, `hairline_1` rule below, render
  12) → the run of neighbouring tabs around the active one that fits `Wc − 20 − width(+N)`
  (growing right first, then left), then `+N` (selects the next hidden tab); `Ctrl+Tab`
  cycles all. A roomier form returns only with 8 px to spare.
- Filter row never wraps: input ≥ 160 (placeholder shortens to `Filter…`), then chips by
  count as many as fit, then `+N`.

Presentation is a pure `compartment_plan(window, work_area, mode, H_c)`:
1. Fixed frame — Maximized, FullScreen, Arranged (snapped/tiled), macOS zoomed, the mirror,
   or a size request not honoured within 150 ms (then until the compartment closes) →
   **Inset**: the window keeps its size, the slab becomes `H − H_c` on the structure spring.
2. Otherwise **Grow**, with overflow `o = bottom + H_c − work.bottom`: o ≤ 0 grows down; o > 0
   and `top − o ≥ work.top` grows and moves up by o on the same spring; else the window moves
   to `work.top`, grows to `work.h`, and the remainder is inset.
3. Work area unknown (Wayland): request Grow; any shortfall at the next configure, or no
   configure within 150 ms, is inset.
- Slab floor: an inset never shrinks the slab below `min(H, F)`, `F = max(120, 52 + 2·lb_body)`
  (strip 32 + two-line label block + 20; 120 up to t = 1.5, 138 at t = 2.25), except that it
  yields down to 32 (the strip) when the compartment could not otherwise show its header and
  first param row (a 216 px snapped quarter with global open). Past that the compartment
  pages: the rows that fit, then `+N` (value style, muted) at the end of the last shown row;
  activating it, or keyboard focus moving past the last shown control, pages the next rows
  in. No takeover, no scroll.
- Grow and move ride one structure spring sampled at the predicted present time, applied in
  one atomic call per frame (Windows `SetWindowPos`, macOS `setFrame:display:`, X11
  `XMoveResizeWindow`, Wayland size only), skipped under 1 px, one exact request at rest.
  Size echoes within ±1 px of a request are not user resizes. Reduced motion: jump.
- The UI owns `slab_h`; in Grow the window is `slab_h + H_c`. A user resize that changes the
  height (beyond a ±1 px echo) sets `slab_h = H − H_c`; a width-only resize keeps `slab_h`.
  While the user is resizing, the window height is never driven: a rung change is absorbed by
  the slab, and 150 ms after the last `Resized` the window springs to `slab_h + H_c` through
  the plan above (grow, move up or inset), so narrowing a window with the compartment open
  costs the files no height.
- Close springs the window back to `slab_h` tall, and to the top captured at open unless the
  user moved the window meanwhile (> 1 px).

### 10.7 Loupe at any shape
- Entry starts from the tile's cover transform, so nothing jumps. If cover would keep < 50 %
  of the image area (image and slab aspects differ by > 2×, e.g. a panorama in a portrait
  window), the view springs (structure) to contain-fit on `canvas_base` so the whole image can
  be inspected; otherwise it stays cover. Zoom 1–8× around the pointer (pinch on touch).
- The divider is always vertical (it splits the image, not the window), follows the pointer x,
  ←/→ or the finger, clamped to the image's visible x-range. It spans the image's visible
  height: the full slab in cover, only the image in contain-fit (never across the bars, so it
  cannot cross the bar labels), growing with zoom; the 12 px node stays at the centre of that
  span (`H/2`, the image being centred).
- Labels sit in the bottom corners (right block right-aligned to `W − 20`), first form that
  fits: 1. inline, render 13, when `20 + wL + 45 + wR + 20 ≤ W`; 2. two lines per side,
  `ORIGINAL` over `18.4 MB` and `LIGHTER` over `2.1 MB  −88%  SSIM 94`, when
  `20 + (widest left line) + 30 + wR2 + 20 ≤ W`; 3. right side in three lines, `LIGHTER` / `2.1 MB  −88%` /
  `SSIM 94`. In contain-fit the labels sit on the bars when they fit there (no halo).
- Where the divider crosses a label's line box it breaks for the box + 3 px each side
  (≤ 2 gaps), so it never strikes through numbers.

### 10.8 Live resize, DPI and the swapchain
- Snapping: every layout output is integer px; partitions use `floor(i·L/n + 0.5)`;
  water-filled lengths become cumulative rounded edges ending exactly on the container edge;
  baselines `floor(y_px + 0.5)`; rounded corners and circles are SDF-antialiased, unsnapped.
- Hairline `max(1, floor(s + 0.25))` px: 1 px up to 150 %, 2 px at 175–250 %, 3 px at 300 %
  (0.67–1.14 logical; `round(s)` drew 1.33 logical at 150 %). Dots `round(12·s)` px (§1.4),
  centred on a pixel edge when even and a pixel centre when odd.
- `Resized`: `ui.set_size`, configure only if the physical size differs from the swapchain,
  and render synchronously in the handler (Windows modal size loop, macOS live resize) so the
  content and the window edge move together; sizes that arrive before that frame is presented
  coalesce. Frame pacing is skipped while resizing (a `Resized` within 150 ms). macOS sets
  `presentsWithTransaction` on the CAMetalLayer during live resize. Where a swapchain can be
  anchored top-left (DXGI_SCALING_NONE with a `canvas_base` background, `contentsGravity`
  topLeft), compartment growth configures once at the target height and animates only the
  window.
- `Moved` alone never dirties the frame or configures; the refresh interval is re-read only
  when the monitor handle changes.
- Layout cache key: `(W_px, H_px, s, t, N, groups hash, orientation, R, compact, H_c px,
  permutation generation)`. Per resize frame (O(N ≤ 100) + O(G)): orientation, tier, solver,
  rects, band uniforms, mosaic geometry, label forms (truncation memoised by string and px),
  cover UVs, compartment rung.
- Never touched by a resize: cell buffer, permutation, preview atlas and its copies, luma
  centroids, glyph atlas (sizes are discrete), the field (it is a shader). The adaptive veil
  is keyed by `round(32·ln tile aspect)` and recomputed 150 ms after the resize settles.
- `ScaleFactorChanged` (monitor move, DPI change): accept winit's suggested size (it keeps
  the logical size), clamped to the destination work area; snap without a spring; recompute
  px values, hairline and mosaic pitch; re-rasterise glyphs lazily (LRU evicts the old
  sizes); keep and resample previews (§10.11). One configure, one frame.
- Budgets (p99, reference hardware): CPU layout + build ≤ 1.0 ms with 100 tiles and ≤ 0.3 ms
  for a 1,000,000-cell mosaic; configure ≤ 2 ms; GPU ≤ 1.5 ms at 1080p with 1,000,000 cells;
  every frame ≤ 8.3 ms through a 360 → 1920 width sweep in 2 s, a 920 × 336 → 3840 × 2160
  @150 % maximize and a compartment open.

### 10.9 Platform window management
`WindowMode` is re-derived from the OS on every `Resized`, `ScaleFactorChanged` and debounced
`Moved`, never from Lighter's last request (Win+↑, Snap, a WM or a caption double-click change
it too). A mode change snaps radius, border and layout in the frame the new size arrives;
chrome positions never move.

| Mode | Detected by | Radius | Border | Drag-over rim | Resize band | Compartment |
| --- | --- | --- | --- | --- | --- | --- |
| Normal | default | 10 (Win 11 DWM: 8) | `hairline_1` | border → `primary_ink` | 6 (touch 12) | Grow |
| Arranged | Win `IsWindowArranged` (via `GetProcAddress`; fallback: rect touches the work-area top and bottom ±1 px); macOS frame height ≥ `visibleFrame` − 16; Linux: not detectable, refusal fallback | Win: DWM squares it; macOS 10 | as Normal | as Normal | as Normal | Inset |
| Maximized | `is_maximized()` | 0 (macOS zoom: 10) | none (`DWMWA_COLOR_NONE`) | shader, 1 px inside the edge | none | Inset |
| FullScreen | `fullscreen().is_some()` | 0 | none | shader, as Maximized | none | Inset |

Windows non-client hit testing: a window subclass answers `WM_NCHITTEST` in O(1) from a
snapshot `{size, scale, mode, posture}`: resize edges (Normal/Arranged) → `HTLEFT`…; caption buttons →
`HTCLOSE`/`HTMINBUTTON`/`HTMAXBUTTON`; gear → `HTCLIENT`; remaining title bar (outside full screen) →
`HTCAPTION`; else `HTCLIENT`. `WM_NCLBUTTONDOWN`/`UP` on the caption buttons are consumed (never
`DefWindowProc`, which would paint caption buttons); press shows the glyph, release on the same
button commits. `WM_NCMOUSEMOVE` is forwarded as pointer motion, `TrackMouseEvent(TME_NONCLIENT)`
ends hover, and `CursorLeft` over a non-client part is ignored. This turns on, natively: the
Snap Layouts flyout on maximize and Win+Z, drag-to-edge snap, Aero Shake, caption
double-click, drag-down restore, the system menu (right-click, Alt+Space Move/Size) and touch
and pen move/resize (winit consumes `WM_POINTER`, so client-side `drag_window` cannot start
from touch). Maximized with an auto-hide taskbar insets that edge 2 px in `WM_NCCALCSIZE`.
Press-and-hold feedback is off (`SetWindowFeedbackSetting`). The IDLE whole-slab drag
(> 4 px) stays client-side. macOS and Linux keep client-side hit testing with the same
geometry. The §4 bottom-edge filter zone sits above the resize band: `[H − 12, H − 6)` (touch
`[H − 24, H − 12)`), `[H − 6, H)` when Maximized or FullScreen.

Controls and keys:
- Zoom dot: Windows/Linux maximize ⇄ restore; macOS native full screen like the green light
  (⌥-click zooms). In FullScreen it exits full screen on every platform.
- Full screen: F11 (Windows, Linux), ⌃⌘F (macOS). Esc leaves it only as the last link of the
  Esc chain (compartment → selection → filter → full screen). Never restored at launch.
- Strip double-click follows the OS: Windows native; macOS `AppleActionOnDoubleClick`
  (Maximize/Fill → zoom, Minimize, None; absent → zoom); GNOME
  `action-double-click-titlebar`. Interval and slop come from the OS (`GetDoubleClickTime` +
  `SM_CXDOUBLECLK`, `NSEvent.doubleClickInterval`, GNOME `double-click`), not a fixed 0.5 s.
- Strip right-click: Windows system menu; Wayland `show_window_menu`; elsewhere nothing.
- OS window keys are never intercepted (Alt+Space, Win+arrows, Win+Z, Win+Shift+arrows, the
  macOS Window-menu shortcuts, GNOME Super+arrows, Alt+F7/F8). Space, Enter and arrows act
  only with no Alt/Ctrl/⌘ held.
- macOS menus, built after the first present: app (About, Settings… ⌘,, Hide, Quit), Edit
  (§5), Window (registered with `setWindowsMenu`: Minimize, Zoom, Enter Full Screen, so macOS
  15 adds its tiling items). Automatic window tabbing off.
- Linux: `with_name("lighter", "lighter")` sets the Wayland app_id and X11 `WM_CLASS`, matching
  `StartupWMClass` in `lighter.desktop` (dock grouping, tiling-WM rules). Tiled corners stay 10
  until winit exposes the `xdg_toplevel` tiled states; the compartment uses the refusal
  fallback (§10.6).

Placement memory (`window-state`, `key=value`, ≤ 2 KB, machine-local: `%LOCALAPPDATA%\Lighter`,
`~/Library/Application Support/Lighter`, `$XDG_STATE_HOME/lighter`):
- Keyed by monitor setup (sorted physical size × scale of every monitor; 8 most recent setups).
  Per entry: outer top-left as a logical offset from that monitor's work-area origin, slab
  size (inner size minus compartment growth), maximized. One global line: text zoom (§10.10).
- Written 600 ms after the last user move or resize (never during §10.6 or keyboard-lift
  motion) and on close, off-thread (temp file + rename). Maximized/FullScreen keep the last
  Normal rect; Arranged saves the arranged rect, restored as Normal.
- Launch: the monitor under the pointer; its entry in the current setup, else an entry for the
  same monitor geometry from another setup (size only, centred), else §10.1. A restored rect
  must be ≥ 50 % inside the work area (else centred) and is clamped to it. Placement is applied
  while the window is hidden, so it appears once, in place, at the target DPI. Full screen,
  minimized and compartment growth are never restored. Wayland restores size only.
- After a display change, a window < 50 % inside every work area moves fully into the nearest
  one, size clamped.

### 10.10 Touch, pen and text scaling
Text scale `t = clamp(t_os × z, 1, 3)`:
- `t_os`: Windows `HKCU\Software\Microsoft\Accessibility\TextScaleFactor` / 100 (100–225;
  absent = 1), watched with `RegNotifyChangeKeyValue` on the settings thread (no WinRT); GNOME
  `text-scaling-factor` on the settings thread at start and on focus; macOS and others 1 (KDE
  on X11 already arrives through `s`). Mirror: root font-size / 16.
- `z`: in-app text size, `Ctrl/⌘ + =`/`+` and `−` step 1.0, 1.15, 1.3, 1.5, 1.75, 2.0;
  `Ctrl/⌘+0` resets; each step shows the transient message `Text 130%` (§7); persisted in
  `window-state`. Ctrl+wheel and pinch belong to the loupe.
- Sizes: `s′ = s + (t − 1)·min(s, 16)`, rounded to 0.5, so small text grows fully and display
  text by the body increment (t = 1.5: label 16.5, meta 21, body 22.5, value 24; t = 2.25:
  25, 31.5, 34, 36; halves round up). Line box `lb = round(1.25·s′)`. Anything built from lines grows by
  its line boxes; spacing tokens, the 32 strip, dots, gear, pip, hairlines and field pitch do
  not. A change re-lays out on the structure spring (reduced motion: snap) and never touches
  previews, cells or the OS minimum.

Pointers are `{id, kind: Mouse | Touch | Pen, phase, position}`. Sources: winit
`CursorMoved`/`MouseInput`; `WindowEvent::Touch` (on Windows a `Moved` for an id with no
contact is pen hover); macOS `PinchGesture` and Ctrl+wheel → loupe zoom only. Mouse and pen
hover and behave alike (pen slop 6). Touch has no hover, slop 10, long press 400 ms within the
slop (one `next_wake` deadline, never a polling frame).

| Gesture | IDLE | Tiles | Mosaic | Compartment | Chrome |
| --- | --- | --- | --- | --- | --- |
| Tap | file picker | select → FILE | select square → FILE | activate; tap a value to type | dot or gear on release; sliding off cancels |
| Drag | lens follows the finger | scrub: hover seam + label of the tile under the finger | scrub: rim + file label | scrub values | strip moves the window |
| Long press | — | visual file: loupe while held, divider follows the finger | as drag | — | — |
| Pinch | — | in the loupe: zoom 1–8× about the centroid | — | — | — |

- While the finger is within 120 of the hover label's baseline the label moves bottom-right
  (right-aligned, inset 20). Numeric scrub: one step per 12 px on touch (6 mouse/pen); d px of
  vertical distance from the value divides the rate by `1 + d/40`.
- Targets (visuals unchanged): mouse/pen — dot cells as wide as the pitch (outer cells 8 px
  further out), y 9–43 (34 tall, centred on the chrome line y = 26); gear 40 × 40; text buttons line box × max(line box, 24); strip items
  word + 2 × 10. Touch — every target ≥ 44 × 44, clipped at midlines between neighbours;
  drag-strip hit height 44; resize band 12, corners 24.
- Touch posture: on when Windows `SM_CONVERTIBLESLATEMODE` is 0 or after 3 consecutive touch
  presses, off after 3 mouse presses. It changes only targets, the resize band and the dot gap
  (8 → 16 on the structure spring, pitch 20 → 28, so each 12 px dot owns 28 × 44) — never
  type or other visuals.
- Text entry comes from `Ime::Commit`/`KeyEvent.text` (`set_ime_allowed`, and
  `set_ime_cursor_area` on every caret move), never the first character of `logical_key`.
  Shortcuts match the logical key when it is ASCII, else the physical key (Ctrl+Z works on
  Cyrillic). On Windows the field's AccessKit node gets focus at once (focus bypasses the
  250 ms tree throttle) so the touch keyboard appears; `SetInputScope(IS_NUMBER)` for numbers;
  if the keyboard (`IFrameworkInputPane`) covers the field + 20, the window lifts by the
  overlap through §10.6's move (Inset if it cannot) and drops back when it hides. On touch,
  blur commits a valid value and reverts an invalid one.
- AccessKit bounds update in the frame of every resize, DPI, mode or compartment change, so
  Magnifier and macOS Zoom follow focus and caret. Nothing is hover-only; system cursors only.

### 10.11 Preview sizing policy
ARCHITECTURE §4.7: the UI picks the session's preview long edge `e` from N and the monitor,
never from the window, and passes it as `__preview_px`.
```
T_L    = longest tile edge (px) of §10.2 for N on the work area of the window's monitor
         (N = 1: max(work.w, work.h))
need   = 1.5·T_L                           cover-crop of a 3:2 image without upsampling
budget = min(2048, sqrt(8 Mi px / N))      Σ N·e² ≤ 8 Mi px per session
e      = min(ladder_ceil(need), ladder_floor(budget)),
         ladder 128, 192, 256, 384, 512, 768, 1024, 1536, 2048;  N > 100: no previews
```
| Work area (px) | N = 1 | 2 | 3 | 5 | 10 | 24 | 50 | 100 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1366 × 720, 1280 × 752 | 2048 | 1536 | 1536 | 1024 | 768 | 384 | 384 | 192 |
| ≥ 1920 × 1032 (4K, 8K, portrait, phones) | 2048 | 2048 | 1536 | 1024 | 768 | 512 | 384 | 256 |

- N grows within a session, so `e` only shrinks: it is recomputed when N changes and applies
  to jobs dispatched afterwards; previews that arrive larger are downscaled on insert and
  never re-requested. A resize, maximize, monitor move or DPI change never changes `e`; a tile
  larger than its preview upsamples bilinearly. The next session sizes for the new monitor.
- The UI atlas (R8 luma) keeps each preview at `e` plus ½ and ¼ copies (each ≥ 32 px, +31 %);
  the tile shader picks the level with ≤ 2 texels per pixel and takes a 2 × 2 box (4 taps), so
  nothing shimmers while resizing. Atlas ≤ 4096² (16 MiB), released when no preview is
  resident, so idle RSS is unaffected.
- Core keeps RGBA ≤ 4 B × 8 Mi px = 32 MiB per session, inside `PREVIEW_BUDGET`; its 256 px
  acceptance cap becomes `e` (≤ 2048) and the worker frame cap 2048². Codecs area-average
  pixels they already decoded.
- Mirror: the client sends `screen.width·dpr × screen.height·dpr` at session start; the server
  applies the same formula; texture layers are `e × e`.

### 10.12 Web mirror on phones and tablets
Mode is re-evaluated on every resize:
- **Floating** (fine pointer with hover and a viewport ≥ 600 × 400 CSS px): §9 as is, sized
  `w = min(920, vw − 40)`, `h = clamp(round(w·336/920), 200, vh − 40 − H_c)`; `+` fills
  `(vw − 40) × (vh − 40)`.
- **Page** (`(hover: none) and (pointer: coarse)`, or a viewport < 600 wide or < 400 tall):
  the slab is the page — `position: fixed; inset: 0; height: 100dvh` (fallback `100vh`),
  radius 0, no border, no shadow, `theme-color` `#141415`. Previews and mosaic run edge to edge
  under notches and the home indicator; text and controls stay inside
  `max(20, env(safe-area-inset-*) + 9)` per edge; the chrome centre line sits at
  `env(safe-area-inset-top) + 26` (26 is the desktop chrome line). Of the three dots only × remains (glyph always shown, only while a session
  exists); the gear keeps the line's right end with `Download`/`Save` left of it. On
  `(hover: none)` devices the IDLE hint reads `Choose files` (a tap opens the picker; drops
  still work). §10.2–§10.7 apply unchanged: a portrait phone gets Portrait flow, a landscape
  phone the strip.
- The compartment in Page mode is always Inset: a bottom sheet with
  `padding-bottom: max(20px, env(safe-area-inset-bottom) + 9px)`, ≤ 60 % of
  `visualViewport.height`, `+N` paging beyond (§10.6). Both modes use the §10.6 rungs
  (`data-rung`).
- Viewport meta: `width=device-width, initial-scale=1, viewport-fit=cover,
  interactive-widget=resizes-visual`.
- Inputs are ≥ 16 px (iOS zooms the page for smaller; the token input is 14 today). Token:
  `autocapitalize="none" autocorrect="off" spellcheck="false" enterkeyhint="go"`; numbers
  `inputmode="decimal" enterkeyhint="done"`; ByteSize and filter `inputmode="text"`, no
  autocapitalize/autocorrect/spellcheck, `enterkeyhint="done"`.
- On-screen keyboard: layout never resizes for it. While a field is focused, `visualViewport`
  resize/scroll translates the slab (transform only, no canvas resize) so 20 px below the
  field stay visible; released on blur.
- Touch: stage `touch-action: pinch-zoom` (one-finger drags are ours; page pinch-zoom stays
  for accessibility), `none` while the loupe is open; no text selection, callout or tap
  highlight on the stage; `contextmenu` prevented on the stage; `overscroll-behavior: none` on
  html and body; gestures per §10.10 keyed on `pointerType`; every `:hover` rule inside
  `@media (hover: hover)`; coarse targets ≥ 44 by padding and negative margins.
- Text scale: CSS sizes in rem (15 px = 0.9375rem), `-webkit-text-size-adjust: 100%`; `t` =
  root font-size / 16 feeds the canvas label metrics.
- Pixels: backing store from `ResizeObserver` `devicePixelContentBoxSize` (exact at DPR 1.25,
  2.625…), fallback `round(css × dpr)`; DPR-only changes via the re-armed `matchMedia`
  resolution query; §10.8 hairline.
- Files: tapping IDLE opens `<input type=file multiple>` with `image/heic,image/heif` in
  `accept`; the folder affordance is hidden on touch; where `navigator.canShare({files})`
  holds, export reads `Save · 2.1 MB` and opens the share sheet, else it downloads.
- Rotation, Split View and Slide Over are plain resizes.

### 10.13 Acceptance matrix
`render_states` (desktop) and the mirror's layout tests render or lay out every state at every
size, at scales 1, 1.25, 1.5, 1.75, 2, 2.5, 3 and text scales 1, 1.5, 2.25.
- Sizes (logical): 920 × 336 (pixel asserts against renders 01–13: 09–11 as the 336 slab over
  the 84 compartment; 12 region by region with its compartment aligned on its divider, §10
  invariant 5; the gear's 20 × 20 box masked, §1.4; text compared by baseline, left edge and
  colour, §1.2), 360 × 200, 360 × 640, 420 × 900, 426 × 216 (Arranged), 560 × 220,
  560 × 1000, 427 × 672, 640 × 336, 683 × 360, 800 × 800, 853 × 912, 960 × 553, 480 × 829,
  1080 × 936, 600 × 600, 400 × 900, 336 × 920, 1280 × 720, 1600 × 200, 2560 × 360,
  1920 × 1040, 1920 × 1080, 3440 × 1440, 2560 × 1440 (= 3840 × 2160 px at 150 %), 3840 × 2160,
  7680 × 2160, 7680 × 4320 (s 3, performance and the §10.1 texture clamp); below the minimum
  200 × 120, 40 × 1900, 1900 × 40; mirror 390 × 844, 844 × 390 (Page), 1024 × 1366 and
  1180 × 820 (Page, touch), 1280 × 720 (Floating). Text scale 3 joins for totality only.
- States: IDLE, DRAG_OVER (empty and over N = 10 and 1,000,000), N = 1, 2, 3, 5, 10, 11, 24,
  64, 100 (images, docs, audio, mixed; one Error and one Optimal tile in 1, 10, 24 and 100),
  101, 1,000, 10,000, 1,000,000, GROUPED with 2, 7 and 100 groups (Other merge at 360 × 200),
  every compartment scope (session for images — 7-option `FORMAT` — docs and video; file;
  filter + session with chips and `+N`; global with all 7 tabs) including Inset paging,
  SPLIT_LOUPE with a landscape and a portrait image (cover and contain-fit), a transient
  message over IDLE, N = 1, 10, 100, a mosaic and GROUPED, a tile hover label over N = 10,
  every `WindowMode`, touch posture.

Expected grids (tiles per row, top to bottom):

| Slab | N → rows |
| --- | --- |
| 920 × 336 | 2→[2]; 3..10→[N]; 11→[11]; 13→[7,6]; 23→[12,11]; 24→[12,12]; 25→[13,12]; 37→[13,12,12]; 50→[17,17,16]; 64→[22,21,21]; 99→[25,25,25,24]; 100→[25]×4 |
| 560 × 220 | 10→[10]; 11→[6,5]; 24→[12,12]; 64→[16]×4; 100→[20]×5 |
| 360 × 200 | 5→[5]; 6→[3,3]; 10→[5,5]; 24→[8]×3; 100→[15,15,14,14,14,14,14]; every N ≤ 100 feasible |
| 400 × 900 | 2→[1,1]; 5→[1]×5; 8→[1]×8; 10→[2]×5; 24→[2]×12; 64→[4]×16; 100→[5]×20 |
| 336 × 920 | 10→[1]×10; 24→[2]×12 (the fixed point transposed) |
| 600 × 600 | 2→[2]; 3→[2,1]; 4→[2,2]; 9→[3]×3; 25→[5]×5; 100→[10]×10 |
| 427 × 672 | 5→[2,2,1]; 10→[2]×5; 24→[3]×8; 100→[7]×10,[6]×5 |
| 1920 × 1040 | 6→[3,3]; 24→[8]×3; 100→[17]×4,[16]×2 |
| 1600 × 200, 2560 × 360 | 24→[24]; 100→[50,50] |
| 360 × 640, 560 × 1000 | 3→[1]×3; 6→[2]×3; 10→[2]×5; 11→[3],[2]×4; 24→[3]×8; 100→[6]×15,[5]×2 |
| 420 × 900, 390 × 844 | 6→[1]×6; 10→[2]×5; 11→[2]×4,[1]×3; 13→[2]×6,[1]; 24→[3]×8; 64→[4]×16; 100→[5]×20 |
| 800 × 800 | 2→[2]; 3→[2,1]; 5→[3,2]; 10→[4,3,3]; 24→[5]×4,[4]; 64→[8]×8; 100→[10]×10 |
| 1280 × 720, 1920 × 1080, 2560 × 1440 | 3→[3]; 5→[5]; 6→[3,3]; 10→[5,5]; 11→[6,5]; 24→[8]×3; 64→[13]×4,[12]; 100→[17]×4,[16]×2 |
| 3440 × 1440 | 6→[6]; 10→[5,5]; 24→[12,12]; 64→[16]×4; 100→[20]×5 |
| 7680 × 2160 | 10→[10]; 13→[13]; 24→[12,12]; 64→[22,21,21]; 100→[34,33,33] |
| 844 × 390 | 6→[6]; 10→[5,5]; 24→[8]×3; 64→[16]×4; 100→[20]×5 |
| 1024 × 1366 | 4→[2,2]; 5→[2,2,1]; 11→[3]×3,[2]; 24→[4]×6; 100→[8]×9,[7]×4 |
| 200 × 120 | every N without a feasible R → compact mosaic |

Mosaic: §10.3 values in both orders, plus (s = 1 unless noted) 920 × 336: 1,000 → p 17,
minor 19, major 53; 360 × 200: 1,000 → p 8; 1,000,000 → p 6, k 506; 420 × 900 row-major:
101 → p 60, minor 7, major 15; 1,000,000 → p 6, minor 70, k 96; 1920 × 1080: 1,000,000 → p 6,
k 18; 2560 × 1440 at s 1.5: 1,000,000 → 9 px, gutter 2, k 10; 3440 × 1440: 1,000,000 → p 2,
k 1, no gutter; 7680 × 2160: 1,000,000 → p 4, k 1. Preview edges: §10.11 table. Compartment
plan: top 600, slab 336, `H_c` 84, work bottom 1032 → grow only; top 700 → shifts to 612 and
returns to 700 on close; maximized 1920 × 1032 → slab 948. Compartment rungs (t = 1): images
session at 920 → R0, 826 wide, 84; at 560 → R4, 118; at 360 → R5 (`INTENSITY` strip alone,
then `MAX SIZE`, `FORMAT`, `METADATA`), 181, window 381; video session at 920 → R4, 118; at
560 → R5 (`INTENSITY` strip, `MAX SIZE`, `OUTPUT` / `METADATA`, `CODEC`, `CRF`, `HARDWARE`,
`AUDIO`), 181; global at 920 → R0, tabs beside the
title, 145; at 360 → tabs on their own line `[All] Images Docs Video +4`, R5 (`INTENSITY`,
`MAX SIZE` / `OUTPUT` strip, `METADATA`), 237; global in a 426 × 216 Arranged window → Inset,
R2 in one row, `H_c` 174, slab 42 (the floor's exception); at 1920 the R0 row ends at
x = 900 (`Wm` = 880).

Properties: tiles cover the slab exactly with no gap or overlap at every scale; rows differ by
≤ 1 with short rows last; any resize path ending at 920 × 336 with 24 files gives [12,12];
alternating ±2 px for 12 steps at any size changes no layout, orientation, label form or rung,
the 24 px tile edge included;
solver and mosaic at (W, H) and (H, W) are transposes apart from tie-breaks; no label meets a
chrome zone, another label (transient and hover labels included) or the 20 px inset; no
percent label, `Error` included, is wider than its tile − 12; compartment height never grows
with width and no row exceeds `Wm`; the loupe divider never leaves the image rect; desktop
and mirror agree exactly on the shared fixtures (the mirror's parity test never skips; label
forms, rungs and tabs are compared on injected widths, not shaped text); §10.8 frame budgets
hold.

## 11. Application icon and mark

One mark everywhere Lighter appears outside its window, drawn by one piece of code:
`crates/lighter-shell-win/src/art.rs` rasterizes it per pixel size (never scaled, so every dot
centre is on a pixel corner) and writes the SVG files from the same geometry.
`cargo test -p lighter-shell-win --test brand` fails when an SVG drifts;
`LIGHTER_BLESS=1` rewrites them.

- **Mark**: a 3 × 3 halftone. Pitch `⌊5·extent/16⌋` (≥ 3), centred; the bottom-left dot has
  radius 0.4 pitch and each diagonal step towards the top-right loses 0.2 of it (1, 0.8, 0.6,
  0.4, 0.2), so the top-right dot carries a twenty-fifth of the bottom-left's ink. The steep
  taper is the identity: at 16 px a gentler one reads as a generic 3 × 3 "apps" grid. The
  largest dot stays a pixel clear of the edge at 16 px.
- **Application icon**: the mark in `primary_ink` on a `canvas_base` plate (inset `size/16`,
  corner radius 0.22 of its width), the mark 0.62 of the plate wide, and a 1 px rim `#44444A`
  (one logical pixel at every scale). The rim is brighter than `hairline_1` so the plate keeps
  an edge on dark taskbars, docks and panels; on light surfaces the dark plate carries it.
- **Menu glyph**: the bare mark in the menu's text colour, so it sits with the system's own
  monochrome verbs: `primary_ink` in dark menus, `canvas_base` in light ones; in a contrast
  theme `COLOR_MENUTEXT` picks the ink. Finder gets a template image (Finder tints it); GNOME
  gets the symbolic icon (`#2e3436`, recoloured by the theme).

| Where | What | Source |
| --- | --- | --- |
| Explorer, Windows 11 top-level menu | menu glyph 16-48 px, picked per theme in `GetIcon` | `lighter_shell_ext.dll` groups 101/102 |
| Explorer, classic menu ("Show more options") | the same glyph via the handler; the verb's `Icon` value names the dark-ink group | same |
| `lighter.exe`, `lighter-app.exe`, both workers | application icon 16-256 px (DIB below 48, PNG from 48: 27.7 KB), VERSIONINFO, manifest | `crates/lighter-cli/build/winres.rs` |
| App window, taskbar, Alt+Tab | small and large sizes loaded exactly (`SM_CXSMICON`, `SM_CXICON`) | `platform::app_icons` |
| Start menu and desktop shortcuts, Apps list | the executable's icon | MSI (DISTRIBUTION W5) |
| Notifications (Windows) | `lighter.ico` registered with the AppUserModelID | `lighter shell install` |
| Sparse package logos | application icon at 44/50/150 × 1/2/4 | `lighter-shell-win::assets` |
| Finder Quick Action | `LighterTemplate.png` 18 pt (1x, 2x), `NSIconName` | `lighter shell install` |
| macOS Dock, Finder, About panel | `Lighter.icns` 16-1024 | DISTRIBUTION W6 |
| Linux launchers, X11 taskbar | `hicolor/scalable/apps/lighter.svg`; `_NET_WM_ICON` 64 px | packages; `build.rs` |
| Nautilus, Nemo, KDE, Thunar menus | `lighter-symbolic` / `lighter` | `packaging/linux` |
| Web mirror tab | `favicon.svg` (plate on a 32 grid) | `crates/lighter-server/web` |
| README, release notes, social preview | `docs/brand/` | `docs/brand/README.md` |
