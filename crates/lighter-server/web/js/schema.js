// Parameter schema from GET /api/v1/schema, the session/file override tiers, and value
// parsing/formatting that mirrors lighter_plugin_sdk::ParamDef.

import { formatBytesCompact, parseBytes, stepBytes } from './format.js';

/** Fixed group ids and cell indices; plugin groups follow from 5. */
export const BUILTIN_GROUPS = [
  { id: 'images', index: 0, name: 'Images', tint: [0.16, 0.17, 0.19] },
  { id: 'docs', index: 1, name: 'Docs', tint: [0.19, 0.17, 0.15] },
  { id: 'video', index: 2, name: 'Video', tint: [0.15, 0.16, 0.16] },
  { id: 'audio', index: 3, name: 'Audio', tint: [0.17, 0.17, 0.16] },
  { id: 'misc', index: 4, name: 'Misc', tint: [0.14, 0.14, 0.15] },
];

// Provisional grouping before the server has sniffed a file (Registry::group_by_extension),
// used only when the schema carries no extension lists.
const FALLBACK_EXTENSIONS = {
  images: 'png jpg jpeg jfif webp avif jxl gif heic heif tif tiff bmp svg svgz',
  video: 'mp4 m4v mov mkv webm avi',
  docs: 'pdf docx pptx xlsx odt ods odp epub',
  audio: 'wav flac mp3 aac ogg oga m4a opus',
  misc: 'zip tar gz json xml woff ttf otf wasm',
};

/** Parameters the mirror never shows: uploads always come back as downloads. */
export const HIDDEN_PARAMS = new Set(['output']);

/** `H.265` → `h265`, `Lossless` → `lossless` (ParamDef::option_slugs). */
export const slug = (s) => String(s).replace(/[^A-Za-z0-9]/g, '').toLowerCase();

export function extensionOf(name) {
  const dot = name.lastIndexOf('.');
  return dot > 0 && dot < name.length - 1 ? name.slice(dot + 1).toLowerCase() : '';
}

function paramFromJsonSchema(key, node) {
  const label = node.title || key.replace(/_/g, ' ').toUpperCase();
  const help = node.description || '';
  const types = Array.isArray(node.type) ? node.type : [node.type];
  const kindHint = node['x-lighter-kind'];
  if (Array.isArray(node.enum)) {
    const slugs = node.enum.map((v) => slug(v));
    const options = Array.isArray(node['x-lighter-labels']) ? node['x-lighter-labels'].map(String) : node.enum.map(String);
    const def = node.default === undefined ? 0 : Math.max(0, slugs.indexOf(slug(node.default)));
    return { key, label, help, kind: 'enum', options, slugs, defaultValue: def };
  }
  if (kindHint === 'byte_size' || kindHint === 'bytes') {
    const def = percentTarget(key, node.default) ?? (Number(node.default) || null);
    return { key, label, help, kind: 'bytes', defaultValue: def };
  }
  if (types.includes('boolean')) {
    return { key, label, help, kind: 'bool', defaultValue: Boolean(node.default) };
  }
  if (types.includes('number') || types.includes('integer')) {
    const min = Number.isFinite(node.minimum) ? node.minimum : -Infinity;
    const max = Number.isFinite(node.maximum) ? node.maximum : Infinity;
    const step = Number.isFinite(node.multipleOf) ? node.multipleOf : types.includes('integer') ? 1 : 0;
    const unit = node['x-lighter-unit'] || '';
    const def = Number.isFinite(node.default) ? node.default : Number.isFinite(min) ? min : 0;
    return { key, label, help, kind: 'number', min, max, step, unit, defaultValue: def };
  }
  return null;
}

// SchemaDoc-shaped params: { key, label, help, kind: { Enum: {...} } | "enum", ... }.
function paramFromDoc(p) {
  const kind = typeof p.kind === 'string' ? { [p.kind]: p } : p.kind || {};
  const entry = (name) => kind[name] || kind[name.toLowerCase()] || kind[name.toUpperCase()];
  const base = { key: p.key, label: p.label || p.key.toUpperCase(), help: p.help || '' };
  const e = entry('Enum');
  if (e) {
    const options = (e.options || []).map(String);
    return { ...base, kind: 'enum', options, slugs: options.map(slug), defaultValue: e.default_idx ?? 0 };
  }
  const n = entry('Number');
  if (n) {
    return {
      ...base,
      kind: 'number',
      min: n.min ?? -Infinity,
      max: n.max ?? Infinity,
      step: n.step ?? 0,
      unit: n.unit || '',
      defaultValue: n.default ?? 0,
    };
  }
  const b = entry('ByteSize') || entry('byte_size');
  if (b) return { ...base, kind: 'bytes', defaultValue: b.default ?? null };
  const t = entry('Bool');
  if (t) return { ...base, kind: 'bool', defaultValue: Boolean(t.default) };
  return null;
}

