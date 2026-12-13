//! Frames exchanged between the core and `lighter-worker[-gpl]` over the worker's stdin and
//! stdout.
//!
//! A frame is a `u32` little-endian length (kind byte + payload), the kind byte, then the
//! payload. Every header is checked against a per-kind size cap before any payload byte is read,
//! so a misbehaving peer can never make the reader allocate more than [`MAX_FRAME_LEN`].
//!
//! Beyond the kinds listed in the architecture document the worker also sends
//! [`FrameKind::Ready`] once after its sandbox is in place (protocol version and the lockdown it
//! applied), and [`FrameKind::Waveform`] / [`FrameKind::PageAspect`] for the two non-RGBA
//! [`Preview`](lighter_plugin_sdk::Preview) variants.

use std::fmt;
use std::io::{self, Read, Write};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use lighter_plugin_sdk::{CodecError, OutputData, OutputMeta, ResolvedConfig};
use serde::{Deserialize, Serialize};

/// Bumped on any incompatible change; the core refuses workers that report another version.
/// 2: the config encoding marks declared defaults, compound output extensions, `AlreadyOptimal`.
pub const PROTOCOL_VERSION: u32 = 3;
/// Largest `InputChunk` / `OutputChunk` payload.
pub const MAX_CHUNK_LEN: usize = 1 << 20;
/// Longest preview edge a worker sends (sessions ask for at most 2048 px).
pub const MAX_PREVIEW_EDGE: u32 = lighter_plugin_sdk::common::PREVIEW_EDGE_MAX;
/// Largest RGBA preview in pixels.
pub const MAX_PREVIEW_PIXELS: usize = (MAX_PREVIEW_EDGE as usize) * (MAX_PREVIEW_EDGE as usize);
/// Largest waveform preview in buckets.
pub const MAX_WAVEFORM_BUCKETS: usize = 4096;
/// Largest `Log` payload in bytes.
pub const MAX_LOG_LEN: usize = 16 * 1024;
/// Largest JSON control payload (`Request`, `OutputMeta`, `Error`, `Ready`).
pub const MAX_JSON_LEN: usize = 64 * 1024;
/// Largest frame in either direction, kind byte included.
pub const MAX_FRAME_LEN: usize = 1 + PREVIEW_HEADER_LEN + MAX_PREVIEW_PIXELS * 4;

const PREVIEW_HEADER_LEN: usize = 4;
/// Payload buffer kept between frames; a larger one (a big preview) is released at the next frame.
const RETAINED_BUFFER: usize = 1 << 20;
const MAX_CODEC_ID_LEN: usize = 64;
const MAX_NAME_LEN: usize = 4096;
const MAX_EXTENSION_LEN: usize = 16;
const MAX_NOTES: usize = 32;
const MAX_NOTE_LEN: usize = 1024;
const MAX_SANDBOX_FEATURES: usize = 32;

/// Frame kinds. `0x0_` travel core → worker, `0x1_` worker → core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameKind {
    Request = 0x01,
    InputChunk = 0x02,
    InputEnd = 0x03,
    Progress = 0x10,
    Preview = 0x11,
    Log = 0x12,
    OutputMeta = 0x13,
    OutputChunk = 0x14,
    OutputEnd = 0x15,
    Error = 0x16,
    Waveform = 0x17,
    PageAspect = 0x18,
    Ready = 0x1F,
}

/// Which side sends a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    ToWorker,
    ToCore,
}

impl FrameKind {
    pub fn from_u8(byte: u8) -> Option<Self> {
        Some(match byte {
            0x01 => Self::Request,
            0x02 => Self::InputChunk,
            0x03 => Self::InputEnd,
            0x10 => Self::Progress,
            0x11 => Self::Preview,
            0x12 => Self::Log,
            0x13 => Self::OutputMeta,
            0x14 => Self::OutputChunk,
            0x15 => Self::OutputEnd,
            0x16 => Self::Error,
            0x17 => Self::Waveform,
            0x18 => Self::PageAspect,
            0x1F => Self::Ready,
            _ => return None,
        })
    }

    pub fn direction(self) -> Direction {
        if (self as u8) < 0x10 { Direction::ToWorker } else { Direction::ToCore }
    }

    /// Inclusive payload length bounds.
    fn payload_bounds(self) -> (usize, usize) {
        match self {
            Self::Request | Self::OutputMeta | Self::Error | Self::Ready => (2, MAX_JSON_LEN),
            Self::InputChunk | Self::OutputChunk => (1, MAX_CHUNK_LEN),
            Self::InputEnd | Self::OutputEnd => (0, 0),
            Self::Progress => (1, 1),
            Self::Preview => (PREVIEW_HEADER_LEN + 4, PREVIEW_HEADER_LEN + MAX_PREVIEW_PIXELS * 4),
            Self::Log => (0, MAX_LOG_LEN),
            Self::Waveform => (1, MAX_WAVEFORM_BUCKETS),
            Self::PageAspect => (12, 12),
        }
    }
}

