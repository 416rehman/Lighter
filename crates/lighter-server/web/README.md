# `lighter serve` web mirror

Static assets for the page served at `GET /` (ARCHITECTURE.md §10, spec §9.2). The page is the
desktop slab in a browser: the same tokens, motion, layouts and labels as `lighter-ui`
(docs/DESIGN.md, "Web mirror" section). No framework, no bundler, no CDN, no third-party code; the
only network traffic is same-origin `/api/v1/*` and `/assets/*`.

## Files to embed

Embed every file below with `include_bytes!`/`include_str!` and serve it at the path shown,
relative to the mount point (normally `/`). All are UTF-8 text except the fonts.

| Served path | Source | `Content-Type` |
|---|---|---|
| `/`, `/index.html` | `index.html` | `text/html; charset=utf-8` |
| `/app.css` | `app.css` | `text/css; charset=utf-8` |
| `/app.js` | `app.js` | `text/javascript; charset=utf-8` |
| `/js/*.js` (23 modules) | `js/` | `text/javascript; charset=utf-8` |
| `/shaders/field.wgsl`, `tiles.wgsl`, `mosaic.wgsl` | `shaders/` | `text/wgsl; charset=utf-8` |
| `/assets/Inter-Variable.woff2` | `assets/fonts/Inter-Variable.woff2` (repo root) | `font/woff2` |
| `/assets/JetBrainsMono-Variable.woff2` | `assets/fonts/JetBrainsMono-Variable.woff2` (repo root) | `font/woff2` |

`test/` and this README are not served. Modules are ES modules (`type="module"`), so `.js` must
not be served as `text/plain` or the browser refuses them. Fonts (from `app.css` and the
`index.html` preloads) and shaders (fetched once at startup, relative to `app.js`) use relative
URLs; the API is called at absolute `/api/v1/...` paths. Only the chosen renderer loads:
`js/render-gpu.js` and the shaders with WebGPU, `js/render-2d.js` without it. `js/loupe-view.js`
and `js/loupe.js` load the first time the loupe opens, and `js/quality-worker.js` (with
`js/ssimulacra2.js`) runs as a module worker the first time a loupe pair needs a score the server
did not send.

Suggested headers: `Cache-Control: no-cache` (contents change with the binary) and

```
Content-Security-Policy: default-src 'self'; connect-src 'self'; img-src 'self' blob: data:;
  style-src 'self'; media-src 'self' blob:; script-src 'self'; font-src 'self';
  worker-src 'self' blob:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'
X-Content-Type-Options: nosniff
Referrer-Policy: no-referrer
```

`connect-src 'self'` covers the same-origin WebSocket in current browsers. `media-src blob:` lets
the page decode one frame of a video it holds (previews, the loupe). No inline script or style is
used.

## API the page uses

Everything below is under `/api/v1`. Errors are JSON `{ "error": "<message>" }`; the page shows
the message. `401` on any route makes the page ask for the token (see Auth).

### `GET /schema`

A JSON Schema whose top-level `properties` are keyed by scope id, generated from the registry:

```jsonc
{
  "properties": {
    "all":    { "x-lighter-scope": "all",   "properties": { "intensity": {…}, "max_size": {…}, "metadata": {…} } },
    "images": { "x-lighter-scope": "group", "x-lighter-index": 0, "title": "Images",
                "x-lighter-tint": [0.16, 0.17, 0.19], "x-lighter-extensions": ["png", "jpg"],
                "properties": { … } },
    "png":    { "x-lighter-scope": "codec", "x-lighter-group": "images", "x-lighter-extensions": ["png"],
                "properties": { "format": { "enum": ["auto", "webp", "avif"], "x-lighter-labels": ["Auto", "WebP", "AVIF"] } } }
  }
}
```

- Parameter schemas use `type` (`string` + `enum`, `integer`, `number`, `boolean`), `default`,
  `minimum`, `maximum`, `multipleOf`, `title`, `description`. Byte sizes add
  `"x-lighter-kind": "byte_size"` (value in bytes, `null` = off); numbers may add `"x-lighter-unit"`.
- `default` must be the effective global default for this server, because the web page cannot
  write global defaults; it only sends session and file overrides.
- `x-lighter-index` is the group id used in cell bits 0–7. `x-lighter-extensions` lets the page
  skip unsupported files before uploading (omit it to accept everything).
