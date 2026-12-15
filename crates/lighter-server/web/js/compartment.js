// Build settings from the schema. A dot marks a local override.
// Measure text in the browser so the controls fit the active font and scale.
// Choose the layout that fits the available width.
// The +N button reveals rows that do not fit.

import { displayValue, parseValue, stepValue, validateValue } from './schema.js';
import { DONE, stateOf } from './cells.js';
import { formatBytes, formatCount, formatFiles, DOT, truncateMiddle, truncateMiddleChars } from './format.js';
import { chooseRung, chooseTabs, R6, TABS_BESIDE, GAP_WIDE } from './rungs.js';
import { typeCounts, matchTypes, matchFiles, chipRow, chipText, placeholder, CHIP_GAP, PLACEHOLDER_MIN } from './filter.js';

const STAGGER = 24;
const STRIP_GAP = 20;
const RESULT_ACTION_WIDTH = 44;
/** Pointer travel per number step: mouse and pen 6, touch 12; byte rungs need more. */
const SCRUB_PX = { mouse: 6, pen: 6, touch: 12 };
const BYTE_SCRUB = 14 / 6;
/** Vertical distance from the value slows the scrub: rate ÷ (1 + d/40). */
const SCRUB_FALLOFF = 40;
const SLOP = { mouse: 3, pen: 6, touch: 10 };
const GUIDE = {
  intensity: 'Intensity sets the quality preset. Lossless preserves pixels and samples. Balanced aims for no visible or audible change. Aggressive favors smaller files and can reduce quality.',
  max_size: 'Enter any size (for example 5 MB or 500 KB), any whole percent (1% to 100% of each original), or Off. Results can exceed the target. Some formats can reduce quality or dimensions even with Lossless. Leave it off to preserve lossless quality.',
  resize: 'Percent scales both dimensions. Fit keeps the whole image inside the box. Crop fills the box from the center. Smaller only prevents enlargement.',
  resize_percent: 'Percent mode scales width and height together. Enter 50% for half of each side. To enlarge an image, switch Smaller only off.',
  resize_width: 'Width of the box in pixels. Fit keeps the image inside the box. Crop fills the box and trims the edges.',
  resize_height: 'Height of the box in pixels. Fit keeps the image inside the box. Crop fills the box and trims the edges.',
  smaller_only: 'Keeps images at or below their original pixel dimensions. Percent stops at 100%. Crop keeps the requested shape but may produce a smaller image.',
  metadata: 'Strip removes details such as GPS location, comments and editing history. Keep retains supported tags. Image color profiles are preserved.',
  trim_start: 'Keep the part starting at this position in seconds. Off starts at the beginning. Use 1.5 to skip the first second and a half.',
  trim_end: 'Stop at this position in seconds from the beginning. Start 2 and end 5 keep three seconds. Off keeps the rest.',
  bitrate: 'Sets the data rate for lossy stereo audio. Higher rates use more space and can improve sound. Lighter adjusts the rate for other channel layouts.',
  audio: 'Auto keeps efficient soundtracks or encodes AAC or Opus as needed. Copy keeps compatible streams. Mute removes audio.',
  codec: 'H.265 balances size and playback support. H.264 works on older devices. AV1 takes longer to encode and needs a newer player. WebM uses AV1.',
  hardware: 'Auto tries the graphics processor for faster encoding and falls back to the CPU. Off always uses the CPU, which can produce smaller files.',
  crf: 'Lower numbers give higher picture quality and larger files. Balanced starts at 24 and Aggressive at 28. Set a value to override the preset.',
  dpi: 'Target resolution for high-resolution images in documents. Lower values save more space. Lossless leaves the resolution unchanged.',
  archive: 'Keep recompresses the existing archive format. Zstd converts tar archives to .tar.zst for readers that support it.',
  streams: 'Flate works in all PDF readers. Brotli can make a smaller PDF but requires a reader with PDF 2.0 Brotli support.',
  paths: 'Simplify removes redundant points and straightens nearly straight SVG segments. Keep preserves the path geometry.',
  precision: 'Controls coordinate rounding in SVG files. More decimal places retain finer details and usually make larger files.',
};
const FORMAT_GUIDE = {
  images: 'Auto keeps most formats and converts BMP to PNG and HEIC to AVIF. GIF uses up to 256 colors per frame. PNG and WebP can preserve animation.',
  audio: 'Auto chooses a codec based on quality and size. Keep uses the source format. Choose a specific format for compatibility with your player.',
  font: 'Auto converts WOFF to WOFF2. Desktop converts web fonts to TTF or OTF.',
};
const RESIZE = ['resize', 'resize_percent', 'resize_width', 'resize_height', 'smaller_only'];
const RESOLUTIONS = [
  ['480p', 854, 480], ['720p', 1280, 720], ['1080p', 1920, 1080],
  ['1440p', 2560, 1440], ['4K', 3840, 2160], ['Square', 1080, 1080], ['Portrait', 1080, 1920],
];

function description(param, tier) {
  if (tier.codec === 'gif' && (param.key === 'trim_start' || param.key === 'trim_end')) return param.help;
  if (param.key === 'format') return FORMAT_GUIDE[tier.codec] || FORMAT_GUIDE[tier.group] || param.help;
  return Object.hasOwn(GUIDE, param.key) ? GUIDE[param.key] : param.help;
}
const MARK = ' •';
const MORE_REFERENCE = '+00';
const ABOUT = 'about';
/** `Copied` replaces the version for 1.2 s, then crossfades back. */
const COPIED_MS = 1200;
/** An ERROR value is cut with `…` past this width; the whole message is its tooltip. */
const ERROR_MAX = 420;
/** Leave 6 px between the colon and its value. */
const PAIR_GAP = 6;
/** Filename matching waits this long after a keystroke on very large sessions. */
const MATCH_DEBOUNCE_MS = 80;
const MATCH_DEBOUNCE_FROM = 20000;

function el(tag, className, text) {
  const e = document.createElement(tag);
  if (className) e.className = className;
  if (text !== undefined) e.textContent = text;
  return e;
}

/** Text widths in the live fonts, from an offscreen copy of the compartment's text styles. */
class Ruler {
  constructor() {
    this.root = el('div', 'ruler');
    this.root.setAttribute('aria-hidden', 'true');
    document.body.append(this.root);
    this.cache = new Map();
    this.key = '';
  }

  width(text, className) {
    const key = `${getComputedStyle(document.documentElement).fontSize}|${document.fonts?.status}`;
    if (key !== this.key) {
      this.key = key;
      this.cache.clear();
    }
    const k = `${className}\n${text}`;
    let w = this.cache.get(k);
    if (w === undefined) {
      const span = el('span', className, text);
      this.root.append(span);
      w = span.getBoundingClientRect().width;
      span.remove();
      this.cache.set(k, w);
    }
    return w;
  }

  /** `text` middle-truncated with `…` to fit `room` px. */
  fit(text, className, room) {
    return truncateMiddle(text, room, (s) => this.width(s, className));
  }
}