/// A frame that could not be read or does not follow the protocol.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("worker pipe failed: {0}")]
    Io(#[from] io::Error),
    #[error("the pipe closed in the middle of a frame")]
    Truncated,
    #[error("unknown frame kind 0x{0:02x}")]
    UnknownKind(u8),
    #[error("frame length {0} is invalid")]
    BadLength(u32),
    #[error("{0:?} frames are not valid in this direction")]
    WrongDirection(FrameKind),
    #[error("{kind:?} frame with a {len}-byte payload is outside {min}..={max} bytes")]
    Size { kind: FrameKind, len: usize, min: usize, max: usize },
    #[error("malformed {0:?} frame: {1}")]
    Malformed(FrameKind, String),
    #[error("unexpected {0:?} frame: {1}")]
    Unexpected(FrameKind, &'static str),
}

impl ProtocolError {
    fn malformed(kind: FrameKind, detail: impl fmt::Display) -> Self {
        Self::Malformed(kind, detail.to_string())
    }
}

/// A job for the worker (`0x01 Request`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub codec: String,
    pub name: String,
    /// Exact number of input bytes that follow in `InputChunk` frames.
    pub len: u64,
    /// Base64 of [`ResolvedConfig::encode`].
    pub config: String,
}

impl Request {
    pub fn new(codec: &str, name: &str, len: u64, config: &ResolvedConfig) -> Self {
        Self { codec: codec.to_owned(), name: name.to_owned(), len, config: BASE64.encode(config.encode()) }
    }

    pub fn resolved_config(&self) -> Result<ResolvedConfig, ProtocolError> {
        let raw = BASE64.decode(&self.config).map_err(|e| ProtocolError::malformed(FrameKind::Request, e))?;
        ResolvedConfig::decode(&raw).map_err(|e| ProtocolError::malformed(FrameKind::Request, e))
    }

    fn validate(&self) -> Result<(), String> {
        if self.codec.is_empty() || self.codec.len() > MAX_CODEC_ID_LEN {
            return Err(format!("codec id must be 1..={MAX_CODEC_ID_LEN} bytes"));
        }
        if !self.codec.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err("codec id has characters outside [a-z0-9._-]".into());
        }
        if self.name.len() > MAX_NAME_LEN || self.name.contains('\0') {
            return Err(format!("file name must be at most {MAX_NAME_LEN} bytes without NUL"));
        }
        Ok(())
    }
}

/// The worker's handshake (`0x1F Ready`), sent once after its sandbox is applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ready {
    pub protocol: u32,
    pub pid: u32,
    /// Sandbox measures in force, e.g. `low-integrity`, `win32k-disabled`, `seccomp`.
    pub sandbox: Vec<String>,
}

/// Everything about the output except its bytes (`0x13 OutputMeta`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputHeader {
    /// Exact number of output bytes that follow in `OutputChunk` frames.
    pub len: u64,
    pub extension: String,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub ssimulacra2: Option<f32>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub transformed: bool,
    #[serde(default)]
    pub notes: Vec<String>,
}

impl OutputHeader {
    /// Describes `meta` for the wire, dropping what the limits do not allow: notes beyond the
    /// count or length cap, trailing notes whose JSON escaping would overflow the frame, and a
    /// non-finite score. The extension is checked by the reader.
    pub fn from_meta(meta: &OutputMeta, len: u64) -> Self {
        let mut header = Self {
            len,
            extension: meta.extension.clone(),
            width: meta.width,
            height: meta.height,
            ssimulacra2: meta.ssimulacra2.filter(|s| s.is_finite()),
            duration_ms: meta.duration_ms,
            transformed: meta.transformed,
            notes: meta.notes.iter().take(MAX_NOTES).map(|n| truncate_utf8(n, MAX_NOTE_LEN).to_owned()).collect(),
        };
        while !header.notes.is_empty() && !serde_json::to_vec(&header).is_ok_and(|json| json.len() <= MAX_JSON_LEN) {
            header.notes.pop();
        }
        header
    }

    pub fn into_meta(self, data: OutputData) -> OutputMeta {
        OutputMeta {
            data,
            extension: self.extension,
            width: self.width,
            height: self.height,
            ssimulacra2: self.ssimulacra2,
            duration_ms: self.duration_ms,
            transformed: self.transformed,
            notes: self.notes,
        }
    }

    fn validate(&self) -> Result<(), String> {
        validate_extension(&self.extension)?;
        if self.notes.len() > MAX_NOTES || self.notes.iter().any(|n| n.len() > MAX_NOTE_LEN) {
            return Err(format!("at most {MAX_NOTES} notes of {MAX_NOTE_LEN} bytes are allowed"));
        }
        if self.ssimulacra2.is_some_and(|s| !s.is_finite()) {
            return Err("ssimulacra2 must be finite".into());
        }
        Ok(())
    }
}