- `output` is hidden: the server always returns bytes, never writes beside the original.
- A `{ common, groups, codecs }` document is also accepted.

### `POST /compress` (one file)

Multipart, parts in this order: optional `config` (JSON, scoped like the schema:
`{ "all": {…}, "images": {…}, "png": {…} }`), optional `overrides` (`{ "0": { "max_size": 1000000 } }`),
then one `file`. The response streams the output with `Content-Disposition` (output name),
`X-Lighter-Original-Bytes`, `X-Lighter-Compressed-Bytes`, `X-Lighter-Savings-Pct`, `X-Lighter-Result`, and
`X-Lighter-Ssimulacra2` when the engine scored the result (the loupe's `SSIM`). `422` for
validation errors. The page shows upload progress from the request body. `X-Lighter-Result`
is `done` when the engine produced a result or `optimal` when it kept the original. A resize,
crop or trim can produce a larger result. Save the returned bytes in that case too.

### `POST /sessions` (two or more files)

Same parts as `/compress` (`config`, `overrides` keyed by file index), then an optional
`screen` part (`{ "width", "height" }`, the monitor in device px), then one `file` part per file
in index order; answers `{ "id": "…" }` as soon as the files are accepted. The server sizes
the session's `__preview_px` from `screen` and the file count with DESIGN.md §10.11 (the same
value the page then sends as `?edge=`).

### `WS /sessions/:id`

1. First message, text JSON header:
   `{ "v": 1, "id": "…", "count": N, "groups": [{ "index": 0, "key": "images", "name": "Images", "count": 500 }] }`.
2. Binary frames of packed `CellUpdate`s (`{ index: u32 LE, packed: u32 LE }`, frame length a
   multiple of 8, ARCHITECTURE §5): first a full snapshot in **one** binary message, then deltas.
   The page applies them straight into its cell buffer and uploads changed 16 KB pages to the
   GPU. The snapshot restates cells, so it starts no completion pulses and its decay bits are
   ignored; a cell that turns Done or Final in a later delta pulses (the page starts the pulse
   when the server sends decay 0).
3. Text messages the page also understands:
   - `{ "type": "totals", "in", "in_done", "out_done", "groups": [{ "index", "in", "in_done", "out_done" }] }`
     at most 4 Hz, for sessions over 100 files (byte totals for the labels without per-file sizes).
   - `{ "type": "results", "items": [[index, out_bytes, "output name", ssimulacra2 | null], …] }` for
     sessions of up to 100 files, so per-file sizes are exact; the score feeds the loupe.
   - `{ "type": "end" }` when every file is final. The page then reads the summary.
4. An unsupported file is reported as state 3 (Final) with value 255 (Error).
5. Auth failure: close with code `4401` (or `1008`). The page reconnects with backoff on other
   closes and resumes from the next snapshot.

### `GET /sessions/:id` (summary)

```jsonc
{ "id": "…", "count": 600, "settled": false, "done": 540, "errors": 2,
  "in": 412600000, "in_done": 380000000, "out": 89400000,
  "archive": "/api/v1/sessions/…/archive",          // present when a zip is offered
  "removed": [17, 18],                               // present when the page removed files
  "groups": [{ "index": 0, "id": "images", "name": "Images", "count": 500, "in": …, "in_done": …, "out_done": … }],
  "files": [{ "index": 0, "name": "hero.png", "group": 0, "in": 1300000, "out": 150500,
              "output": "hero.webp", "state": 2, "error": null, "ssim": 93.8 }] }   // `files` only for ≤ 100 files
```

`count` counts every uploaded file, removed ones included; the totals, `done` and `errors` leave
removed files out, so `settled` (every file final) is what says the session is finished.

### Other routes

