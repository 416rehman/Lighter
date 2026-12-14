use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::SNIFF_LEN;

/// Seekable reader over an input.
pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

#[derive(Debug, Clone)]
enum InputKind {
    Path(PathBuf),
    Bytes(Arc<[u8]>),
}

/// The file a codec compresses: a path on disk or bytes in memory (clipboard, stdin, upload,
/// an image embedded in a PDF).
#[derive(Debug, Clone)]
pub struct InputSource {
    kind: InputKind,
    name: String,
    len: u64,
    header: Vec<u8>,
    scratch: PathBuf,
}

impl InputSource {
    /// `scratch` is a private, existing directory the codec may write large temporary files to.
    pub fn from_path(path: impl Into<PathBuf>, scratch: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let mut file = File::open(&path)?;
        let len = file.metadata()?.len();
        let mut header = vec![0u8; SNIFF_LEN.min(len as usize)];
        file.read_exact(&mut header)?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Ok(Self { kind: InputKind::Path(path), name, len, header, scratch: scratch.into() })
    }

    pub fn from_bytes(name: impl Into<String>, bytes: impl Into<Arc<[u8]>>, scratch: impl Into<PathBuf>) -> Self {
        let bytes: Arc<[u8]> = bytes.into();
        let header = bytes[..SNIFF_LEN.min(bytes.len())].to_vec();
        Self {
            len: bytes.len() as u64,
            kind: InputKind::Bytes(bytes),
            name: name.into(),
            header,
            scratch: scratch.into(),
        }
    }

    /// File name including extension (`hero_a.png`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Lowercase extension without the dot, or empty.
    pub fn extension(&self) -> String {
        Path::new(&self.name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The first ≤ 4 KiB.
    pub fn header(&self) -> &[u8] {
        &self.header
    }

    /// The on-disk path, when the input is a file.
    pub fn path(&self) -> Option<&Path> {
        match &self.kind {
            InputKind::Path(p) => Some(p),
            InputKind::Bytes(_) => None,
        }
    }

    /// In-memory bytes, when the input is not a file.
    pub fn bytes(&self) -> Option<&Arc<[u8]>> {
        match &self.kind {
            InputKind::Path(_) => None,
            InputKind::Bytes(b) => Some(b),
        }
    }

    pub fn scratch(&self) -> &Path {
        &self.scratch
    }

    /// The whole input. Refuses inputs larger than `limit` bytes.
    pub fn read_all(&self, limit: u64) -> io::Result<Cow<'_, [u8]>> {
        if self.len > limit {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                format!("input is {} bytes, limit for in-memory processing is {limit}", self.len),
            ));
        }
        match &self.kind {
            InputKind::Bytes(b) => Ok(Cow::Borrowed(b)),
            InputKind::Path(p) => {
                let mut buf = Vec::with_capacity(self.len as usize);
                File::open(p)?.read_to_end(&mut buf)?;
                Ok(Cow::Owned(buf))
            }
        }
    }

    pub fn open(&self) -> io::Result<Box<dyn ReadSeek>> {
        match &self.kind {
            InputKind::Bytes(b) => Ok(Box::new(Cursor::new(Arc::clone(b)))),
            InputKind::Path(p) => Ok(Box::new(File::open(p)?)),
        }
    }

    /// A path to the input, writing in-memory bytes to the scratch directory if needed
    /// (tools such as FFmpeg need a seekable file).
    pub fn materialize(&self) -> io::Result<PathBuf> {
        match &self.kind {
            InputKind::Path(p) => Ok(p.clone()),
            InputKind::Bytes(b) => {
                let ext = self.extension();
                let file = self.scratch.join(format!(
                    "input-{:016x}.{}",
                    fnv1a(&self.name) ^ b.len() as u64,
                    if ext.is_empty() { "bin" } else { &ext }
                ));
                std::fs::write(&file, b)?;
                Ok(file)
            }
        }
    }
}

fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// Where the compressed result is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputData {
    Bytes(Vec<u8>),
    /// A file the codec wrote inside the input's scratch directory. The core moves it.
    File(PathBuf),
}

/// The result of a compression.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputMeta {
    pub data: OutputData,
    /// Lowercase output extension without the leading dot. Empty, or equal to the input's
    /// extension (`InputSource::extension`, its last part), when the format did not change; the
    /// output then keeps the input's whole extension as spelled on disk (`Logs.TAR.GZ` →
    /// `Logs.lighter.TAR.GZ`).
    ///
    /// When the format changes, give the new extension. A compression suffix after a short inner
    /// extension counts as part of the extension (`.tar.gz`, `.sql.xz`), as in browsers'
    /// download naming, so:
    /// - a whole extension replaces the input's whole one: `webp` for `photo.png`, `tar.zst` for
    ///   `logs.tgz` or `logs.tar` (→ `logs.lighter.tar.zst`);
    /// - a lone compression suffix replaces only the input's suffix: `zst` for `logs.tar.gz`
    ///   gives `logs.lighter.tar.zst`.
    ///
    /// ASCII letters and digits in dot-separated parts, at most 16 characters in all.
    pub extension: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// SSIMULACRA2 of the output against the input for lossy image output; 100 for lossless.
    pub ssimulacra2: Option<f32>,
    pub duration_ms: Option<u64>,
    /// The encoder actually applied an explicit resize, crop or trim. The caller can
    /// keep this edit even when its encoded representation is larger than the input.
    pub transformed: bool,
    /// Short human notes (`"target not reachable"`, `"converted CMYK JPEG to RGB"`).
    pub notes: Vec<String>,
}

impl OutputMeta {
    pub fn bytes(data: Vec<u8>, extension: impl Into<String>) -> Self {
        Self {
            data: OutputData::Bytes(data),
            extension: extension.into(),
            width: None,
            height: None,
            ssimulacra2: None,
            duration_ms: None,
            transformed: false,
            notes: Vec::new(),
        }
    }

    pub fn file(path: PathBuf, extension: impl Into<String>) -> Self {
        Self { data: OutputData::File(path), ..Self::bytes(Vec::new(), extension) }
    }

    pub fn with_dimensions(mut self, width: u32, height: u32) -> Self {
        self.width = Some(width);
        self.height = Some(height);
        self
    }

    pub fn with_ssimulacra2(mut self, score: f32) -> Self {
        self.ssimulacra2 = Some(score);
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Size of the output in bytes.
    pub fn len(&self) -> io::Result<u64> {
        match &self.data {
            OutputData::Bytes(b) => Ok(b.len() as u64),
            OutputData::File(p) => Ok(std::fs::metadata(p)?.len()),
        }
    }

    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_input() {
        let dir = std::env::temp_dir();
        let src = InputSource::from_bytes("Hero.PNG", vec![1u8, 2, 3], &dir);
        assert_eq!(src.extension(), "png");
        assert_eq!(src.header(), &[1, 2, 3]);
        assert_eq!(&*src.read_all(10).unwrap(), &[1, 2, 3]);
        assert!(src.read_all(2).is_err());
        let mut r = src.open().unwrap();
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        assert_eq!(v, vec![1, 2, 3]);
    }

    #[test]
    fn path_input_reads_header() {
        let dir = std::env::temp_dir().join(format!("lighter-sdk-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.bin");
        std::fs::write(&file, vec![7u8; 5000]).unwrap();
        let src = InputSource::from_path(&file, &dir).unwrap();
        assert_eq!(src.len(), 5000);
        assert_eq!(src.header().len(), crate::SNIFF_LEN);
        assert_eq!(src.materialize().unwrap(), file);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