/// Output extensions are lowercase ASCII letters and digits; anything else would let a worker
/// influence the output path.
pub fn validate_extension(ext: &str) -> Result<(), String> {
    let part_ok = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if ext.len() > MAX_EXTENSION_LEN || !(ext.is_empty() || ext.split('.').all(part_ok)) {
        return Err(format!(
            "extension {ext:?} must be at most {MAX_EXTENSION_LEN} characters of [a-z0-9] in dot-separated parts"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorBody {
    kind: String,
    message: String,
}

const ERROR_KINDS: [&str; 9] = [
    "Unsupported",
    "Corrupt",
    "LimitExceeded",
    "Cancelled",
    "EngineUnavailable",
    "Tool",
    "Io",
    "Other",
    "AlreadyOptimal",
];

/// Frames the core sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreMessage<'a> {
    Request(Request),
    InputChunk(&'a [u8]),
    InputEnd,
}

/// Frames the worker sends.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkerMessage<'a> {
    Ready(Ready),
    Progress(u8),
    Preview { width: u16, height: u16, rgba: &'a [u8] },
    Waveform(&'a [u8]),
    PageAspect { width_pt: f32, height_pt: f32, pages: u32 },
    Log(&'a str),
    OutputMeta(OutputHeader),
    OutputChunk(&'a [u8]),
    OutputEnd,
    Error(CodecError),
}

/// A validated frame header; the payload has not been read yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub kind: FrameKind,
    pub len: usize,
}

/// Reads frames, reusing one payload buffer.
#[derive(Debug)]
pub struct FrameReader<R> {
    inner: R,
    buf: Vec<u8>,
}

impl<R: Read> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, buf: Vec::new() }
    }

    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    pub fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    pub fn into_inner(self) -> R {
        self.inner
    }

    /// The next header, or `None` when the pipe closed cleanly between frames.
    pub fn read_header(&mut self, expected: Direction) -> Result<Option<FrameHeader>, ProtocolError> {
        let mut head = [0u8; 5];
        let got = read_full(&mut self.inner, &mut head)?;
        if got == 0 {
            return Ok(None);
        }
        if got < head.len() {
            return Err(ProtocolError::Truncated);
        }
        let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        if len == 0 || len as usize > MAX_FRAME_LEN {
            return Err(ProtocolError::BadLength(len));
        }
        let kind = FrameKind::from_u8(head[4]).ok_or(ProtocolError::UnknownKind(head[4]))?;
        if kind.direction() != expected {
            return Err(ProtocolError::WrongDirection(kind));
        }
        let payload = len as usize - 1;
        let (min, max) = kind.payload_bounds();
        if payload < min || payload > max {
            return Err(ProtocolError::Size { kind, len: payload, min, max });
        }
        Ok(Some(FrameHeader { kind, len: payload }))
    }

    /// Reads the payload of `header` into the internal buffer.
    pub fn read_payload(&mut self, header: FrameHeader) -> Result<&[u8], ProtocolError> {
        if self.buf.capacity() > RETAINED_BUFFER && header.len <= RETAINED_BUFFER {
            self.buf = Vec::new();
        }
        self.buf.clear();
        self.buf.resize(header.len, 0);
        read_exact(&mut self.inner, &mut self.buf)?;
        Ok(&self.buf)
    }

    /// Reads the payload of `header` straight into `dest` (exactly `header.len` bytes).
    pub fn read_payload_into(&mut self, header: FrameHeader, dest: &mut [u8]) -> Result<(), ProtocolError> {
        debug_assert_eq!(dest.len(), header.len);
        read_exact(&mut self.inner, dest)
    }

    /// Appends the payload of `header` to `dest` without an intermediate copy.
    pub fn append_payload(&mut self, header: FrameHeader, dest: &mut Vec<u8>) -> Result<(), ProtocolError> {
        let start = dest.len();
        let read = (&mut self.inner).take(header.len as u64).read_to_end(dest)?;
        if read != header.len {
            dest.truncate(start);
            return Err(ProtocolError::Truncated);
        }
        Ok(())
    }

    /// The next core → worker message.
    pub fn next_core(&mut self) -> Result<Option<CoreMessage<'_>>, ProtocolError> {
        let Some(header) = self.read_header(Direction::ToWorker)? else { return Ok(None) };
        let payload = self.read_payload(header)?;
        parse_core(header.kind, payload).map(Some)
    }

    /// The next worker → core message.
    pub fn next_worker(&mut self) -> Result<Option<WorkerMessage<'_>>, ProtocolError> {
        let Some(header) = self.read_header(Direction::ToCore)? else { return Ok(None) };
        let payload = self.read_payload(header)?;
        parse_worker(header.kind, payload).map(Some)
    }
}

/// Decodes a core → worker payload.
pub fn parse_core(kind: FrameKind, payload: &[u8]) -> Result<CoreMessage<'_>, ProtocolError> {
    match kind {
        FrameKind::Request => {
            let request: Request = parse_json(kind, payload)?;
            request.validate().map_err(|e| ProtocolError::Malformed(kind, e))?;
            Ok(CoreMessage::Request(request))
        }
        FrameKind::InputChunk => Ok(CoreMessage::InputChunk(payload)),
        FrameKind::InputEnd => Ok(CoreMessage::InputEnd),
        other => Err(ProtocolError::WrongDirection(other)),
    }
}