| Route | Use |
|---|---|
| `GET /sessions/:id/files?from=&limit=` | `{ "files": [ same shape as summary.files ] }`; names for hover labels in large sessions (pages of 64). |
| `GET /sessions/:id/files/:index` | The output, with `Content-Disposition`. |
| `GET /sessions/:id/files/:index/original` | The uploaded original, for the loupe's left half after a reload (the page uses its own copy while it has one). |
| `PUT /sessions/:id/removed` | JSON `{ "files": [indices] }`, the whole set of files the page removed with `Delete` (`[]` after undo). Removed files leave the totals, `done` and the archive and come back with undo; nothing is deleted. `400` for a malformed body, `422` for an index outside the session. |
| `GET /sessions/:id/files/:index/preview?edge=N` | Optional. `application/vnd.lighter.rgba` (u16 LE width, u16 LE height, RGBA8), `application/vnd.lighter.peaks` (256 bytes of waveform peaks), `application/json` `{ "width_pt", "height_pt" }` for pages, or any `image/*`. `edge` is the session's preview long edge, which the page computes with DESIGN.md §10.11 from the file count and `screen.width·dpr × screen.height·dpr` (2048 for one file down to 192–256 for 100), the same `__preview_px` the `screen` part gives; answer with at most that. Smaller is fine; anything larger is area-averaged on arrival. The page asks once a file is Active, and once more when it is Done if the first answer was `404`/`501`/`204`; in between it decodes its own copy of images, video and audio. Previews are requested only for sessions of ≤ 100 files, one at a time, each given 15 s. |
| `GET /sessions/:id/archive` | Optional zip of every output (store method is fine). Enables "Download all". Without it the page offers per-file downloads. |
| `POST /sessions/:id/apply` | Optional. JSON `{ "config": {…}, "overrides": { "<index>": {…} }, "files": "all" \| [indices] }`: re-run those files with new settings; cells stream on the same socket. Without it the page re-runs changed files one by one through `/compress` while it still holds them. |
| `DELETE /sessions/:id` | Optional. Cancel; used when the page clears a running session. |
| `GET /about` | `{ "name", "version", "target", "license", "releases", "notices" }` for the About tab; `notices` is `"/notices.txt"` or `null` when this install has no notices file. |

`GET /notices.txt` (outside `/api`, no token: it is public licence text) serves the install's
`THIRD_PARTY_NOTICES.txt` as `text/plain`, or `404` in a development build without it.

## Auth

With `--auth-token`, every `/api/*` request needs `Authorization: Bearer <token>`.

- On the first `401` the page shows an inline "Access token" field on the slab (no browser
  prompt), retries the request when the field is submitted, and keeps the token in
  `sessionStorage` (`lighter.token`) for this tab. A rejected token is cleared and the field
  says "Token rejected".
- Browsers cannot set headers on a WebSocket. The page offers two subprotocols:
  `["lighter.v1", "lighter.bearer.<base64url(UTF-8 token), unpadded>"]`. The server
  constant-time compares the decoded token and must echo `lighter.v1` in
  `Sec-WebSocket-Protocol` (never the bearer entry). Subprotocols are not logged by proxies the
  way query strings are, and the token never appears in a URL, history or `Referer`.
- Without a token the socket is opened with no subprotocol.
- Downloads: without a token they are plain links (the browser streams them to disk); with a
  token they go through `fetch` so the header travels, then save from a blob.

## Behaviour notes for the server

- **Add files** beside the gear opens the picker without clearing the existing selection or edits.
- The settings panel keeps a draft. Dragging a number, typing or switching tabs sends no
  compression requests. When the draft affects existing files, **Apply** shows how many it
  affects and waits for the current jobs to finish. **Discard** restores the last applied
  settings. Changes that affect no existing files take effect for future drops immediately.
- Applying a draft submits each affected batch once. The browser retains the previous result
  of a single upload if the replacement fails. A rejected change can be corrected and retried.
- A completed file's settings show its output name under **Result**. Click the name or
  **Download** to save that file. The adjacent **+** opens the result as a local input.
  The browser waits for **Apply** before uploading it. It fetches missing result names
  in pages of 64 for large sessions. A failed or unsupported file has no download action. Hover over a shortened
  error to read the full message.
- Hover over **Apply** or focus it with the keyboard for a summary. Resolution presets
  update the same width, height and mode controls as manual edits.
- Select any setting label to read what it does. Resize controls keep their positions
  across modes. Percent enables Scale, while Fit and Crop enable Width and Height. A
  video trim warns about re-encoding and omitted subtitles before Apply.
- **Max size** accepts an absolute size such as `2 MB` or a whole percentage from `1%`
  to `100%`. Enter `60%` to target 60% of each original file. The page sends the percentage
  as a string so the server can calculate a separate target for each file. Arrow keys and
  scrubbing adjust percentages by one point. Shift with an arrow steps by ten points.