function compact(list) {
  return list.filter(Boolean);
}

/**
 * Normalize either the JSON Schema served at /api/v1/schema (scopes as `properties` with
 * `x-lighter-*` annotations, see README.md) or a SchemaDoc-shaped `{ common, groups, codecs }`.
 */
export function normalizeSchema(doc) {
  const common = [];
  const groups = [];
  const codecs = [];
  if (doc && Array.isArray(doc.common)) {
    common.push(...compact(doc.common.map(paramFromDoc)));
    (doc.groups || []).forEach((g, i) => {
      groups.push({
        id: g.id,
        index: g.index ?? builtinIndex(g.id, i),
        name: g.display_name || g.name || g.id,
        tint: g.tint || g.canvas_tint || builtinTint(g.id),
        params: compact((g.params || []).map(paramFromDoc)),
      });
    });
    (doc.codecs || []).forEach((c) => {
      codecs.push({
        id: c.id,
        name: c.display_name || c.name || c.id.toUpperCase(),
        group: c.group,
        extensions: (c.extensions || []).map((e) => String(e).toLowerCase()),
        params: compact((c.params || []).map(paramFromDoc)),
      });
    });
  } else if (doc && doc.properties) {
    let order = 0;
    for (const [scopeId, node] of Object.entries(doc.properties)) {
      const props = Object.entries(node.properties || {});
      const params = compact(props.map(([key, p]) => paramFromJsonSchema(key, p)));
      const scope = node['x-lighter-scope'] || (scopeId === 'all' ? 'all' : node['x-lighter-group'] ? 'codec' : 'group');
      if (scope === 'all') {
        common.push(...params);
      } else if (scope === 'codec') {
        codecs.push({
          id: scopeId,
          name: node.title || scopeId.toUpperCase(),
          group: node['x-lighter-group'],
          extensions: (node['x-lighter-extensions'] || []).map((e) => String(e).toLowerCase()),
          params,
        });
      } else {
        groups.push({
          id: scopeId,
          index: node['x-lighter-index'] ?? builtinIndex(scopeId, order),
          name: node.title || scopeId,
          tint: node['x-lighter-tint'] || builtinTint(scopeId),
          params,
        });
        order += 1;
      }
    }
  }
  for (const g of BUILTIN_GROUPS) {
    if (!groups.some((x) => x.id === g.id)) groups.push({ ...g, params: [] });
  }
  groups.sort((a, b) => a.index - b.index);
  return new Schema(common, groups, codecs);
}

function builtinIndex(id, fallback) {
  const g = BUILTIN_GROUPS.find((x) => x.id === id);
  return g ? g.index : BUILTIN_GROUPS.length + fallback;
}

function builtinTint(id) {
  const g = BUILTIN_GROUPS.find((x) => x.id === id);
  return g ? g.tint : BUILTIN_GROUPS[4].tint;
}

export class Schema {
  constructor(common, groups, codecs) {
    this.common = common;
    this.groups = groups;
    this.codecs = codecs;
    this.byExtension = new Map();
    for (const c of codecs) for (const e of c.extensions) if (!this.byExtension.has(e)) this.byExtension.set(e, c);
    this.fallbackGroup = new Map();
    for (const [group, list] of Object.entries(FALLBACK_EXTENSIONS)) {
      for (const e of list.split(' ')) this.fallbackGroup.set(e, group);
    }
  }

  /** Whether the server listed extensions, so unknown ones can be skipped before upload. */
  get knowsExtensions() {
    return this.byExtension.size > 0;
  }

  group(id) {
    return this.groups.find((g) => g.id === id) || null;
  }

  groupByIndex(index) {
    return this.groups.find((g) => g.index === index) || null;
  }

  codec(id) {
    return this.codecs.find((c) => c.id === id) || null;
  }