/// Decodes a worker → core payload.
pub fn parse_worker(kind: FrameKind, payload: &[u8]) -> Result<WorkerMessage<'_>, ProtocolError> {
    match kind {
        FrameKind::Ready => {
            let ready: Ready = parse_json(kind, payload)?;
            if ready.sandbox.len() > MAX_SANDBOX_FEATURES || ready.sandbox.iter().any(|s| s.len() > 64) {
                return Err(ProtocolError::malformed(kind, "sandbox list too long"));
            }
            Ok(WorkerMessage::Ready(ready))
        }
        FrameKind::Progress => {
            let value = payload[0];
            if value > 100 {
                return Err(ProtocolError::malformed(kind, format!("progress {value} is above 100")));
            }
            Ok(WorkerMessage::Progress(value))
        }
        FrameKind::Preview => {
            let width = u16::from_le_bytes([payload[0], payload[1]]);
            let height = u16::from_le_bytes([payload[2], payload[3]]);
            let rgba = &payload[PREVIEW_HEADER_LEN..];
            let pixels = width as usize * height as usize;
            let long_edge = u32::from(width.max(height));
            if width == 0 || height == 0 || long_edge > MAX_PREVIEW_EDGE || rgba.len() != pixels * 4 {
                return Err(ProtocolError::malformed(
                    kind,
                    format!("{width}x{height} preview with {} pixel bytes", rgba.len()),
                ));
            }
            Ok(WorkerMessage::Preview { width, height, rgba })
        }
        FrameKind::Waveform => Ok(WorkerMessage::Waveform(payload)),
        FrameKind::PageAspect => {
            let width_pt = f32::from_le_bytes(payload[0..4].try_into().expect("4 bytes"));
            let height_pt = f32::from_le_bytes(payload[4..8].try_into().expect("4 bytes"));
            let pages = u32::from_le_bytes(payload[8..12].try_into().expect("4 bytes"));
            let valid = |v: f32| v.is_finite() && v > 0.0;
            if !valid(width_pt) || !valid(height_pt) {
                return Err(ProtocolError::malformed(kind, "page size must be finite and positive"));
            }
            Ok(WorkerMessage::PageAspect { width_pt, height_pt, pages })
        }
        FrameKind::Log => {
            let text = std::str::from_utf8(payload).map_err(|e| ProtocolError::malformed(kind, e))?;
            Ok(WorkerMessage::Log(text))
        }
        FrameKind::OutputMeta => {
            let header: OutputHeader = parse_json(kind, payload)?;
            header.validate().map_err(|e| ProtocolError::Malformed(kind, e))?;
            Ok(WorkerMessage::OutputMeta(header))
        }
        FrameKind::OutputChunk => Ok(WorkerMessage::OutputChunk(payload)),
        FrameKind::OutputEnd => Ok(WorkerMessage::OutputEnd),
        FrameKind::Error => {
            let body: ErrorBody = parse_json(kind, payload)?;
            if !ERROR_KINDS.contains(&body.kind.as_str()) {
                return Err(ProtocolError::malformed(kind, format!("unknown error kind {:?}", body.kind)));
            }
            Ok(WorkerMessage::Error(CodecError::from_parts(&body.kind, body.message)))
        }
        other => Err(ProtocolError::WrongDirection(other)),
    }
}

fn parse_json<'de, T: Deserialize<'de>>(kind: FrameKind, payload: &'de [u8]) -> Result<T, ProtocolError> {
    serde_json::from_slice(payload).map_err(|e| ProtocolError::malformed(kind, e))
}

/// Writes one frame whose payload is the concatenation of `parts`.
pub fn write_frame(out: &mut impl Write, kind: FrameKind, parts: &[&[u8]]) -> io::Result<()> {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    let (min, max) = kind.payload_bounds();
    if len < min || len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{kind:?} payload of {len} bytes is outside {min}..={max}"),
        ));
    }
    let mut head = [0u8; 5];
    head[..4].copy_from_slice(&(len as u32 + 1).to_le_bytes());
    head[4] = kind as u8;
    out.write_all(&head)?;
    for part in parts {
        out.write_all(part)?;
    }
    Ok(())
}

fn write_json(out: &mut impl Write, kind: FrameKind, value: &impl Serialize) -> io::Result<()> {
    let json = serde_json::to_vec(value).map_err(io::Error::other)?;
    write_frame(out, kind, &[&json])
}

pub fn write_request(out: &mut impl Write, request: &Request) -> io::Result<()> {
    request.validate().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    write_json(out, FrameKind::Request, request)
}

pub fn write_ready(out: &mut impl Write, ready: &Ready) -> io::Result<()> {
    write_json(out, FrameKind::Ready, ready)
}

