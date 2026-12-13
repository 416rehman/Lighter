// Only inspect the payload supplied by a paste event. A string resembling a path is
// never a file handle, a URL to fetch or text to submit for compression.
import { extensionOf } from './schema.js';

const FIELD = 'input, textarea, select, [contenteditable], [role="textbox"]';
const PATH_HINT = 'Can’t open paths. Drop or browse.';
const FORMAT_HINT = 'Paste files, SVG, XML, JSON or JSONL.';

function jsonRecord(line) {
  if (line[0] !== '{' && line[0] !== '[') return false;
  try {
    JSON.parse(line);
    return true;
  } catch {
    return false;
  }
}

function jsonLines(source) {
  let count = 0;
  for (const [line] of source.matchAll(/[^\r\n]+/g)) {
    const row = line.trim();
    if (!row) continue;
    if (!jsonRecord(row)) return false;
    count++;
  }
  return count > 1;
}

// Do not attach markup to the page or resolve external references. The codec validates
// the document itself. XML declarations and leading comments may precede an SVG root.
function xmlRoot(source) {
  while (source.startsWith('<?') || source.startsWith('<!--') || source.startsWith('<!DOCTYPE')) {
    const marker = source.startsWith('<?') ? '?>' : source.startsWith('<!--') ? '-->' : '>';
    const end = source.indexOf(marker);
    if (end < 0) return '';
    source = source.slice(end + marker.length).trimStart();
  }
  return /^<([a-z_][\w:.-]*)(?=[\s/>])/i.exec(source)?.[1] || '';
}

function textFile(text) {
  const source = text.trimStart();
  let format;
  if (source.startsWith('{') || source.startsWith('[')) {
    if (jsonRecord(source)) format = ['json', 'application/json'];
    else if (jsonLines(source)) format = ['jsonl', 'application/x-ndjson'];
  } else if (source.startsWith('<')) {
    const root = xmlRoot(source);
    if (root === 'svg') format = ['svg', 'image/svg+xml'];
    else if (root) format = ['xml', 'application/xml'];
  }
  if (!format) return null;
  const [ext, type] = format;
  return new File([text], 'Clipboard.' + ext, { type });
}

/** Return null to leave forms and native editing entirely to the browser. */
export function pastedInput(event, active) {
  if (event.defaultPrevented || event.target?.closest?.(FIELD) || active?.closest?.(FIELD)) return null;
  const data = event.clipboardData;
  if (!data) return null;
  const files = Array.from(data.files || []);
  const types = Array.from(data.types || []);
  if (files.length) {
    // An image copied from an editor, as opposed to files copied in a file manager,
    // retains the existing PNG clipboard round trip.
    const clipboard = files.length === 1 && files[0].type.startsWith('image/') && !types.includes('text/uri-list');
    const named = files.map((f, i) => {
      if (f.name && f.name !== 'image.png') return f;
      const ext = extensionOf(f.name) || 'png';
      return new File([f], 'pasted-' + Date.now() + '-' + (i + 1) + '.' + ext, { type: f.type });
    });
    return { files: named, clipboard };
  }

  const text = data.getData('text/plain') || data.getData('image/svg+xml')
    || data.getData('application/xml') || data.getData('application/json') || data.getData('application/x-ndjson');
  if (types.includes('text/uri-list') || /^["']?(?:file:|[a-z]:[\\/]|[\\/]|(?:\.{1,2}|~)[\\/])/i.test(text.trimStart())) {
    return { message: PATH_HINT };
  }
  if (!text.trim()) return null;
  const file = textFile(text);
  return file ? { files: [file], clipboard: false } : { message: FORMAT_HINT };
}