  codecForName(name) {
    return this.byExtension.get(extensionOf(name)) || null;
  }

  /** Provisional group id for a file name; misc when nothing matches. */
  groupIdForName(name) {
    const codec = this.codecForName(name);
    if (codec && codec.group) return codec.group;
    return this.fallbackGroup.get(extensionOf(name)) || 'misc';
  }

  groupIndexForName(name) {
    const g = this.group(this.groupIdForName(name));
    return g ? g.index : 4;
  }

  /** Visible common parameters (Global → All in the desktop app). */
  commonParams() {
    return this.common.filter((p) => !HIDDEN_PARAMS.has(p.key));
  }

  /**
   * Parameters shown for a scope: { type: 'all' } | { type: 'group', group } |
   * { type: 'codec', codec } | { type: 'file', group, codec }. A codec scope shows what the core
   * cascade gives it: the common parameters, the codec's, then its group's.
   */
  paramsFor(scope) {
    const out = [];
    const seen = new Set();
    const add = (list, origin) => {
      for (const p of list) {
        if (HIDDEN_PARAMS.has(p.key) || seen.has(p.key)) continue;
        seen.add(p.key);
        out.push({ param: p, origin });
      }
    };
    if (scope.type === 'all') {
      add(this.common, 'all');
      return out;
    }
    if (scope.type === 'group' && scope.only) {
      add(this.group(scope.group)?.params || [], scope.group);
      return out;
    }
    if (scope.type === 'codec') {
      const codec = this.codec(scope.codec);
      add(this.common, 'all');
      add(codec?.params || [], scope.codec);
      if (codec?.group) add(this.group(codec.group)?.params || [], codec.group);
      return out;
    }
    add(this.common, 'all');
    add(this.group(scope.group)?.params || [], scope.group);
    if (scope.type === 'file' && scope.codec) add(this.codec(scope.codec)?.params || [], scope.codec);
    return out;
  }
}

// ---- values -------------------------------------------------------------------------------

function fractionDigits(step) {
  if (!(step > 0) || step >= 1) return 0;
  return Math.ceil(-Math.log10(step));
}

/** Display text, as ParamDef::display: `Balanced`, `150`, `2 MB`, `Off`, `On`. */
export function displayValue(param, value) {
  switch (param.kind) {
    case 'enum':
      return param.options[value] ?? '?';
    case 'number': {
      if (value === 0 && isTrim(param)) return 'Off';
      const s = Number(value).toFixed(fractionDigits(param.step));
      return param.unit ? `${s} ${param.unit}` : s;
    }
    case 'bytes':
      if (typeof value === 'string') return value;
      return value === null ? 'Off' : formatBytesCompact(value);
    case 'bool':
      return value ? 'On' : 'Off';
    default:
      return String(value);
  }
}

function isTrim(param) {
  return param.key === 'trim_start' || param.key === 'trim_end';
}

// The server resolves percentages separately for every original. Preserve the distinction
// between 60 bytes and 60% across all override tiers.
function percentTarget(key, value) {
  if (key !== 'max_size' || typeof value !== 'string') return null;
  const match = /^(\d+)\s*%$/.exec(value.trim());
  if (!match) return null;
  const percent = Number(match[1]);
  return percent >= 1 && percent <= 100 ? `${percent}%` : null;
}

/** Clamp, snap and type-check (ParamDef::validate). Throws RangeError on a type mismatch. */
export function validateValue(param, value) {
  switch (param.kind) {
    case 'enum':
      if (Number.isInteger(value) && value >= 0 && value < param.options.length) return value;
      break;
    case 'number':
      if (Number.isFinite(value)) {
        const c = Math.min(param.max, Math.max(param.min, value));
        const base = Number.isFinite(param.min) ? param.min : 0;
        const snapped = param.step > 0 ? base + Math.round((c - base) / param.step) * param.step : c;
        const clean = Number(snapped.toFixed(Math.max(fractionDigits(param.step), 0) + 6));
        return Math.min(param.max, Math.max(param.min, clean));
      }
      break;
    case 'bytes': {
      if (value === null) return null;
      const target = percentTarget(param.key, value);
      if (target) return target;
      if (Number.isFinite(value) && value >= 0) return value > 0 ? Math.round(value) : null;
      break;
    }
    case 'bool':
      if (typeof value === 'boolean') return value;
      break;
    default:
      break;
  }
  throw new RangeError(`invalid value for ${param.key}`);
}