- 1 file → `/compress`; 2 or more → `/sessions` + socket. Files dropped while a session runs
  start a new batch; the slab shows all batches together.
- Sessions of this tab are remembered in `sessionStorage` (`lighter.sessions`) and reattached
  after a reload via the summary and the socket.
- Rendering is event-driven: a frame is requested only while something moves, so an idle or
  finished page costs nothing, and a busy server is never competing with it. The overlay text
  (download label, upload line, settings header) follows session events at most 4× a second
  and has no timer of its own.

## Layout modes (DESIGN.md §9, §10.12)

The page re-decides its mode on every resize (`<html data-mode>`):

- **Floating** — a fine pointer with hover and a viewport of at least 600 × 400 CSS px: the slab
  floats centred at `min(920, vw − 40)` wide, `clamp(round(w·336/920), 200, vh − 40 − H_c)`
  tall, with a shadow; the compartment grows it downward and the slab moves up only when the
  page would overflow.
- **Page** — `(hover: none) and (pointer: coarse)`, or a viewport under 600 × 400: the slab is
  the page (`position: fixed; inset: 0; 100dvh`), previews and the mosaic run under notches,
  text and controls stay inside `max(20, env(safe-area-inset-*) + 9)`, only × (while a session
  exists) and the gear remain in the chrome, and the compartment is a bottom sheet of at most
  60 % of the visual viewport whose rows page behind `+N`.

Both modes use the same tile solver, mosaic, labels and compartment rungs (`data-rung` R0–R6 on
the compartment, from widths measured in the live fonts). Text sizes are `rem`, so the reader's
text size scales labels and controls (`t` = root font size / 16); a compartment header that
outgrows its own line at large text wraps Reset / Inherit / Download under the title. The viewport meta is
`width=device-width, initial-scale=1, viewport-fit=cover, interactive-widget=resizes-visual`:
the on-screen keyboard never resizes the layout; while a field has focus the slab translates so
20 px below the field stay visible.

Pointers are handled by `pointerType`: mouse and pen hover; touch has no hover, a tap acts
(slop: touch 10, pen 6, mouse 4), a drag scrubs the tile or square under the finger with its
label (moved to the bottom-right while the finger is near it), a 400 ms press peeks the label in
place, and a second finger leaves pinch-zoom to the browser. Numeric values scrub one step per
12 px on touch (6 with mouse or pen), slower the further the pointer is from the value. On
`(hover: none)` devices the IDLE hint reads `Choose files`, the folder picker is not offered,
and where `navigator.canShare({ files })` holds a finished single file reads `Save · 2.1 MB`
and opens the share sheet instead of downloading.

## Rendering

- WebGPU when available (low-power adapter, one render pass: mosaic instanced draw, tiles,
  dot field); Canvas 2D otherwise. `?renderer=2d` forces the fallback for testing.
  `document.documentElement.dataset.renderer` reports which one is active.
- A lost WebGPU device (driver reset, GPU switch, sleep) gets one fresh device; if that one is
  lost too the page continues on Canvas 2D. A display or zoom change resizes the canvas to the
  new `devicePixelRatio`; a zero-sized stage draws nothing.
- Preview textures: one `e × e` R8 layer per visible file at the session's §10.11 edge `e`,
  which only shrinks while the session grows and never follows the window; released above
  100 files and when the slab empties.
- The IDLE dot field draws only its ellipse's bounding box (and the lens box around the
  pointer); the title and hint knock it out through a distance field of their glyphs (counters
  filled), rebuilt only when the strings, title size or text scale change.
- Tile previews keep `e`, ½ and ¼ levels; the shader picks the one with at most 2 texels per
  pixel and box-filters it, so resizing never shimmers.
- The mosaic geometry and per-square folding match `lighter-ui` (`layout.rs::mosaic_geometry`,
  `shaders/mosaic.wgsl` reduce): 6 px aggregated squares once 2 px squares cannot hold every file.

## Keyboard