pub fn write_progress(out: &mut impl Write, percent: u8) -> io::Result<()> {
    write_frame(out, FrameKind::Progress, &[&[percent.min(100)]])
}

pub fn write_preview(out: &mut impl Write, width: u16, height: u16, rgba: &[u8]) -> io::Result<()> {
    let long_edge = u32::from(width.max(height));
    if width == 0
        || height == 0
        || long_edge > MAX_PREVIEW_EDGE
        || rgba.len() != usize::from(width) * usize::from(height) * 4
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{width}x{height} preview with {} pixel bytes does not fit the protocol", rgba.len()),
        ));
    }
    let mut head = [0u8; PREVIEW_HEADER_LEN];
    head[..2].copy_from_slice(&width.to_le_bytes());
    head[2..].copy_from_slice(&height.to_le_bytes());
    write_frame(out, FrameKind::Preview, &[&head, rgba])
}

pub fn write_page_aspect(out: &mut impl Write, width_pt: f32, height_pt: f32, pages: u32) -> io::Result<()> {
    let mut payload = [0u8; 12];
    payload[0..4].copy_from_slice(&width_pt.to_le_bytes());
    payload[4..8].copy_from_slice(&height_pt.to_le_bytes());
    payload[8..12].copy_from_slice(&pages.to_le_bytes());
    write_frame(out, FrameKind::PageAspect, &[&payload])
}

/// Writes `message`, cut at a character boundary to [`MAX_LOG_LEN`].
pub fn write_log(out: &mut impl Write, message: &str) -> io::Result<()> {
    write_frame(out, FrameKind::Log, &[truncate_utf8(message, MAX_LOG_LEN).as_bytes()])
}

pub fn write_output_meta(out: &mut impl Write, header: &OutputHeader) -> io::Result<()> {
    header.validate().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    write_json(out, FrameKind::OutputMeta, header)
}

/// Writes an `Error` frame; the message is cut to fit the frame.
pub fn write_error(out: &mut impl Write, error: &CodecError) -> io::Result<()> {
    let body = ErrorBody {
        kind: error.kind().to_owned(),
        message: truncate_utf8(error.message(), MAX_JSON_LEN / 8).to_owned(),
    };
    write_json(out, FrameKind::Error, &body)
}

/// Writes `data` as `InputChunk`s or `OutputChunk`s of at most [`MAX_CHUNK_LEN`] bytes.
pub fn write_chunks(out: &mut impl Write, kind: FrameKind, data: &[u8]) -> io::Result<()> {
    debug_assert!(matches!(kind, FrameKind::InputChunk | FrameKind::OutputChunk));
    for chunk in data.chunks(MAX_CHUNK_LEN) {
        write_frame(out, kind, &[chunk])?;
    }
    Ok(())
}