/** Match ParamDef::parse. Direct edits reject impossible dimensions before the normal clamp. */
export function parseValue(param, input, { editing = false } = {}) {
  const text = String(input).trim();
  switch (param.kind) {
    case 'enum': {
      const i = param.slugs.indexOf(slug(text));
      if (i < 0) throw new RangeError(`expected ${param.options.join(', ')}`);
      return i;
    }
    case 'number': {
      if (isTrim(param) && (!text || text.toLowerCase() === 'off')) return 0;
      const unit = param.unit.toLowerCase();
      const bare = unit && text.toLowerCase().endsWith(unit) ? text.slice(0, -unit.length).trim() : text;
      const n = Number(bare);
      if (bare === '' || !Number.isFinite(n)) throw new RangeError(`expected a number from ${param.min} to ${param.max}`);
      if (editing && ['resize_width', 'resize_height', 'resize_percent', 'dpi'].includes(param.key)
          && (!Number.isInteger(n) || n < param.min || n > param.max)) {
        const range = Number.isFinite(param.min) && Number.isFinite(param.max) ? ` from ${param.min} to ${param.max}` : '';
        throw new RangeError(`Enter a whole number${range}`);
      }
      return validateValue(param, n);
    }
    case 'bytes':
      if (param.key === 'max_size' && text.endsWith('%')) {
        const target = percentTarget(param.key, text);
        if (!target) throw new RangeError('Enter a whole percentage from 1% to 100%');
        return target;
      }
      try {
        return parseBytes(text);
      } catch {
        throw new RangeError('expected a size such as 500k, 2 MB or off');
      }
    case 'bool': {
      const t = text.toLowerCase();
      if (['true', 'on', 'yes', '1'].includes(t)) return true;
      if (['false', 'off', 'no', '0'].includes(t)) return false;
      throw new RangeError('expected on or off');
    }
    default:
      throw new RangeError('unsupported parameter');
  }
}

/** Text the server parses with ParamDef::parse: enum slug, number, byte count or `off`, on/off. */
export function wireValue(param, value) {
  switch (param.kind) {
    case 'enum':
      return param.slugs[value];
    case 'number':
      return String(value);
    case 'bytes':
      return value === null ? 'off' : String(value);
    case 'bool':
      return value ? 'on' : 'off';
    default:
      return String(value);
  }
}

/** Keyboard / scrub step: enums cycle, numbers move by `step`, sizes walk the 1-2-5 ladder. */
export function stepValue(param, value, steps) {
  switch (param.kind) {
    case 'enum': {
      const n = param.options.length;
      return (((value + steps) % n) + n) % n;
    }
    case 'number': {
      const step = param.step > 0 ? param.step : Math.max(1e-3, (param.max - param.min) / 100) || 1;
      return validateValue(param, value + steps * step);
    }
    case 'bytes':
      if (typeof value === 'string') return `${Math.max(1, Math.min(100, parseInt(value, 10) + steps))}%`;
      return stepBytes(value, steps);
    case 'bool':
      return steps % 2 === 0 ? value : !value;
    default:
      return value;
  }
}

// ---- override tiers -----------------------------------------------------------------------

/**
 * Session tier (keyed by `all`, a group id or a codec id) and file tier (keyed by file index).
 * The server reports its current global settings as schema defaults.
 * Session and file overrides take precedence.
 */
export class Overrides {
  constructor() {
    this.session = new Map();
    this.files = new Map();
  }

