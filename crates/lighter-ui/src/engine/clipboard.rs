//! Files copied in a file manager are byte inputs to preserve the originals. Textual
//! paths and folder selections follow the normal drop pipeline. For the clipboard
//! round trip only file references require backing files, kept in a private cache.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::Ordering, mpsc};
use std::time::Duration;

use crate::measured::format_size;
use lighter_core::files::{FileId, FileStatus};
use lighter_core::format::format_result;
use lighter_core::output;
use lighter_plugin_sdk::CodecPlugin;
use lighter_plugin_sdk::common::OutputMode;

use super::Shared;
use crate::backend::{BackendError, ExportJob, PasteOutput, PasteResult, Scope};
use crate::platform::transfer::{ClipboardContent, ClipboardImage, ImageFormat, MAX_CLIPBOARD_BYTES, uri};

pub(super) fn start(
    shared: Arc<Shared>,
    content: ClipboardContent,
) -> Result<mpsc::Receiver<PasteResult>, BackendError> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("lighter-paste".into())
        .spawn(move || {
            let result = run(&shared, content);
            let _ = tx.send(result);
            shared.wake();
        })
        .map_err(|e| BackendError::Rejected(e.to_string()))?;
    Ok(rx)
}

struct Item {
    name: String,
    bytes: Arc<[u8]>,
}

impl Item {
    fn with_output(mut self, bytes: Arc<[u8]>, extension: &str) -> Self {
        self.bytes = bytes;
        if !extension.is_empty() && extension.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') {
            self.name = Path::new(&self.name).with_extension(extension).to_string_lossy().into_owned();
        }
        self
    }
}

pub(super) fn prepare_export(shared: Arc<Shared>, scope: Scope) -> Result<ExportJob, BackendError> {
    if scope.is_global() {
        return Err(BackendError::Rejected("Choose a completed file or group".into()));
    }
    let (tx, rx) = mpsc::channel();
    let ids = {
        let pipe = shared.pipe();
        match scope {
            Scope::File(i) => pipe.cores(i, 1),
            _ => pipe.cores(0, pipe.ui_len()),
        }
    };
    std::thread::Builder::new()
        .name("lighter-export".into())
        .spawn(move || {
            let prepare = || {
                let engine = shared.host.ready().ok_or("Engine unavailable")?;
                let catalog = shared.catalog().ok_or("Missing codec catalog")?;
                let session = shared.session.get().ok_or("Session ended")?;
                let codec = if let Scope::SessionCodec(key) = &scope {
                    Some(catalog.codecs.iter().position(|c| c.id == key.as_str()).ok_or("Unknown codec")? as u16)
                } else {
                    None
                };
                let mut paths = Vec::new();
                let mut memory = Vec::new();
                for id in ids.into_iter().map(FileId) {
                    if shared.stopping() {
                        return Err("Export cancelled".into());
                    }
                    let Some(file) = session.file(id) else { continue };
                    if matches!(scope, Scope::SessionGroup(g) if catalog.ui_group(file.group) != g)
                        || codec.is_some() && file.codec != codec
                    {
                        continue;
                    }
                    if !matches!(file.status, FileStatus::Done | FileStatus::Optimal) || file.undone {
                        continue;
                    }
                    if let Some(path) = file.output.or(file.path) {
                        paths.push(path);
                    } else if let Some(bytes) = session.input_bytes(id) {
                        let mut item = Item { name: file.name.to_string_lossy().into_owned(), bytes };
                        if file.status == FileStatus::Done {
                            let Some((bytes, extension)) = session.output_bytes(id) else { continue };
                            item = item.with_output(bytes, &extension);
                        }
                        memory.push(item);
                    }
                }
                if !memory.is_empty() {
                    paths.extend(
                        export_files(&engine.paths().cache_dir.join("clipboard"), &memory)
                            .map_err(|e| format!("Cannot export: {e}"))?,
                    );
                }
                Ok(paths)
            };
            let _ = tx.send(prepare());
            shared.wake();
        })
        .map_err(|e| BackendError::Rejected(e.to_string()))?;
    Ok(rx)
}

fn read_files(paths: Vec<PathBuf>) -> Result<Vec<Item>, String> {
    let mut items = Vec::new();
    let mut left = MAX_CLIPBOARD_BYTES;
    for path in paths {
        if !path.is_absolute() || !path.is_file() {
            return Err(format!("File unavailable: {}", path.display()));
        }
        let mut bytes = Vec::new();
        fs::File::open(&path)
            .and_then(|file| file.take(left as u64 + 1).read_to_end(&mut bytes))
            .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
        left = left.checked_sub(bytes.len()).ok_or("Clipboard files exceed 1 GiB")?;
        let name = path.file_name().ok_or("Missing clipboard filename")?.to_string_lossy().into_owned();
        items.push(Item { name, bytes: bytes.into() });
    }
    if items.is_empty() {
        return Err("No files on the clipboard".into());
    }
    Ok(items)
}

/// Use the same signatures as the codecs, including XML declarations and comments
/// preceding an SVG root. The codec validates the complete document before publishing.
fn document_extension(text: &str) -> Option<&'static str> {
    let header = &text.as_bytes()[..text.len().min(4096)];
    if codec_images::svg::confidence(header) > 0 {
        Some("svg")
    } else if codec_misc::XML.sniff(header) > 0 {
        Some("xml")
    } else if codec_misc::JSON.sniff(header) > 0 {
        let mut lines = text.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|s| !s.is_empty());
        let json_lines = lines.clone().nth(1).is_some()
            && lines.all(|line| {
                line.starts_with(['{', '[']) && serde_json::from_str::<serde::de::IgnoredAny>(line).is_ok()
            });
        Some(if json_lines { "jsonl" } else { "json" })
    } else {
        None
    }
}