/// Cuts `s` to at most `max` bytes at a character boundary.
pub fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Like `read_exact`, but returns how many bytes were read before a clean EOF.
fn read_full(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // Windows reports a closed anonymous pipe as BrokenPipe rather than EOF.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn read_exact(reader: &mut impl Read, buf: &mut [u8]) -> Result<(), ProtocolError> {
    if read_full(reader, buf)? < buf.len() {
        return Err(ProtocolError::Truncated);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::ParamValue;

    fn config() -> ResolvedConfig {
        ResolvedConfig::new().with("intensity", ParamValue::Enum(2)).with("max_size", ParamValue::ByteSize(Some(10)))
    }

    #[test]
    fn core_frames_roundtrip() {
        let request = Request::new("jpeg", "a photo.jpg", 3, &config());
        let mut wire = Vec::new();
        write_request(&mut wire, &request).unwrap();
        write_chunks(&mut wire, FrameKind::InputChunk, &[1, 2, 3]).unwrap();
        write_frame(&mut wire, FrameKind::InputEnd, &[]).unwrap();

        let mut reader = FrameReader::new(wire.as_slice());
        match reader.next_core().unwrap().unwrap() {
            CoreMessage::Request(r) => {
                assert_eq!(r, request);
                assert_eq!(r.resolved_config().unwrap(), config());
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(reader.next_core().unwrap().unwrap(), CoreMessage::InputChunk(&[1, 2, 3]));
        assert_eq!(reader.next_core().unwrap().unwrap(), CoreMessage::InputEnd);
        assert!(reader.next_core().unwrap().is_none());
    }

    #[test]
    fn worker_frames_roundtrip() {
        let mut wire = Vec::new();
        let ready = Ready { protocol: PROTOCOL_VERSION, pid: 42, sandbox: vec!["low-integrity".into()] };
        write_ready(&mut wire, &ready).unwrap();
        write_progress(&mut wire, 37).unwrap();
        write_preview(&mut wire, 2, 1, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        write_frame(&mut wire, FrameKind::Waveform, &[&[0, 128, 255]]).unwrap();
        write_page_aspect(&mut wire, 595.0, 842.0, 3).unwrap();
        write_log(&mut wire, "hello").unwrap();
        let header = OutputHeader {
            len: 5,
            extension: "webp".into(),
            width: Some(2),
            height: Some(1),
            ssimulacra2: Some(88.5),
            duration_ms: None,
            transformed: true,
            notes: vec!["converted".into()],
        };
        write_output_meta(&mut wire, &header).unwrap();
        write_chunks(&mut wire, FrameKind::OutputChunk, b"hello").unwrap();
        write_frame(&mut wire, FrameKind::OutputEnd, &[]).unwrap();
        write_error(&mut wire, &CodecError::Corrupt("bad marker".into())).unwrap();

        let mut reader = FrameReader::new(wire.as_slice());
        let mut next = || reader.next_worker().unwrap().unwrap().clone_owned();
        assert_eq!(next(), Owned::Ready(ready));
        assert_eq!(next(), Owned::Progress(37));
        assert_eq!(next(), Owned::Preview(2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8]));
        assert_eq!(next(), Owned::Waveform(vec![0, 128, 255]));
        assert_eq!(next(), Owned::PageAspect(595.0, 842.0, 3));
        assert_eq!(next(), Owned::Log("hello".into()));
        assert_eq!(next(), Owned::OutputMeta(header));
        assert_eq!(next(), Owned::OutputChunk(b"hello".to_vec()));
        assert_eq!(next(), Owned::OutputEnd);
        assert_eq!(next(), Owned::Error(CodecError::Corrupt("bad marker".into())));
    }

    #[derive(Debug, PartialEq)]
    enum Owned {
        Ready(Ready),
        Progress(u8),
        Preview(u16, u16, Vec<u8>),
        Waveform(Vec<u8>),
        PageAspect(f32, f32, u32),
        Log(String),
        OutputMeta(OutputHeader),
        OutputChunk(Vec<u8>),
        OutputEnd,
        Error(CodecError),
    }

    impl WorkerMessage<'_> {
        fn clone_owned(&self) -> Owned {
            match self {
                WorkerMessage::Ready(r) => Owned::Ready(r.clone()),
                WorkerMessage::Progress(p) => Owned::Progress(*p),
                WorkerMessage::Preview { width, height, rgba } => Owned::Preview(*width, *height, rgba.to_vec()),
                WorkerMessage::Waveform(p) => Owned::Waveform(p.to_vec()),
                WorkerMessage::PageAspect { width_pt, height_pt, pages } => {
                    Owned::PageAspect(*width_pt, *height_pt, *pages)
                }
                WorkerMessage::Log(s) => Owned::Log((*s).to_owned()),
                WorkerMessage::OutputMeta(h) => Owned::OutputMeta(h.clone()),
                WorkerMessage::OutputChunk(c) => Owned::OutputChunk(c.to_vec()),
                WorkerMessage::OutputEnd => Owned::OutputEnd,
                WorkerMessage::Error(e) => Owned::Error(e.clone()),
            }
        }
    }

    #[test]
    fn large_data_is_split_into_chunks() {
        let data: Vec<u8> = (0..MAX_CHUNK_LEN * 2 + 17).map(|i| (i % 251) as u8).collect();
        let mut wire = Vec::new();
        write_chunks(&mut wire, FrameKind::OutputChunk, &data).unwrap();
        let mut reader = FrameReader::new(wire.as_slice());
        let mut out = Vec::new();
        let mut frames = 0;
        while let Some(header) = reader.read_header(Direction::ToCore).unwrap() {
            assert_eq!(header.kind, FrameKind::OutputChunk);
            assert!(header.len <= MAX_CHUNK_LEN);
            reader.append_payload(header, &mut out).unwrap();
            frames += 1;
        }
        assert_eq!(frames, 3);
        assert_eq!(out, data);
    }

    #[test]
    fn oversized_and_mis_sized_frames_are_rejected_before_reading_the_payload() {
        // A header claiming 4 GiB must not allocate.
        let mut wire = u32::MAX.to_le_bytes().to_vec();
        wire.push(FrameKind::OutputChunk as u8);
        assert!(matches!(
            FrameReader::new(wire.as_slice()).read_header(Direction::ToCore),
            Err(ProtocolError::BadLength(_))
        ));

        let mut wire = ((MAX_CHUNK_LEN + 2) as u32).to_le_bytes().to_vec();
        wire.push(FrameKind::OutputChunk as u8);
        assert!(matches!(
            FrameReader::new(wire.as_slice()).read_header(Direction::ToCore),
            Err(ProtocolError::Size { .. })
        ));

        let mut wire = 3u32.to_le_bytes().to_vec();
        wire.extend_from_slice(&[FrameKind::Progress as u8, 1, 2]);
        assert!(matches!(
            FrameReader::new(wire.as_slice()).read_header(Direction::ToCore),
            Err(ProtocolError::Size { .. })
        ));

        let mut wire = 1u32.to_le_bytes().to_vec();
        wire.push(0x7E);
        assert!(matches!(
            FrameReader::new(wire.as_slice()).read_header(Direction::ToCore),
            Err(ProtocolError::UnknownKind(0x7E))
        ));

        let mut wire = 0u32.to_le_bytes().to_vec();
        wire.push(0);
        assert!(matches!(
            FrameReader::new(wire.as_slice()).read_header(Direction::ToCore),
            Err(ProtocolError::BadLength(0))
        ));
    }

    #[test]
    fn writers_refuse_out_of_range_payloads() {
        let mut sink = Vec::new();
        assert!(write_frame(&mut sink, FrameKind::OutputChunk, &[&vec![0; MAX_CHUNK_LEN + 1]]).is_err());
        assert!(write_frame(&mut sink, FrameKind::OutputChunk, &[]).is_err());
        assert!(write_preview(&mut sink, 2049, 1, &[0; 2049 * 4]).is_err());
        assert!(write_preview(&mut sink, 2, 2, &[0; 15]).is_err());
        assert!(write_preview(&mut sink, 0, 2, &[]).is_err());
        assert!(write_request(&mut sink, &Request::new("../x", "a", 0, &config())).is_err());
        assert!(sink.is_empty());
    }

    #[test]
    fn largest_preview_roundtrips() {
        let edge = MAX_PREVIEW_EDGE as u16;
        let rgba = vec![7u8; MAX_PREVIEW_PIXELS * 4];
        let mut wire = Vec::new();
        write_preview(&mut wire, edge, edge, &rgba).unwrap();
        assert_eq!(wire.len(), 5 + PREVIEW_HEADER_LEN + rgba.len());
        let mut reader = FrameReader::new(wire.as_slice());
        match reader.next_worker().unwrap().unwrap() {
            WorkerMessage::Preview { width, height, rgba: got } => {
                assert_eq!((width, height), (edge, edge));
                assert_eq!(got.len(), rgba.len());
            }
            other => panic!("unexpected {other:?}"),
        }
        // A wide strip within the pixel budget but beyond the edge cap is refused.
        let wide =
            [4096u16.to_le_bytes(), 1u16.to_le_bytes()].concat().into_iter().chain([0; 4096 * 4]).collect::<Vec<_>>();
        assert!(parse_worker(FrameKind::Preview, &wide).is_err());
    }

    #[test]
    fn big_payload_buffers_are_released() {
        let mut wire = Vec::new();
        write_preview(&mut wire, 1024, 1024, &vec![1u8; 1024 * 1024 * 4]).unwrap();
        write_progress(&mut wire, 5).unwrap();
        let mut reader = FrameReader::new(wire.as_slice());
        assert!(matches!(reader.next_worker().unwrap(), Some(WorkerMessage::Preview { .. })));
        assert!(reader.buf.capacity() > RETAINED_BUFFER);
        assert!(matches!(reader.next_worker().unwrap(), Some(WorkerMessage::Progress(5))));
        assert!(reader.buf.capacity() <= RETAINED_BUFFER);
    }

    #[test]
    fn notes_are_trimmed_to_fit_the_frame() {
        // Control characters expand sixfold in JSON (`\u0001`), so 32 such notes overflow 64 KiB.
        let mut meta = OutputMeta::bytes(Vec::new(), "png");
        meta.notes = vec!["\u{1}".repeat(MAX_NOTE_LEN); MAX_NOTES + 4];
        meta.ssimulacra2 = Some(f32::NAN);
        let header = OutputHeader::from_meta(&meta, 10);
        assert!(!header.notes.is_empty() && header.notes.len() < MAX_NOTES);
        assert_eq!(header.ssimulacra2, None);
        let mut wire = Vec::new();
        write_output_meta(&mut wire, &header).unwrap();
        match FrameReader::new(wire.as_slice()).next_worker().unwrap().unwrap() {
            WorkerMessage::OutputMeta(parsed) => assert_eq!(parsed, header),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn direction_is_enforced() {
        let mut wire = Vec::new();
        write_progress(&mut wire, 1).unwrap();
        assert!(matches!(
            FrameReader::new(wire.as_slice()).next_core(),
            Err(ProtocolError::WrongDirection(FrameKind::Progress))
        ));
        let mut wire = Vec::new();
        write_frame(&mut wire, FrameKind::InputEnd, &[]).unwrap();
        assert!(matches!(
            FrameReader::new(wire.as_slice()).next_worker(),
            Err(ProtocolError::WrongDirection(FrameKind::InputEnd))
        ));
    }

    #[test]
    fn invalid_payloads_are_rejected() {
        let cases: Vec<(FrameKind, Vec<u8>)> = vec![
            (FrameKind::Progress, vec![101]),
            (
                FrameKind::Preview,
                [2u16.to_le_bytes(), 2u16.to_le_bytes()].concat().into_iter().chain([0; 12]).collect(),
            ),
            (FrameKind::Preview, [0u16.to_le_bytes(), 1u16.to_le_bytes()].concat().into_iter().chain([0; 4]).collect()),
            (FrameKind::Log, vec![0xFF, 0xFE]),
            (FrameKind::PageAspect, [f32::NAN.to_le_bytes(), 1f32.to_le_bytes(), 1u32.to_le_bytes()].concat()),
            (FrameKind::PageAspect, [(-1f32).to_le_bytes(), 1f32.to_le_bytes(), 1u32.to_le_bytes()].concat()),
            (FrameKind::OutputMeta, br#"{"len":1,"extension":"../x"}"#.to_vec()),
            (FrameKind::OutputMeta, br#"{"len":1,"extension":"png","extra":1}"#.to_vec()),
            (FrameKind::OutputMeta, br#"{"len":-1,"extension":"png"}"#.to_vec()),
            (FrameKind::Error, br#"{"kind":"Nope","message":"x"}"#.to_vec()),
            (FrameKind::Error, br#"{"kind":"Corrupt"}"#.to_vec()),
            (FrameKind::Ready, br#"{"protocol":1}"#.to_vec()),
            (FrameKind::Ready, b"not json".to_vec()),
        ];
        for (kind, payload) in cases {
            assert!(parse_worker(kind, &payload).is_err(), "{kind:?} {payload:?} must be rejected");
        }
        let core_cases: Vec<(FrameKind, Vec<u8>)> = vec![
            (FrameKind::Request, br#"{"codec":"JPEG","name":"a","len":1,"config":"AAA="}"#.to_vec()),
            (FrameKind::Request, br#"{"codec":"jpeg","name":"a\u0000b","len":1,"config":""}"#.to_vec()),
            (FrameKind::Request, br#"{"codec":"jpeg","name":"a","len":1}"#.to_vec()),
            (FrameKind::Request, br#"{"codec":"jpeg","name":"a","len":1,"config":"","x":0}"#.to_vec()),
        ];
        for (kind, payload) in core_cases {
            assert!(parse_core(kind, &payload).is_err(), "{payload:?} must be rejected");
        }
        let bad_config = Request { codec: "png".into(), name: "a".into(), len: 0, config: "!!".into() };
        assert!(bad_config.resolved_config().is_err());
        let bad_encoding = Request { config: BASE64.encode([5, 0, 1]), ..bad_config };
        assert!(bad_encoding.resolved_config().is_err());
    }

    #[test]
    fn truncated_streams_are_errors_not_eof() {
        let mut wire = Vec::new();
        write_log(&mut wire, "complete message").unwrap();
        for cut in 1..wire.len() {
            let mut reader = FrameReader::new(&wire[..cut]);
            assert!(reader.next_worker().is_err(), "cut at {cut} must fail");
        }
        assert!(FrameReader::new(&wire[..0]).next_worker().unwrap().is_none());
    }

    #[test]
    fn long_logs_and_errors_are_cut_at_char_boundaries() {
        let message = "é".repeat(MAX_LOG_LEN);
        let mut wire = Vec::new();
        write_log(&mut wire, &message).unwrap();
        match FrameReader::new(wire.as_slice()).next_worker().unwrap().unwrap() {
            WorkerMessage::Log(text) => assert!(text.len() <= MAX_LOG_LEN && text.chars().all(|c| c == 'é')),
            other => panic!("unexpected {other:?}"),
        }
        let mut wire = Vec::new();
        write_error(&mut wire, &CodecError::Other("x".repeat(MAX_JSON_LEN * 2))).unwrap();
        assert!(matches!(FrameReader::new(wire.as_slice()).next_worker().unwrap(), Some(WorkerMessage::Error(_))));
    }

    /// Deterministic xorshift so the garbage corpus is reproducible without extra dependencies.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn garbage_never_panics_or_over_allocates() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut valid = Vec::new();
        write_ready(&mut valid, &Ready { protocol: 1, pid: 1, sandbox: vec![] }).unwrap();
        write_preview(&mut valid, 1, 1, &[1, 2, 3, 4]).unwrap();
        write_output_meta(
            &mut valid,
            &OutputHeader {
                len: 1,
                extension: "png".into(),
                width: None,
                height: None,
                ssimulacra2: None,
                duration_ms: None,
                transformed: false,
                notes: vec![],
            },
        )
        .unwrap();
        for round in 0..20_000 {
            let mut bytes: Vec<u8> = if round % 2 == 0 {
                (0..(rng.next() % 64) as usize).map(|_| rng.next() as u8).collect()
            } else {
                // Mutate a valid stream so parsing gets past the header checks.
                let mut v = valid.clone();
                for _ in 0..1 + rng.next() % 4 {
                    let i = (rng.next() as usize) % v.len();
                    v[i] = rng.next() as u8;
                }
                v
            };
            if round % 7 == 0 {
                bytes.truncate((rng.next() as usize) % (bytes.len() + 1));
            }
            let mut reader = FrameReader::new(bytes.as_slice());
            for _ in 0..8 {
                match reader.next_worker() {
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            let mut reader = FrameReader::new(bytes.as_slice());
            for _ in 0..8 {
                match reader.next_core() {
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            assert!(reader.buf.capacity() <= MAX_FRAME_LEN);
        }
    }
}