`Ctrl/⌘+O` open files (`Ctrl/⌘+Shift+O`, or Shift+click on the slab with a mouse, for a folder) ·
`Ctrl/⌘+,` settings (the last tab, About, has the version, licence, notices and releases) ·
`Ctrl/⌘+K` / `Ctrl/⌘+F` filter (or click the 6 px band along the stage's bottom edge; type to
light matching types and match file names, `↑/↓` cycle matches, `Enter` opens the match's
settings) · `Space` hold the loupe over the hovered or selected image or video (`←/→` move the
divider, Shift for bigger steps, the wheel zooms 1–8× about the pointer; touch: long press, pinch)
· `Ctrl/⌘+S` download the selected file, or everything when nothing is selected · `Delete` remove
the selected file or group from the session (never from disk) · `Ctrl/⌘+Z` undo a clear or a
removal · `Ctrl/⌘+Shift+Z` (or `Ctrl+Y`) redo · `Ctrl/⌘+A` session settings for all files ·
`Esc` one step back: settings → selection → filter → full slab · arrows / `Home` / `End` move the
selection on the slab · `Enter` download the selected file (`Enter`/`Space` on the empty slab open
the picker) · in settings: `←/→` cycle options, `↑/↓` step numbers, `Enter` to type a value,
`Delete` or Alt+click to inherit.
Paste (Ctrl/⌘+V) adds clipboard files or raw SVG, XML, JSON and JSONL. Raw text is sent to
the configured Lighter server as a UTF-8 file named Clipboard.svg, Clipboard.xml,
Clipboard.json or Clipboard.jsonl. Download the result as with any other upload. A pasted
image returns to the clipboard when the result is PNG and the browser permits it.
For a local path, drop the file itself or click to browse. Pasting a path never reads a file or
sends the path to the server. Pasting into a text field edits that field as usual.

Messages (`Cleared · Ctrl+Z restores`, `Reconnecting…`, `Connection lost`) take the bottom-left
label slot for 2.4 s (the IDLE hint line when the slab is empty, held while the loupe is open);
the live region reads them too. There is no status bar.

## Tests

```
node --test crates/lighter-server/web/test/*.test.mjs
node crates/lighter-server/web/test/probe/settings.mjs
```

The second command runs a headless browser against a local test server using Node 22 or newer.
It checks single uploads and sessions of 2 and 101 files, including edits, failed retries,
discarding changes, and the downloaded file names and bytes. Set `LIGHTER_PROBE_BROWSER` to
the Chrome, Chromium or Edge executable if the probe cannot locate it.

The first command needs only Node. The tests cover cell decoding and frames, byte and percent formatting, the
§10.2 tile solver (the §10.13 grids, exact cover, O(1) hit test, path independence, ±2 px
jitter, transposition), §10.3 mosaic and bands (Other merge), title steps, label forms, the
glyph distance field, the §3.4 waveform layout, Floating/Page decisions and slab sizes,
the §10.6 rungs and tabs
(the documented 920, 560, 426 and 360 examples, 8 px hysteresis), schema normalisation and
value parsing (with the filter's codec scope), session totals, dirty pages and snapshot pulses,
the bearer subprotocol, `Content-Disposition` parsing, the §10.11 preview edge, downsampling,
crop and veil. `removal.test.mjs` covers removing and restoring files (server index mapping,
parked entries, remaps, totals); `history.test.mjs` the undo and redo stack; `loupe.test.mjs` the
split loupe's cover fit, divider, zoom and label forms; `filter.test.mjs` type counts, fuzzy
matching, chip rows and the placeholder; `ssimulacra2.test.mjs` the page's SSIMULACRA2 (identical
images score 100, more distortion scores lower); `contrast.test.mjs` the closed colour set, text
colours and their WCAG ratios on canvas and compartment.
`test/fixtures.test.mjs` checks exact parity with the desktop: grids, resize sequences and
width walks (row hysteresis), tile rectangles, mosaic geometry, band edges, field radii, title
size, window and baselines, halftone pitch, text sizes, hairlines, preview edges, tile and
square hit tests and arrow-key neighbours, middle truncation, label block heights, full, band,
percent and slot label forms with the chrome hand-off, chrome zones, and the compartment's slab
floor, heights, rungs and tabs. Label forms, rungs and tabs are replayed on injected widths, so
they compare decision logic rather than font shaping. The data is
`crates/lighter-ui/tests/fixtures/layout_fixtures.json` (written by `cargo test -p lighter-ui
--test layout_tables`); the test fails if the file is missing.