  #tier(scope) {
    if (scope.type === 'file') return this.files.get(scope.index);
    return this.session.get(scope.type === 'all' ? 'all' : scope.type === 'codec' ? scope.codec : scope.group);
  }

  #ensure(scope) {
    const map = scope.type === 'file' ? this.files : this.session;
    const id = scope.type === 'file' ? scope.index : scope.type === 'all' ? 'all' : scope.type === 'codec' ? scope.codec : scope.group;
    if (!map.has(id)) map.set(id, new Map());
    return map.get(id);
  }

  /** Value explicitly set at this scope, or undefined. */
  explicit(scope, key) {
    return this.#tier(scope)?.get(key);
  }

  isExplicit(scope, key) {
    return this.#tier(scope)?.has(key) ?? false;
  }

  hasAny(scope) {
    return (this.#tier(scope)?.size ?? 0) > 0;
  }

  set(scope, key, value) {
    this.#ensure(scope).set(key, value);
  }

  delete(scope, key) {
    this.#tier(scope)?.delete(key);
  }

  /** Reset / Inherit: clear every value at this scope. */
  clear(scope) {
    if (scope.type === 'file') this.files.delete(scope.index);
    else this.session.delete(scope.type === 'all' ? 'all' : scope.type === 'codec' ? scope.codec : scope.group);
  }

  /** Effective value for a parameter seen from `scope`, walking file → codec → group → all → default. */
  effective(param, scope) {
    const chain = [];
    if (scope.type === 'file') chain.push(this.files.get(scope.index));
    if (scope.codec && scope.type !== 'group') chain.push(this.session.get(scope.codec));
    if (scope.group && scope.type !== 'all') chain.push(this.session.get(scope.group));
    chain.push(this.session.get('all'));
    for (const tier of chain) {
      if (tier && tier.has(param.key)) return tier.get(param.key);
    }
    return param.defaultValue;
  }

  /** Session tier as request JSON: `{ all: {...}, images: {...}, png: {...} }` of wire strings. */
  sessionConfig(schema) {
    const out = {};
    for (const [scopeId, tier] of this.session) {
      const values = {};
      for (const [key, value] of tier) {
        const param = findParam(schema, scopeId, key);
        if (param) values[key] = wireValue(param, value);
      }
      if (Object.keys(values).length > 0) out[scopeId] = values;
    }
    return out;
  }

  /** File tier for one file as `{ key: wire }`, or null when it has none. */
  fileConfig(schema, index, group, codec) {
    const tier = this.files.get(index);
    if (!tier || tier.size === 0) return null;
    const values = {};
    for (const [key, value] of tier) {
      const param = findParam(schema, 'all', key) || findParam(schema, group, key) || findParam(schema, codec, key);
      if (param) values[key] = wireValue(param, value);
    }
    return values;
  }

  /** Compare explicit tiers, including resets. A file touched at several tiers counts once. */
  changesSince(applied, schema, session) {
    const scopes = changedKeys(this.session, applied.session);
    const files = changedKeys(this.files, applied.files);
    const groups = new Set();
    const codecs = new Set();
    for (const id of scopes) {
      const group = schema.group(id);
      if (group) groups.add(group.index);
      else if (id !== 'all') codecs.add(id);
    }
    const all = scopes.has('all');
    const affects = (i) => all || files.has(i) || groups.has(session.cells[i] & 0xff) ||
      (codecs.size > 0 && codecs.has(schema.codecForName(session.names[i] || '')?.id));
    // Session-wide edits and individual overrides stay cheap even for a million-file mosaic.
    let count = all ? session.count : files.size;
    if (!all && (groups.size || codecs.size)) {
      count = 0;
      for (let i = 0; i < session.count; i += 1) if (affects(i)) count += 1;
    }
    return { count, affects, files, sessionChanged: scopes.size > 0 };
  }

  /** Keep actively applied settings separate from edits in the compartment. */
  clone() {
    const copy = new Overrides();
    for (const [k, v] of this.session) copy.session.set(k, new Map(v));
    for (const [k, v] of this.files) copy.files.set(k, new Map(v));
    return copy;
  }
}

function changedKeys(current, applied) {
  const keys = new Set([...current.keys(), ...applied.keys()]);
  for (const key of keys) {
    const a = current.get(key);
    const b = applied.get(key);
    if ((a?.size ?? 0) !== (b?.size ?? 0)) continue;
    if (!a?.size || [...a].every(([k, v]) => b.get(k) === v)) keys.delete(key);
  }
  return keys;
}

/** Look up a parameter by scope id (`all`, group id, codec id) and key. */
export function findParam(schema, scopeId, key) {
  if (!scopeId) return null;
  if (scopeId === 'all') return schema.common.find((p) => p.key === key) || null;
  const group = schema.group(scopeId);
  const codec = group ? null : schema.codec(scopeId);
  const own = (group || codec)?.params.find((p) => p.key === key);
  // A codec scope also sets its group's parameters (the core cascade's codec definitions).
  const inherited = codec?.group ? schema.group(codec.group)?.params.find((p) => p.key === key) : null;
  // Groups and codecs can override common parameters such as intensity.
  return own || inherited || schema.common.find((p) => p.key === key) || null;
}