export class Compartment {
  /**
   * `scope` shapes: { type: 'tabs', tab: 'all' | groupId } (gear), { type: 'group', group, index }
   * (a band), { type: 'file', index } (a tile or square).
   */
  constructor({ root, schema, overrides, session, onResize, onChange, onApply, onDiscard, onDownload, onUseResult, onClose, onFilter, onPick, motion }) {
    this.root = root;
    this.schema = schema;
    this.overrides = overrides;
    this.session = session;
    this.onChange = onChange;
    this.onResize = onResize;
    this.onDownload = onDownload;
    this.onUseResult = onUseResult;
    this.onClose = onClose;
    this.onFilter = onFilter; // ({ query, types, matches, current }) while the filter row is open
    this.onPick = onPick; // (index): Enter on a filename match
    this.motion = motion;
    this.scope = null;
    this.pending = 0;
    this.applying = false;
    this.helpKey = null;
    this.about = null; // GET /api/v1/about, for the About tab
    this.copyLine = () => ''; // the bug-report line VERSION copies
    this.copiedUntil = 0;
    this.filter = { query: '', matches: [], current: -1, page: 0 };
    this.typesKey = '';
    this.types = [];
    this.measured = 0;
    this.room = Infinity; // Rows that do not fit move to another page.
    this.minimum = 0; // height with the header and one row: what the room must at least give
    this.insets = { left: 20, right: 20 }; // Page mode: the safe area
    this.page = 0; // first row shown
    this.rung = null;
    this.tabsForm = null;
    this.ruler = new Ruler();
    this.head = root.querySelector('.c-head');
    this.line = root.querySelector('.c-line');
    this.title = root.querySelector('.c-title');
    this.tabs = root.querySelector('.c-tabs');
    this.reset = root.querySelector('.c-reset');
    this.download = root.querySelector('.c-download');
    this.actions = root.querySelector('.c-actions');
    this.discard = root.querySelector('.c-discard');
    this.apply = root.querySelector('.c-apply');
    this.params = root.querySelector('.c-params');
    this.resetState = this.#action(this.reset, 'reset', () => this.#clearScope());
    this.applyState = this.#action(this.apply, 'apply', onApply);
    this.discardState = this.#action(this.discard, 'discard', onDiscard);
    this.download.addEventListener('click', () => this.scope?.type === 'file' && this.onDownload(this.scope.index));
    this.#buildFilterRow();
    root.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && !e.target.matches('input')) {
        e.stopPropagation();
        if (this.tooltip) this.#hideTip();
        else this.onClose();
      }
    });
  }

  get open() {
    return this.scope !== null;
  }

  /** Height the slab must make room for. */
  get height() {
    return this.scope ? this.measured : 0;
  }

  /** Natural height of the current content (the box itself is animating). */
  measure() {
    if (!this.scope) return;
    const style = this.root.style;
    const was = style.height;
    const previous = this.measured;
    style.height = 'auto';
    this.measured = this.root.offsetHeight;
    style.height = was;
    if (previous !== this.measured) this.onResize();
  }

  /**
   * The room changed (resize, keyboard, mode): re-plan only when it changes what shows. The
   * on-screen keyboard opening for a typed value is such a change, so a value being typed or
   * scrubbed keeps its control; finishing it re-plans with the latest room and width.
   */
  setRoom(room) {
    const r = Math.max(0, Math.floor(room));
    if (r === this.room) return;
    this.room = r;
    if (this.scope && !this.#busy()) this.render();
  }

  /** The slab width changed: the rung may change. */
  relayout() {
    if (this.scope && !this.#busy()) this.render();
  }

  /** A value is being typed or scrubbed: rebuilding the controls now would drop it. */
  #busy() {
    return !!this.root.querySelector('.edit, .scrubbing');
  }

  show(scope) {
    const same = this.scope && JSON.stringify(scope) === JSON.stringify(this.scope);
    if (!same) {
      this.page = 0;
      this.helpKey = null;
      if (!this.scope || this.scope.type !== scope.type) {
        this.rung = null;
        this.tabsForm = null;
      }
    }
    this.scope = scope;
    this.root.inert = false;
    this.render(!same);
    // Reopening the filter lights what its query and chip still match.
    if (scope.type === 'filter') this.#emitFilter();
  }

  hide() {
    this.#hideTip();
    this.scope = null;
    this.root.inert = true;
  }

  /** A new session starts with its own draft settings. */
  forget() {
    this.pending = 0;
    this.applying = false;
    this.filter = { query: '', matches: [], current: -1, page: 0 };
    this.input.value = '';
    this.typesKey = '';
  }

  /** Tier the controls write to, plus the group/codec context for resolving inheritance. */
  #tier() {
    const s = this.scope;
    if (s.type === 'tabs') return s.tab === 'all' ? { type: 'all' } : s.tab === ABOUT ? { type: ABOUT } : { type: 'group', group: s.tab };
    if (s.type === 'group') return { type: 'group', group: s.group };
    if (s.type === 'filter') {
      const codec = s.codec ? this.schema.codec(s.codec) : null;
      return codec ? { type: 'codec', codec: codec.id, group: codec.group } : { type: 'all' };
    }
    const g = this.schema.groupByIndex(this.session.cells[s.index] & 0xff);
    const codec = this.schema.codecForName(this.session.names[s.index] || '');
    return { type: 'file', index: s.index, group: g?.id, codec: codec?.id };
  }

  #affected() {
    const s = this.scope;
    if (s.type === 'file') return 1;
    const tier = this.#tier();
    if (tier.type === ABOUT) return 0;
    if (tier.type === 'all') return this.session.count;
    if (tier.type === 'codec') return this.#typeList().find((t) => t.id === tier.codec)?.count ?? 0;
    const g = this.schema.group(tier.group);
    return g ? this.session.gCount[g.index] : 0;
  }

  /** Header only (counts, Download), without rebuilding controls that may have focus. */
  refresh() {
    if (!this.scope) return;
    // Files arriving change the chips' counts and order.
    if (this.scope.type === 'filter' && `${this.session.structure}|${this.session.count}` !== this.typesKey) this.#renderFilter(this.#wc());
    const before = this.#headerText();
    this.#header(this.#tier());
    // A header that changed width (a count, Download appearing) may change the rung.
    // Never while a value is being typed or scrubbed.
    if (this.#headerText() !== before && !this.#busy()) this.render();
    else this.measure();
  }

  #headerText() {
    return [this.title.dataset.text, this.download.hidden, this.download.title, this.apply.textContent,
      this.actions.hidden, this.reset.getAttribute('aria-disabled'), this.reset.hidden, this.#errorText()].join('|');
  }

  /** A failed file's message (FILE scope), or ''. */
  #errorText() {
    const s = this.scope;
    if (s?.type !== 'file') return '';
    const v = this.session.cells[s.index];
    return ((v >>> 8) & 3) === 3 && ((v >>> 11) & 0xff) === 255 ? this.session.messages[s.index] || 'Failed' : '';
  }

  /** Only session settings and tabs show an expanded list of choices. */
  #list(tier) {
    const s = this.scope;
    this.trimHint = '';
    if (tier.type === ABOUT) return this.#aboutItems().map((info) => ({ info }));
    const scope =
      s.type === 'file'
        ? { type: 'file', group: tier.group, codec: tier.codec }
        : tier.type === 'all'
          ? { type: 'all' }
          : tier.type === 'codec'
            ? { type: 'codec', codec: tier.codec }
            : { type: 'group', group: tier.group };
    const params = this.schema.paramsFor(scope);
    const container = params.find(({ param }) => param.key === 'video_format')?.param;
    const format = container?.slugs[this.overrides.effective(container, tier)];
    const audioOnly = ['mp3', 'wav', 'flac'].includes(format);
    const resize = params.find(({ param }) => param.key === 'resize')?.param;
    const mode = resize ? this.overrides.effective(resize, tier) : null;
    const list = [];
    const trim = [];
    const dimensions = [];
    for (const { param } of params) {
      if ((audioOnly || format === 'gif') && ['audio', 'codec', 'crf', 'hardware'].includes(param.key)) continue;
      if ((format === 'avi' || format === 'webm') && param.key === 'codec') continue;
      const item = { param, strip: false };
      if (resize && RESIZE.includes(param.key)) {
        if (audioOnly) continue;
        item.resize = true;
        if (param.key === 'resize_percent') item.disabled = mode !== 1;
        if (param.key === 'resize_width' || param.key === 'resize_height') item.disabled = mode !== 2 && mode !== 3;
        if (param.key === 'smaller_only') item.disabled = mode === 0;
        dimensions.push(item);
      } else if (param.key === 'trim_start') trim.unshift(item);
      else if (param.key === 'trim_end') trim.push(item);
      else list.push(item);
    }
    list.push(...trim, ...dimensions.sort((a, b) => RESIZE.indexOf(a.param.key) - RESIZE.indexOf(b.param.key)));
    this.trimHint = '';
    if (format === 'gif') {
      this.trimHint = 'Silent looping GIF. Up to 10 minutes. Short clips play more smoothly.';
    } else if (trim.some(({ param }) => this.overrides.effective(param, tier) > 0)) {
      this.trimHint = tier.group === 'video' && !audioOnly
        ? 'Cut times are seconds from the start. Video trims re-encode picture and sound and omit subtitles. Use Balanced or Aggressive and set Audio to Auto.'
        : 'Cut times are seconds from the start. Leave End off to keep the rest of the file.';
    }
    if (s.type !== 'file') {
      const first = list.find((p) => !p.resize && p.param.kind === 'enum' && p.param.options.length <= 4);
      if (first) first.strip = true;
    }
    const error = this.#errorText();
    if (error) list.unshift({ info: { key: 'error', label: 'Error', text: error, tone: 'ink', max: ERROR_MAX } });
    if (s.type === 'file' && !this.download.hidden) {
      const name = this.session.outputNames[s.index];
      const done = stateOf(this.session.cells[s.index]) === DONE;
      const ready = this.session.batchOf(s.index)?.phase === 'ready';
      if (name) list.unshift({ info: {
        key: 'result', label: ready ? 'Ready' : done ? 'Result' : 'Unchanged', text: name, tone: 'ink', max: 210,
        name: `Download ${name}`, action: () => this.onDownload(s.index),
        reuse: done && (!this.schema.knowsExtensions || this.schema.codecForName(name)) ? () => this.onUseResult(s.index) : null,
      } });
    }
    return list;
  }

  /**
   * The About row: VERSION copies the bug-report line, LICENSE reads, NOTICES and
   * RELEASES open pages. NOTICES is absent when this build has no notices file.
   */
  #aboutItems() {
    const a = this.about;
    const copied = performance.now() < this.copiedUntil;
    const items = [
      {
        key: 'version',
        label: 'Version',
        text: copied ? 'Copied' : a ? a.version : '···',
        width: a ? Math.max(this.ruler.width(a.version, 'value mono'), this.ruler.width('Copied', 'value mono')) : undefined,
        mono: true,
        tone: 'ink',
        name: 'Copy version',
        action: a ? () => this.#copyVersion() : null,
      },
      { key: 'license', label: 'License', text: a ? a.license : '···', tone: 'ink' },
    ];
    if (a?.notices) items.push({ key: 'notices', label: 'Notices', text: 'Open', tone: 'muted', name: 'Open third-party notices', href: a.notices });
    if (a?.releases) items.push({ key: 'releases', label: 'Releases', text: 'Open', tone: 'muted', name: 'Open releases page', href: a.releases });
    return items;
  }

  async #copyVersion() {
    const line = this.copyLine();
    try {
      await navigator.clipboard.writeText(line);
    } catch {
      return;
    }
    this.copiedUntil = performance.now() + COPIED_MS;
    this.#swapVersion();
    setTimeout(() => this.#swapVersion(), COPIED_MS);
  }

  /** `Copied` ↔ the version with the 120 ms crossfade, without rebuilding the row. */
  #swapVersion() {
    const v = this.params.querySelector('.param[data-key="version"] .text');
    if (!v || !this.about) return;
    const text = performance.now() < this.copiedUntil ? 'Copied' : this.about.version;
    v.classList.add('swap');
    setTimeout(() => {
      v.textContent = text;
      v.classList.remove('swap');
    }, this.motion() ? 120 : 0);
  }

  /** Widths of a read-only or action item, as #measureParam's. */
  #measureInfo(info) {
    const r = this.ruler;
    const natural = info.width ?? r.width(info.text, info.mono ? 'value mono' : 'value');
    const action = info.reuse ? RESULT_ACTION_WIDTH : 0;
    const value = info.max ? Math.min(info.max, natural) : natural;
    return { label: r.width(info.label, 'label'), value: value + action, strip: null };
  }

  /** A read-only value (primary) or an action (muted text button), in the parameter grammar. */
  #info(info, widths, room) {
    const col = el('div', 'param info');
    col.dataset.key = info.key;
    const label = el('div', 'label', info.label);
    label.id = `p-${info.key}-label`;
    col.append(label);
    const cls = `value ${info.tone === 'ink' ? 'explicit' : 'inherited'}${info.mono ? ' mono' : ''}`;
    let v;
    if (info.href) {
      v = el('a', `${cls} link`);
      v.href = info.href;
      v.target = '_blank';
      v.rel = 'noopener noreferrer';
    } else if (info.action) {
      v = el('button', cls);
      v.type = 'button';
      v.addEventListener('click', info.action);
    } else {
      v = el('div', `${cls} read`);
    }
    if (info.name) v.setAttribute('aria-label', info.name);
    else v.setAttribute('aria-labelledby', label.id);
    const text = el('span', 'text', info.text);
    if (info.key === 'result') {
      const space = room - (info.reuse ? RESULT_ACTION_WIDTH : 0);
      text.textContent = this.ruler.fit(info.text, 'value', Math.min(space, info.max));
      v.title = info.text;
    } else if (info.max) {
      text.style.maxWidth = `${Math.ceil(Math.min(room, widths.value))}px`;
      text.classList.add('cut');
      if (widths.value < this.ruler.width(info.text, 'value')) v.title = info.text;
    } else if (info.width) {
      text.style.minWidth = `${Math.ceil(info.width)}px`;
    }
    v.append(text);
    if (info.reuse) {
      const line = el('div', 'result-line');
      const add = el('button', 'use-result', '+');
      add.type = 'button';
      add.setAttribute('aria-label', 'Use result');
      add.title = 'Edit this copy in Lighter';
      add.addEventListener('click', info.reuse);
      line.append(v, add);
      col.append(line);
    } else col.append(v);
    return col;
  }

  /**
   * Reserve the width of the widest choice to keep controls in place as values change.
   * Also measure the complete row of choices when the control can expand.
   * Leave the expanded width unset for all other controls.
   */
  #measureParam(param, tier, strip, resize = false) {
    const r = this.ruler;
    const value = this.overrides.effective(param, tier);
    const mark = resize || this.overrides.isExplicit(tier, param.key) ? r.width(MARK, 'value mark') : 0;
    const label = r.width(controlLabel(param, tier), 'label');
    let cycle;
    let stripW = null;
    if (param.kind === 'enum') {
      const widths = param.options.map((o) => r.width(o, 'value'));
      cycle = Math.max(...widths) + mark;
      if (strip) stripW = widths.reduce((a, w) => a + w, 0) + STRIP_GAP * (widths.length - 1) + mark;
    } else if (param.kind === 'bool') {
      cycle = Math.max(r.width('On', 'value'), r.width('Off', 'value')) + mark;
    } else {
      cycle = r.width(displayValue(param, value), 'value mono') + mark;
      if (resize && Number.isFinite(param.max)) cycle = Math.max(cycle, r.width(displayValue(param, param.max), 'value mono') + mark);
    }
    return { label, value: cycle, strip: stripW };
  }

  render(animate = false) {
    const s = this.scope;
    if (!s) return;
    const tier = this.#tier();
    const tabsScope = s.type === 'tabs';
    this.root.dataset.scope = s.type;
    this.#header(tier);

    const list = this.#list(tier);
    const widths = list.map(({ param, strip, info, resize }) => (info ? this.#measureInfo(info) : this.#measureParam(param, tier, strip, resize)));
    const resizeFrom = list.findIndex((item) => item.resize);
    const grouped = resizeFrom >= 0;
    const reserve = grouped && this.session.count > 0;
    this.actions.classList.toggle('reserved', reserve);
    const widestApply = reserve ? `Apply ${DOT} ${formatFiles(this.session.count)}` : this.apply.textContent;
    this.apply.style.minWidth = reserve ? `${Math.ceil(this.ruler.width(widestApply, 'c-apply'))}px` : '';
    const wc = Math.max(0, (this.root.parentElement?.clientWidth || 0) - this.insets.left - this.insets.right);
    const header = this.#headerWidth();
    const apply = this.pending || reserve ? this.ruler.width(widestApply, 'c-apply') + STRIP_GAP + this.ruler.width(this.discard.textContent, 'c-discard') : null;
    const reserved = reserve ? STRIP_GAP + apply : 0;
    const filterScope = s.type === 'filter';
    this.filterRow.hidden = !filterScope;
    if (filterScope) {
      // The filter row spans the inset width whatever measure the session rows take.
      this.filterRow.style.width = `${Math.floor(wc)}px`;
      this.#renderFilter(wc);
    }
    if (filterScope && !grouped && this.#oneLine(list, widths, header.width, apply, wc)) {
      this.#renderOneLine(list, tier, wc, animate);
      return;
    }
    this.root.classList.remove('oneline');
    const scope = { scope: tabsScope || grouped ? 'global' : s.type === 'file' ? 'file' : 'session',
      header: header.width, apply, params: grouped ? widths.slice(0, resizeFrom) : widths };
    const plan = chooseRung(scope, wc, this.rung);
    if (grouped) {
      // Give resize one row of its own, split independently on phones. Disabled dimensions
      // keep their columns so changing the mode leaves the pointer on the same control.
      const size = chooseRung({ ...scope, params: widths.slice(resizeFrom) }, wc);
      plan.rows.push(...size.rows.map(({ from, to }) => ({ from: from + resizeFrom, to: to + resizeFrom, size })));
      plan.columns.push(...size.columns);
      plan.strips.push(...size.strips);
    }
    this.rung = plan.rung;
    this.root.dataset.rung = String(plan.rung);
    this.root.classList.toggle('inline', !plan.headerLine);
    // The rung is planned with at most ten characters of a FILE name; the measure still grows to
    // the row's natural width with the whole name, up to Wc, so wide windows show it uncut (whole
    // pixels plus the name's one pixel of slack below).
    const measure =
      header.name && !plan.headerLine ? Math.min(wc, Math.max(plan.measure, Math.ceil(plan.width - header.name.width + header.name.full) + 1)) : plan.measure;
    this.root.style.setProperty('--wm', `${Math.floor(measure)}px`);
    this.root.style.setProperty('--gap', `${plan.gap}px`);

    // The FILE name takes the room the header line leaves it (middle-truncated). On a line
    // of its own too narrow for ten characters of it (large text on a phone), the name takes the
    // whole line and Inherit / Download wrap under it rather than the name vanishing. One pixel of
    // slack keeps sub-pixel text widths from wrapping a line that measured as fitting.
    if (header.name) {
      const rowW = plan.headerLine ? 0 : plan.width - header.width;
      let room = (plan.headerLine ? wc - reserved : measure - rowW) - (header.width - header.name.width);
      if (plan.headerLine && room < header.name.width) room = wc - header.prefix;
      const shown = this.ruler.fit(header.name.text, 'label c-name', Math.max(0, room - 1));
      if (this.nameEl && this.nameEl.textContent !== shown) this.nameEl.textContent = shown;
      this.nameEl.title = shown === header.name.text ? '' : header.name.text;
    }
    if (tabsScope) this.#renderTabs(wc, header.width + (apply ? STRIP_GAP + apply : 0));
    else {
      this.tabs.textContent = '';
      this.tabsForm = null;
    }

    const focused = this.params.contains(document.activeElement) ? document.activeElement.closest('.param')?.dataset.key : null;
    this.params.textContent = '';
    const rows = plan.rows.map((row) => {
      const div = el('div', 'c-prow');
      if (row.size) {
        div.classList.add('resize-row');
        div.style.setProperty('--gap', `${row.size.gap}px`);
        if (row.from === resizeFrom) {
          div.classList.add('resize-first');
          this.#resolutions(div, list, tier);
        }
      }
      for (let i = row.from; i < row.to; i += 1) {
        const { param, info, disabled } = list[i];
        const truncate = (row.size || plan).rung === R6 ? wc : 0;
        const col = info ? this.#info(info, widths[i], wc) : this.#control(param, tier, plan.strips[i], widths[i], truncate);
        if (row.size) col.style.width = `${plan.columns[i]}px`;
        if (disabled) {
          col.classList.add('inactive');
          const value = col.querySelector('.value');
          value.disabled = true;
          if (param.kind === 'number') value.querySelector('.text').textContent = '—';
        }
        if (animate && this.motion()) {
          col.style.animationDelay = `${i * STAGGER}ms`;
          col.classList.add('enter');
        }
        div.append(col);
      }
      this.params.append(div);
      return div;
    });
    this.#finishControls(plan.headerLine ? this.line : rows.at(-1), list, tier);
    this.#paginate(rows, list);
    this.measure();
    if (focused) this.params.querySelector(`.param[data-key="${focused}"] .value, .param[data-key="${focused}"] [aria-checked="true"]`)?.focus();
  }

  /**
   * Render 11's one-line session row under the filter: header + Reset left, `LABEL: value`
   * pairs right, 45 apart with a 14 px hairline_3 rule centred in each gap, every enum cycling.
   */
  #oneLine(list, widths, header, apply, wc) {
    if (list.some((p) => p.info)) return false;
    const colon = this.ruler.width(':', 'label');
    const pairs = widths.reduce((a, w) => a + w.label + colon + PAIR_GAP + w.value, 0) + GAP_WIDE * Math.max(0, list.length - 1);
    return header + GAP_WIDE + pairs + (apply ? GAP_WIDE + apply : 0) <= wc;
  }

  #renderOneLine(list, tier, wc, animate) {
    this.root.classList.add('oneline');
    this.root.classList.add('inline');
    this.root.dataset.rung = '0';
    this.root.style.setProperty('--wm', `${Math.floor(wc)}px`);
    this.root.style.setProperty('--gap', `${GAP_WIDE}px`);
    this.tabs.textContent = '';
    this.params.textContent = '';
    const row = el('div', 'c-prow');
    list.forEach(({ param }, i) => {
      const widths = this.#measureParam(param, tier, false);
      const col = this.#control(param, tier, false, widths, 0);
      col.classList.add('pair');
      if (animate && this.motion()) {
        col.style.animationDelay = `${i * STAGGER}ms`;
        col.classList.add('enter');
      }
      row.append(col);
    });
    this.params.append(row);
    this.#finishControls(row, list, tier);
    this.measure();
    this.minimum = this.measured;
  }

  #resolutions(div, list, tier) {
    const get = (key) => list.find((item) => item.param?.key === key)?.param;
    const mode = get('resize');
    const width = get('resize_width');
    const height = get('resize_height');
    if (!mode || !width || !height) return;
    const current = (param) => this.overrides.effective(param, tier);
    const group = el('div', 'resolutions');
    group.setAttribute('role', 'group');
    group.setAttribute('aria-label', 'Resolution');
    group.append(el('span', 'label', 'Resolution'));
    for (const [name, w, h] of RESOLUTIONS) {
      const crop = w <= h || current(mode) === 3;
      const button = el('button', 'resolution', name);
      button.type = 'button';
      button.title = `${crop ? 'Crop' : 'Fit'} ${w} × ${h} px`;
      button.setAttribute('aria-pressed', String(current(mode) >= 2 && current(width) === w && current(height) === h));
      button.addEventListener('click', () => {
        this.overrides.set(tier, mode.key, crop ? 3 : 2);
        this.overrides.set(tier, width.key, w);
        this.overrides.set(tier, height.key, h);
        this.#changed();
        this.params.querySelector('.resolution[aria-pressed="true"]')?.focus({ preventScroll: true });
      });
      group.append(button);
    }
    div.append(group);
  }

  #finishControls(row, list, tier) {
    (this.pending || this.actions.classList.contains('reserved') ? row : this.root).append(this.actions);
    const param = list.find((item) => item.param?.key === this.helpKey)?.param;
    const help = param && description(param, tier);
    if (help || this.trimHint) {
      const guide = el('div', 'c-guide', [help, this.trimHint].filter(Boolean).join(' '));
      guide.id = 'setting-help';
      this.params.append(guide);
    }
  }

  // ---- filter row ----------------------------------------------------------------

  #buildFilterRow() {
    this.filterRow = el('div', 'c-filter');
    this.filterRow.hidden = true;
    this.input = el('input', 'f-input');
    this.input.type = 'text';
    this.input.setAttribute('aria-label', 'Filter files by type or name');
    this.input.setAttribute('role', 'combobox');
    this.input.setAttribute('aria-autocomplete', 'list');
    this.input.setAttribute('aria-expanded', 'false');
    this.input.autocomplete = 'off';
    this.input.spellcheck = false;
    this.input.setAttribute('autocapitalize', 'none');
    this.input.setAttribute('autocorrect', 'off');
    this.input.setAttribute('enterkeyhint', 'done');
    this.input.inputMode = 'text';
    this.chips = el('div', 'f-chips');
    this.chips.setAttribute('role', 'toolbar');
    this.chips.setAttribute('aria-label', 'File types');
    this.filterRow.append(this.input, this.chips);
    this.root.prepend(this.filterRow);
    let timer = 0;
    this.input.addEventListener('input', () => {
      this.filter.query = this.input.value;
      this.filter.page = 0;
      clearTimeout(timer);
      const run = () => {
        this.#match();
        if (this.scope?.type === 'filter') this.#renderFilter(this.#wc());
      };
      if (this.session.count >= MATCH_DEBOUNCE_FROM) timer = setTimeout(run, MATCH_DEBOUNCE_MS);
      else run();
    });
    this.input.addEventListener('keydown', (e) => {
      const f = this.filter;
      if ((e.key === 'ArrowDown' || e.key === 'ArrowUp') && f.matches.length > 0) {
        e.preventDefault();
        const n = f.matches.length;
        f.current = (f.current + (e.key === 'ArrowDown' ? 1 : -1) + n) % n;
        this.#emitFilter();
      } else if (e.key === 'Enter' && f.current >= 0) {
        e.preventDefault();
        this.onPick?.(f.matches[f.current].index);
      }
    });
  }

  #wc() {
    return Math.max(0, (this.root.parentElement?.clientWidth || 0) - this.insets.left - this.insets.right);
  }

  /** Types in this session, recounted only when its files change. */
  #typeList() {
    const key = `${this.session.structure}|${this.session.count}`;
    if (key !== this.typesKey) {
      this.typesKey = key;
      this.types = typeCounts(this.session.names, this.session.count, this.schema);
    }
    return this.types;
  }

  /** Recompute filename matches for the query and tell the app what to light up. */
  #match() {
    const f = this.filter;
    f.matches = matchFiles(f.query, this.session.names, this.session.count);
    f.current = f.matches.length > 0 ? 0 : -1;
    this.#emitFilter();
  }

  #emitFilter() {
    const f = this.filter;
    const q = f.query.trim();
    const selected = this.scope?.type === 'filter' ? this.scope.codec : null;
    const lit = q ? matchTypes(this.#typeList(), q).map((t) => t.id) : [];
    if (selected && !lit.includes(selected)) lit.push(selected);
    this.input.setAttribute('aria-expanded', String(f.matches.length > 0));
    this.onFilter?.({ query: q, types: lit, matches: f.matches, current: f.current >= 0 ? f.matches[f.current].index : -1 });
  }

  /** Chips that fit beside the input (top five by count, the selected first, then `+N`). */
  #renderFilter(wc) {
    const types = this.#typeList();
    const selected = this.scope.codec || null;
    const shownTypes = [...matchTypes(types, this.filter.query)];
    // The selected chip stays first whatever the query narrows the rest to.
    const sel = selected && !shownTypes.some((t) => t.id === selected) ? types.find((t) => t.id === selected) : null;
    if (sel) shownTypes.unshift(sel);
    const r = this.ruler;
    // The chips may take what leaves the input its 160 px placeholder width (or 40 % of a narrow row).
    const room = Math.max(0, wc - Math.min(PLACEHOLDER_MIN, wc * 0.4) - GAP_WIDE);
    const row = chipRow(shownTypes, {
      selected,
      page: this.filter.page,
      room,
      width: (t) => r.width(chipText(t), 'tab'),
      more: (n) => r.width(`+${n}`, 'tab'),
    });
    this.chips.textContent = '';
    let used = 0;
    for (const t of row.shown) {
      const b = el('button', 'tab chip', chipText(t));
      b.type = 'button';
      b.setAttribute('aria-pressed', String(t.id === selected));
      b.setAttribute('aria-label', `${t.name}, ${formatCount(t.count)} ${t.count === 1 ? 'file' : 'files'}`);
      b.addEventListener('click', () => {
        this.filter.page = 0;
        this.show({ type: 'filter', codec: t.id === selected ? null : t.id });
        this.chips.querySelector('[aria-pressed="true"]')?.focus();
      });
      this.chips.append(b);
      used += r.width(chipText(t), 'tab') + CHIP_GAP;
    }
    if (row.hidden > 0) {
      const b = el('button', 'tab more', `+${row.hidden}`);
      b.type = 'button';
      b.setAttribute('aria-label', `${row.hidden} more types`);
      b.addEventListener('click', () => {
        this.filter.page = row.next;
        this.#renderFilter(this.#wc());
      });
      this.chips.append(b);
      used += r.width(`+${row.hidden}`, 'tab') + CHIP_GAP;
    }
    const inputW = wc - used - (used > 0 ? GAP_WIDE - CHIP_GAP : 0);
    this.input.placeholder = placeholder(types.length, this.session.count, inputW);
  }

  /** Focus the filter input (Ctrl/⌘+K, Ctrl/⌘+F). */
  focusFilter() {
    this.input.focus();
    this.input.select();
  }

  #hideTip() {
    if (this.tooltip) this.tooltip.hidden = true;
    this.tooltip = null;
  }

  /** A disabled action stays focusable so keyboard users can learn why it is unavailable. */
  #action(button, name, invoke) {
    const tip = el('div', 'c-tip');
    tip.id = `c-${name}-tip`;
    tip.hidden = true;
    tip.setAttribute('role', 'tooltip');
    button.setAttribute('aria-describedby', tip.id);
    document.body.append(tip); // outside the clipping and measurement of the settings rows
    const show = () => {
      this.#hideTip();
      if (!this.open || !button.getClientRects().length) return;
      this.tooltip = tip;
      tip.hidden = false;
      const box = button.getBoundingClientRect();
      const x = box.left + (box.width - tip.offsetWidth) / 2;
      const y = box.top - tip.offsetHeight - 6;
      tip.style.left = `${Math.max(8, Math.min(x, innerWidth - tip.offsetWidth - 8))}px`;
      tip.style.top = `${y >= 8 ? y : box.bottom + 6}px`;
    };
    const hide = () => {
      if (this.tooltip === tip) this.#hideTip();
    };
    button.addEventListener('pointerenter', (e) => e.pointerType !== 'touch' && show());
    button.addEventListener('pointerleave', hide);
    button.addEventListener('focus', () => button.matches(':focus-visible') && show());
    button.addEventListener('blur', hide);
    button.addEventListener('click', () => {
      if (button.getAttribute('aria-disabled') === 'true') return;
      hide();
      invoke();
    });
    return (disabled, description) => {
      button.setAttribute('aria-disabled', String(disabled));
      if (tip.textContent === description) return;
      tip.textContent = description;
      if (this.tooltip === tip) show();
    };
  }

  /** Width of the header line: title (+ FILE name), Reset/Inherit 20 after it, Download. */
  #headerWidth() {
    const r = this.ruler;
    const s = this.scope;
    const titleText = this.title.firstChild?.nodeType === Node.TEXT_NODE ? this.title.firstChild.textContent : '';
    let width = r.width(titleText, 'label');
    const prefix = width;
    let name = null;
    if (s.type === 'file') {
      const text = this.session.names[s.index] || `File ${formatCount(s.index + 1)}`;
      const full = r.width(text, 'label c-name');
      // A long name middle-truncates before the header moves to its own line: plan with at most
      // ten characters' worth of it.
      const short = r.width(truncateMiddleChars(text, 10), 'label c-name');
      name = { text, full, width: Math.min(full, short) };
      width += name.width;
    }
    if (!this.reset.hidden) width += STRIP_GAP + r.width(this.reset.textContent, 'c-reset');
    if (!this.download.hidden) width += STRIP_GAP + r.width(this.download.textContent, 'c-download');
    return { width, name, prefix };
  }

  #applySummary(tier) {
    const steps = [`Apply to ${formatFiles(this.pending)}`];
    if (tier.type === ABOUT || !this.pending) return steps[0];
    if (tier.type === 'file') {
      if (!this.pendingAffects?.(tier.index)) return `${steps[0]} ${DOT} This file stays unchanged`;
      if (this.pending > 1) steps.push('This file');
    }
    const params = this.schema.paramsFor(tier).map((entry) => entry.param);
    const param = (key) => params.find((p) => p.key === key);
    const value = (key) => param(key) && this.overrides.effective(param(key), tier);
    const label = (key) => param(key) && displayValue(param(key), value(key));
    const start = value('trim_start');
    const end = value('trim_end');
    if (start || end) steps.push(`Trim ${start || 0}s–${end ? end + 's' : 'end'}`);
    const format = label('video_format') || label('format');
    if (format && format !== 'Auto') steps.push(format);
    if (!['MP3', 'WAV', 'FLAC'].includes(format)) {
      if (format === 'GIF') steps.push('Silent');
      else if (label('audio') === 'Mute') steps.push('Mute audio');
      const mode = value('resize');
      if (mode === 1) steps.push(`Scale ${value('resize_percent')}%`);
      if (mode === 2 || mode === 3) steps.push(`${label('resize')} ${value('resize_width')} × ${value('resize_height')} px`);
      if (mode && value('smaller_only')) steps.push('Smaller only');
    }
    if (param('intensity')) steps.push(label('intensity'));
    if (value('max_size')) steps.push(`Target ${label('max_size')} per file`);
    return steps.join(` ${DOT} `);
  }

  /** `SESSION` + tabs, `SESSION · DOCS (100)` + Reset, `FILE · name` + Inherit + Download. */
  #header(tier) {
    const s = this.scope;
    let title = '';
    let name = '';
    if (s.type === 'tabs') {
      title = 'Session';
    } else if (s.type === 'filter') {
      const codec = tier.type === 'codec' ? this.schema.codec(tier.codec) : null;
      title = `Session ${DOT} ${codec ? codec.name : 'All'} (${formatCount(this.#affected())})`;
    } else if (s.type === 'group') {
      const g = this.schema.group(s.group);
      title = `Session ${DOT} ${g ? g.name : s.group} (${formatCount(this.#affected())})`;
    } else {
      title = `File ${DOT} `;
      name = this.session.names[s.index] || `File ${formatCount(s.index + 1)}`;
    }
    if (this.title.dataset.text !== title + name) {
      this.title.dataset.text = title + name;
      this.title.textContent = title;
      this.nameEl = null;
      if (name) {
        this.nameEl = el('span', 'c-name', name);
        this.title.append(this.nameEl);
        this.title.setAttribute('aria-label', title + name);
      } else {
        this.title.removeAttribute('aria-label');
      }
    }
    this.reset.textContent = s.type === 'file' ? 'Inherit' : 'Reset';
    this.reset.hidden = tier.type === ABOUT;
    const overrides = !this.reset.hidden && this.overrides.hasAny(tier);
    const wait = 'Wait for the current changes to finish applying.';
    let resetHelp;
    if (tier.type === 'file') {
      resetHelp = overrides ? 'Clear this file’s overrides and use the session settings.'
        : 'This file already uses the session settings. There are no file overrides to clear.';
    } else if (tier.type === 'all') {
      resetHelp = overrides ? 'Reset the All tab to defaults. Group, format and file overrides stay in place.'
        : 'The All tab already uses the defaults. There are no overrides here to reset.';
    } else {
      const scope = tier.type === 'codec' ? 'format' : 'group';
      resetHelp = overrides ? `Clear overrides for this ${scope} only. More specific settings stay in place.`
        : `There are no overrides for this ${scope}. It already uses inherited settings.`;
    }
    this.resetState(this.applying || !overrides, this.applying ? wait : resetHelp);
    this.download.hidden = s.type !== 'file' || !this.session.canDownload(s.index);
    if (!this.download.hidden) {
      const bytes = this.session.outs[s.index];
      this.download.textContent = bytes >= 0 ? `Download ${DOT} ${formatBytes(bytes)}` : 'Download';
      this.download.title = [this.download.textContent, this.session.outputNames[s.index]].filter(Boolean).join(' ');
      this.download.setAttribute('aria-label', this.download.title);
    }
    this.params.inert = this.applying;
    this.actions.hidden = !this.pending;
    this.discardState(this.applying, this.applying ? wait : 'Undo all pending settings changes and keep the current results.');
    this.applyState(this.applying || this.session.live, this.applying ? wait
      : this.session.live ? 'Wait for compression to finish before applying changes.'
        : this.#applySummary(tier));
    this.apply.textContent = this.applying ? 'Applying…' : `Apply ${DOT} ${formatFiles(this.pending)}`;
  }

  /** Tabs beside the title → their own line → the tabs that fit around the active one, then +N. */
  #renderTabs(wc, header) {
    const s = this.scope;
    const tabs = [{ id: 'all', name: 'All' }, ...this.schema.groups.map((g) => ({ id: g.id, name: g.name })), { id: ABOUT, name: 'About' }];
    const active = Math.max(0, tabs.findIndex((t) => t.id === s.tab));
    const widths = tabs.map((t) => this.ruler.width(t.name, 'tab'));
    const more = this.ruler.width(MORE_REFERENCE, 'tab');
    const plan = chooseTabs({ wc, header, tabs: widths, active, more }, this.tabsForm);
    this.tabsForm = plan.form;
    this.root.dataset.tabs = String(plan.form);
    if (plan.form === TABS_BESIDE) this.line.append(this.tabs);
    else this.head.append(this.tabs);
    this.tabs.textContent = '';
    for (const i of plan.shown) {
      const t = tabs[i];
      const b = el('button', 'tab', t.name);
      b.type = 'button';
      b.setAttribute('role', 'tab');
      b.setAttribute('aria-selected', String(t.id === s.tab));
      b.tabIndex = t.id === s.tab ? 0 : -1;
      if (t.id !== ABOUT && this.overrides.hasAny(t.id === 'all' ? { type: 'all' } : { type: 'group', group: t.id })) b.classList.add('set');
      b.addEventListener('click', () => this.show({ type: 'tabs', tab: t.id }));
      b.addEventListener('keydown', (e) => this.#tabKeys(e, tabs, t.id));
      this.tabs.append(b);
    }
    const hidden = plan.hidden;
    if (hidden > 0) {
      // +N selects the next hidden tab.
      const last = plan.shown[plan.shown.length - 1];
      const next = last + 1 < tabs.length ? last + 1 : 0;
      const b = el('button', 'tab more', `+${hidden}`);
      b.type = 'button';
      b.setAttribute('aria-label', `${hidden} more scopes, next ${tabs[next].name}`);
      b.addEventListener('click', () => {
        this.show({ type: 'tabs', tab: tabs[next].id });
        this.tabs.querySelector('[aria-selected="true"]')?.focus();
      });
      this.tabs.append(b);
    }
  }

  #tabKeys(e, tabs, id) {
    const i = tabs.findIndex((t) => t.id === id);
    let j = -1;
    if (e.key === 'ArrowRight' || (e.key === 'Tab' && e.ctrlKey && !e.shiftKey)) j = (i + 1) % tabs.length;
    if (e.key === 'ArrowLeft' || (e.key === 'Tab' && e.ctrlKey && e.shiftKey)) j = (i - 1 + tabs.length) % tabs.length;
    if (j < 0) return;
    e.preventDefault();
    this.show({ type: 'tabs', tab: tabs[j].id });
    this.tabs.querySelector('[aria-selected="true"]')?.focus();
  }

  /**
   * Rows beyond the room page: the rows that fit from `page`, then `+N` (value style,
   * muted) at the end of the last shown row; activating it, or Tab past the last shown control,
   * pages the next rows in. No scroll.
   */
  #paginate(rows, list) {
    const height = () => {
      this.measure();
      return this.measured;
    };
    for (const r of rows) r.hidden = rows.indexOf(r) > 0;
    this.minimum = height();
    for (const r of rows) r.hidden = false;
    if (rows.length <= 1 || !Number.isFinite(this.room)) {
      this.page = 0;
      return;
    }
    this.page = Math.min(this.page, rows.length - 1);
    for (let i = 0; i < this.page; i += 1) rows[i].hidden = true;
    let last = rows.length - 1;
    while (last > this.page && height() > this.room) {
      rows[last].hidden = true;
      last -= 1;
    }
    if (this.page === 0 && last === rows.length - 1) return;
    const shownParams = [...rows].slice(this.page, last + 1).reduce((a, r) => a + r.querySelectorAll('.param').length, 0);
    const hidden = list.length - shownParams;
    const more = el('button', 'value more', `+${hidden}`);
    more.type = 'button';
    more.setAttribute('aria-label', `${hidden} more settings`);
    const nextPage = last + 1 < rows.length ? last + 1 : 0;
    const turn = () => {
      this.page = nextPage;
      this.render();
      this.params.querySelector('.c-prow:not([hidden]) .param :is(.value, [aria-checked="true"])')?.focus();
    };
    more.addEventListener('click', turn);
    rows[last].append(more);
    // Tab past the last shown control pages the next rows in.
    const controls = rows[last].querySelectorAll('.param :is(.value, [aria-checked="true"])');
    controls[controls.length - 1]?.addEventListener('keydown', (e) => {
      if (e.key === 'Tab' && !e.shiftKey && nextPage !== 0) {
        e.preventDefault();
        turn();
      }
    });
  }

  #clearScope() {
    const tier = this.#tier();
    this.overrides.clear(tier);
    this.#changed();
  }

  #set(param, tier, value) {
    const current = this.overrides.effective(param, tier);
    if (this.overrides.isExplicit(tier, param.key) && current === value) return;
    this.overrides.set(tier, param.key, value);
    this.#changed();
  }

  #unset(param, tier) {
    if (!this.overrides.isExplicit(tier, param.key)) return;
    this.overrides.delete(tier, param.key);
    this.#changed();
  }

  #changed() {
    this.onChange();
    this.render();
  }

  /** `truncate`: R6's room for a value (0 = never truncate). */
  #control(param, tier, strip, widths, truncate) {
    const col = el('div', 'param');
    col.dataset.key = param.key;
    const id = `p-${param.key}`;
    const labelText = controlLabel(param, tier);
    const help = description(param, tier);
    const label = el(help ? 'button' : 'div', 'label', truncate ? this.ruler.fit(labelText, 'label', truncate) : labelText);
    label.id = `${id}-label`;
    if (help) {
      label.type = 'button';
      label.title = help;
      label.setAttribute('aria-label', param.label);
      label.setAttribute('aria-expanded', String(this.helpKey === param.key));
      if (this.helpKey === param.key) label.setAttribute('aria-controls', 'setting-help');
      label.addEventListener('click', () => {
        this.helpKey = this.helpKey === param.key ? null : param.key;
        this.render();
        document.getElementById(label.id)?.focus({ preventScroll: true });
      });
    }
    if (help || param.help) col.title = help || param.help;
    col.append(label);
    const value = this.overrides.effective(param, tier);
    const explicit = this.overrides.isExplicit(tier, param.key);
    const tone = explicit ? 'explicit' : 'inherited';

    if (strip) {
      const group = el('div', `strip ${tone}`);
      group.setAttribute('role', 'radiogroup');
      group.setAttribute('aria-labelledby', label.id);
      param.options.forEach((name, i) => {
        const b = el('button', 'opt', name);
        b.type = 'button';
        b.setAttribute('role', 'radio');
        b.setAttribute('aria-checked', String(i === value));
        b.tabIndex = i === value ? 0 : -1;
        b.addEventListener('click', (e) => (e.altKey ? this.#unset(param, tier) : this.#set(param, tier, i)));
        b.addEventListener('keydown', (e) => {
          if (e.key === 'ArrowRight' || e.key === 'ArrowLeft') {
            e.preventDefault();
            this.#set(param, tier, stepValue(param, value, e.key === 'ArrowRight' ? 1 : -1));
          } else if (e.key === 'Delete' || e.key === 'Backspace') {
            this.#unset(param, tier);
          }
        });
        group.append(b);
      });
      if (explicit) group.append(el('span', 'mark', MARK));
      col.append(group);
      return col;
    }

    const numeric = param.kind === 'number' || param.kind === 'bytes';
    const v = el('button', `value ${tone}${numeric ? ' mono' : ''}`);
    v.type = 'button';
    v.setAttribute('aria-labelledby', label.id);
    const full = displayValue(param, value);
    const markW = explicit ? this.ruler.width(MARK, 'value mark') : 0;
    const text = truncate ? this.ruler.fit(full, numeric ? 'value mono' : 'value', Math.max(0, truncate - markW)) : full;
    const span = el('span', 'text', text);
    // A cycling value is as wide as its widest option, so cycling never moves the row.
    if (!numeric && !truncate) span.style.minWidth = `${Math.ceil(widths.value - markW)}px`;
    v.append(span);
    if (explicit) v.append(el('span', 'mark', MARK));
    const described = `${full}, ${explicit ? 'set here' : 'inherited'}`;

    if (param.kind === 'enum' || param.kind === 'bool') {
      if (param.kind === 'bool') {
        v.setAttribute('role', 'switch');
        v.setAttribute('aria-checked', String(Boolean(value)));
      }
      v.setAttribute('aria-description', described);
      v.addEventListener('click', (e) => {
        if (e.altKey) return this.#unset(param, tier);
        if (param.kind === 'bool') return this.#set(param, tier, !value);
        return this.#set(param, tier, stepValue(param, value, e.shiftKey ? -1 : 1));
      });
      v.addEventListener('keydown', (e) => {
        if (param.kind === 'enum' && (e.key === 'ArrowRight' || e.key === 'ArrowLeft' || e.key === 'ArrowUp' || e.key === 'ArrowDown')) {
          e.preventDefault();
          this.#set(param, tier, stepValue(param, value, e.key === 'ArrowRight' || e.key === 'ArrowUp' ? 1 : -1));
        } else if (e.key === 'Delete' || e.key === 'Backspace') {
          this.#unset(param, tier);
        }
      });
      col.append(v);
      return col;
    }

    // Number and byte size: tap or click to type, drag to scrub, ↑/↓ to step.
    v.setAttribute('role', 'spinbutton');
    v.setAttribute('aria-valuetext', described);
    if (param.kind === 'number') {
      if (Number.isFinite(param.min)) v.setAttribute('aria-valuemin', String(param.min));
      if (Number.isFinite(param.max)) v.setAttribute('aria-valuemax', String(param.max));
      v.setAttribute('aria-valuenow', String(value));
    }
    const track = el('span', 'track');
    v.append(track);
    v.addEventListener('keydown', (e) => {
      if (e.key === 'ArrowUp' || e.key === 'ArrowDown') {
        e.preventDefault();
        this.#set(param, tier, stepValue(param, value, (e.key === 'ArrowUp' ? 1 : -1) * (e.shiftKey ? 10 : 1)));
      } else if (e.key === 'Delete' || e.key === 'Backspace') {
        this.#unset(param, tier);
      }
    });
    let scrub = null;
    v.addEventListener('pointerdown', (e) => {
      if (e.button !== 0) return;
      const type = e.pointerType in SLOP ? e.pointerType : 'mouse';
      const r = v.getBoundingClientRect();
      scrub = { x0: e.clientX, x: e.clientX, cy: r.top + r.height / 2, acc: 0, start: value, moved: false, id: e.pointerId, type };
      v.setPointerCapture(e.pointerId);
    });
    v.addEventListener('pointermove', (e) => {
      if (!scrub || e.pointerId !== scrub.id) return;
      if (!scrub.moved && Math.abs(e.clientX - scrub.x0) < SLOP[scrub.type]) return;
      if (!scrub.moved) {
        scrub.moved = true;
        scrub.x = scrub.x0;
        v.classList.add('scrubbing');
      }
      // Steps accumulate per move so moving away from the value slows the rate, not the position.
      const byteSteps = param.kind === 'bytes' && typeof scrub.start !== 'string';
      const unit = SCRUB_PX[scrub.type] * (byteSteps ? BYTE_SCRUB : 1);
      const d = Math.abs(e.clientY - scrub.cy);
      scrub.acc += (e.clientX - scrub.x) / (unit * (1 + d / SCRUB_FALLOFF));
      scrub.x = e.clientX;
      const next = stepValue(param, scrub.start, Math.trunc(scrub.acc));
      if (next !== this.overrides.effective(param, tier) || !this.overrides.isExplicit(tier, param.key)) {
        this.overrides.set(tier, param.key, next);
        span.textContent = displayValue(param, next);
      }
    });
    const end = (e) => {
      if (!scrub || e.pointerId !== scrub.id) return;
      const moved = scrub.moved;
      scrub = null;
      v.classList.remove('scrubbing');
      if (moved) this.#changed();
      else if (e.type === 'pointerup') this.#edit(v, param, tier, value);
    };
    v.addEventListener('pointerup', end);
    v.addEventListener('pointercancel', end);
    v.addEventListener('click', (e) => {
      // Keyboard activation (Enter/Space) arrives as a click without a pointer press.
      if (e.detail === 0) this.#edit(v, param, tier, value);
    });
    col.append(v);
    return col;
  }

  /**
   * Inline typing: Enter commits, Esc cancels, invalid input keeps the field open; leaving the
   * field commits a valid value and reverts an invalid one.
   */
  #edit(button, param, tier, value) {
    const input = el('input', 'edit mono');
    input.value = param.kind === 'bytes' && value === null ? '' : displayValue(param, value);
    if (param.key === 'max_size') {
      input.placeholder = '2 MB or 60%';
      input.title = 'Enter a size, 1% to 100% of each original, or Off';
    }
    input.setAttribute('aria-labelledby', `p-${param.key}-label`);
    input.spellcheck = false;
    input.autocomplete = 'off';
    input.setAttribute('autocapitalize', 'none');
    input.setAttribute('autocorrect', 'off');
    input.setAttribute('enterkeyhint', 'done');
    input.inputMode = param.kind === 'number' ? 'decimal' : 'text';
    input.size = Math.max(4, input.placeholder.length, input.value.length + 1);
    button.replaceWith(input);
    input.focus();
    input.select();
    let done = false;
    const finish = (commit, blur = false) => {
      if (done) return;
      if (commit) {
        let next;
        try {
          next = parseValue(param, input.value, { editing: true });
        } catch (err) {
          if (blur) {
            done = true;
            this.render();
            return;
          }
          input.classList.add('invalid');
          input.setAttribute('aria-invalid', 'true');
          input.setCustomValidity(err.message);
          input.reportValidity();
          return;
        }
        done = true;
        this.#set(param, tier, next);
        // An unchanged value leaves the field in place; put the button back.
        if (input.isConnected) this.render();
      } else {
        done = true;
        this.render();
      }
      if (!blur) this.params.querySelector(`.param[data-key="${param.key}"] .value`)?.focus();
    };
    input.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        finish(true);
      } else if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        finish(false);
      } else {
        input.classList.remove('invalid');
        input.removeAttribute('aria-invalid');
        input.setCustomValidity('');
      }
    });
    input.addEventListener('input', () => {
      input.size = Math.max(4, input.placeholder.length, input.value.length + 1);
    });
    input.addEventListener('blur', () => finish(true, true));
  }
}

function controlLabel(param, tier) {
  return description(param, tier) ? `${param.label} ?` : param.label;
}