fn run(shared: &Arc<Shared>, content: ClipboardContent) -> PasteResult {
    let original = content.fingerprint();
    let image = matches!(&content, ClipboardContent::Image(_));
    let text = matches!(&content, ClipboardContent::Text(_));
    let items = match content {
        ClipboardContent::Text(value) => {
            let raw = value.trim_start_matches('\u{feff}');
            if let Some(paths) = uri::text_paths(raw) {
                return Ok(PasteOutput::Paths(paths));
            }
            let ext = document_extension(&value).ok_or("Paste a file, path, image, SVG, XML or JSON")?;
            vec![Item { name: format!("Clipboard.{ext}"), bytes: value.into_bytes().into() }]
        }
        ClipboardContent::Files(paths) if paths.iter().any(|p| p.is_dir()) => {
            return Ok(PasteOutput::Paths(paths));
        }
        ClipboardContent::Files(paths) => read_files(paths)?,
        ClipboardContent::Image(img) => {
            vec![Item { name: format!("Clipboard.{}", img.format.extension()), bytes: img.bytes.into() }]
        }
    };
    let (engine, session) = shared.session_blocking()?;
    let mut pending = Vec::<(FileId, Item)>::new();
    let mut before = 0;
    for item in items {
        before += item.bytes.len() as u64;
        let id = session.add_bytes(&item.name, item.bytes.clone()).map_err(|e| e.to_string())?;
        shared.last_pasted.store(id.0, Ordering::Release);
        pending.push((id, item));
    }
    let mut results = Vec::with_capacity(pending.len());
    let mut after = 0;
    for (id, mut item) in pending {
        loop {
            if shared.stopping() {
                return Err("Paste cancelled".into());
            }
            let info = session.file(id).ok_or("Pasted file removed")?;
            match info.status {
                FileStatus::Done => {
                    let (bytes, extension) = session.output_bytes(id).ok_or("Clipboard output unavailable")?;
                    item = item.with_output(bytes, &extension);
                    break;
                }
                FileStatus::Optimal => break,
                FileStatus::Failed | FileStatus::Cancelled | FileStatus::Unsupported => {
                    return Err(info.error.unwrap_or_else(|| format!("Could not compress {}", item.name)));
                }
                // Never wait for the entire session: an unrelated encode might take hours.
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        after += item.bytes.len() as u64;
        results.push(item);
    }

    let content = if text {
        let value = std::str::from_utf8(&results[0].bytes).map_err(|_| "Compressed document is not UTF-8")?;
        ClipboardContent::Text(value.to_owned())
    } else if image {
        let bytes = &results[0].bytes;
        let format = ImageFormat::sniff(bytes).ok_or("Compressed image cannot be put on the clipboard")?;
        ClipboardContent::Image(ClipboardImage { format, bytes: bytes.to_vec() })
    } else {
        let cache = engine.paths().cache_dir.join("clipboard");
        ClipboardContent::Files(
            export_files(&cache, &results).map_err(|e| format!("Cannot export clipboard files: {e}"))?,
        )
    };
    Ok(PasteOutput::Clipboard(
        content,
        format!("Copied · {}  {}", format_size(after), format_result(before, after)),
        original,
    ))
}

fn export_files(cache: &Path, items: &[Item]) -> io::Result<Vec<PathBuf>> {
    fs::create_dir_all(cache)?;
    // A clipboard owner can outlive our process. Expire only old private paste directories.
    for entry in fs::read_dir(cache)?.flatten() {
        if entry.file_name().to_string_lossy().starts_with("paste-")
            && entry.file_type().is_ok_and(|t| t.is_dir())
            && entry.metadata()?.modified()?.elapsed().is_ok_and(|age| age.as_secs() > 7 * 86400)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    let dir = tempfile::Builder::new().prefix("paste-").tempdir_in(cache)?;
    let mut paths = Vec::with_capacity(items.len());
    for item in items {
        let (stem, ext) = output::split_name(item.name.as_ref());
        let mut file = output::TempFile::create_in(dir.path())?;
        file.write_all(&item.bytes)?;
        file.finish()?;
        paths.push(output::publish_noclobber(file, dir.path(), stem, ext, OutputMode::Beside, &|_| false)?);
    }
    let _ = dir.keep();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_documents_use_the_normal_codec_signatures() {
        for (input, expected) in [
            (" {\"a\": 1 }", Some("json")),
            ("[\n  {\"a\":1},\n  {\"a\":2}\n]", Some("json")),
            ("{\"a\":1}\n{\"a\":2}", Some("jsonl")),
            ("<svg xmlns=\"http://www.w3.org/2000/svg\"><path/></svg>", Some("svg")),
            ("<?xml version=\"1.0\"?><root/>", Some("xml")),
            ("plain text", None),
            ("https://example.com/foo.png", None),
        ] {
            assert_eq!(document_extension(input), expected, "{input}");
        }
    }

    #[test]
    fn copying_same_name_twice_never_modifies_the_source() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("source.json");
        fs::write(&src, b"{   }").unwrap();
        let mut items = read_files(vec![src.clone(), src.clone()]).unwrap();
        for item in &mut items {
            item.bytes = Arc::from(&b"{}"[..]);
        }
        let paths = export_files(&temp.path().join("cache"), &items).unwrap();
        assert_ne!(paths[0], paths[1]);
        assert_eq!(fs::read(&paths[1]).unwrap(), b"{}");
        assert_eq!(fs::read(src).unwrap(), b"{   }");
    }
}
