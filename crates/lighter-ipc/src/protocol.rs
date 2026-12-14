//! Wire messages.
//!
//! Every message is a frame: `u32` little-endian length, then that many bytes of UTF-8 JSON.
//!
//! Requests (client -> instance):
//! ```json
//! {"v":1,"type":"open","mode":"instant","source":"shell","paths":["C:\\a.png","C:\\b"]}
//! {"v":1,"type":"open_list","mode":"slab","source":"cli","list":"C:\\Temp\\lighter-batch-<uuid>.list"}
//! {"v":1,"type":"focus"}
//! {"v":1,"type":"ping"}
//! ```
//! Replies (instance -> client):
//! ```json
//! {"v":1,"type":"ack","accepted":2}
//! {"v":1,"type":"error","message":"..."}
//! ```
//!
//! Validation is strict: the body must be a JSON object, `v` must be 1, `type` must be known,
//! `paths` must be a non-empty array of absolute paths without NUL, `list` an absolute path,
//! enum values must be known, and a known field must have the right type wherever it appears.
//! Unknown fields are ignored, so newer clients can add fields without breaking older
//! instances. `mode` is optional; when absent the instance applies its configured default
//! (Global Defaults -> Shell). `source` is optional and defaults to `cli`.
//!
//! Paths must be absolute because the instance runs in another working directory. The client
//! in this crate resolves relative paths against its own working directory before sending.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::{json, wire_path};

/// Protocol version written in `v` and the only version accepted.
pub const PROTOCOL_VERSION: u64 = 1;

/// Largest frame body either side accepts (256 MiB).
pub const MAX_MESSAGE_LEN: usize = 256 * 1024 * 1024;

/// Largest reply body the client accepts. Replies are tiny (error messages are cut at 4 KiB,
/// at most 24 KiB once escaped); the bound keeps a broken peer from making the client parse
/// megabytes, which matters inside Explorer and Nautilus.
pub(crate) const MAX_REPLY_LEN: usize = 64 * 1024;

/// Error message of a stopping instance for a request the application never saw. Clients
/// treat it like "no instance" (see [`crate::ClientError::is_no_instance`]): safe to retry.
pub(crate) const SHUTTING_DOWN: &str = "Lighter is shutting down";

/// Upper bound on `paths` in one `open`, so a frame of empty-ish strings cannot fan out into
/// gigabytes of per-path allocations.
pub const MAX_PATHS_PER_MESSAGE: usize = 4 * 1024 * 1024;

/// What the instance should do with the files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// Optimize in the background with Global Defaults; one toast for the batch.
    Instant,
    /// Like `Instant` with the Aggressive intensity.
    Aggressive,
    /// Open (or focus) the desktop slab with the files loaded.
    Slab,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Instant, Mode::Aggressive, Mode::Slab];

    pub const fn as_str(self) -> &'static str {
        match self {
            Mode::Instant => "instant",
            Mode::Aggressive => "aggressive",
            Mode::Slab => "slab",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Mode {
    type Err = UnknownValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Mode::ALL.into_iter().find(|m| m.as_str() == s).ok_or_else(|| UnknownValue {
            field: "mode",
            value: s.to_owned(),
            expected: "instant, aggressive or slab",
        })
    }
}

/// Which surface produced the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Source {
    /// A file-manager context menu (Explorer, Nautilus, Dolphin, Finder Quick Action).
    Shell,
    /// The `lighter` command line.
    #[default]
    Cli,
    /// A drop on the dock / taskbar icon or an OS "open with" activation.
    Dock,
    /// A `lighter://` URI activation.
    Uri,
}

impl Source {
    pub const ALL: [Source; 4] = [Source::Shell, Source::Cli, Source::Dock, Source::Uri];

    pub const fn as_str(self) -> &'static str {
        match self {
            Source::Shell => "shell",
            Source::Cli => "cli",
            Source::Dock => "dock",
            Source::Uri => "uri",
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Source {
    type Err = UnknownValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Source::ALL.into_iter().find(|m| m.as_str() == s).ok_or_else(|| UnknownValue {
            field: "source",
            value: s.to_owned(),
            expected: "shell, cli, dock or uri",
        })
    }
}

/// An enum field held a value this version does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownValue {
    pub field: &'static str,
    pub value: String,
    pub expected: &'static str,
}

impl fmt::Display for UnknownValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown {} {:?} (expected {})", self.field, self.value, self.expected)
    }
}

impl std::error::Error for UnknownValue {}

/// A request sent to the running instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Process these files and folders. `mode: None` means the instance's configured default.
    Open { mode: Option<Mode>, source: Source, action: Option<String>, paths: Vec<PathBuf> },
    /// Process the paths in a list file (see [`crate::list_file`]); the instance reads it and
    /// removes it when it is a batch file.
    OpenList { mode: Option<Mode>, source: Source, action: Option<String>, list: PathBuf },
    /// Bring the desktop slab to the front.
    Focus,
    /// Liveness probe; answered by the IPC layer itself with `ack` (accepted 0).
    Ping,
}

impl Request {
    /// The wire `type`.
    pub fn type_name(&self) -> &'static str {
        match self {
            Request::Open { .. } => "open",
            Request::OpenList { .. } => "open_list",
            Request::Focus => "focus",
            Request::Ping => "ping",
        }
    }

    /// Encodes the request as a complete frame (length prefix included). Relative paths are
    /// resolved against the current working directory.
    pub(crate) fn encode_frame(&self) -> Result<Vec<u8>, String> {
        // Room for quotes, commas and the escaping of Windows separators (`\` -> `\\`).
        let path_bytes = |p: &PathBuf| {
            let len = p.as_os_str().len();
            len + len / 8 + 4
        };
        let capacity = 64
            + match self {
                Request::Open { paths, .. } => paths.iter().map(path_bytes).sum(),
                Request::OpenList { list, .. } => path_bytes(list),
                Request::Focus | Request::Ping => 0,
            };
        let mut out = Vec::with_capacity(capacity);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(b"{\"v\":");
        json::write_u64(&mut out, PROTOCOL_VERSION);
        out.extend_from_slice(b",\"type\":");
        json::write_str(&mut out, self.type_name());
        match self {
            Request::Open { mode, source, action, paths } => {
                if paths.is_empty() {
                    return Err("an open request needs at least one path".into());
                }
                if paths.len() > MAX_PATHS_PER_MESSAGE {
                    return Err(format!(
                        "{} paths exceed the {MAX_PATHS_PER_MESSAGE}-path limit of one message; send a list file",
                        paths.len()
                    ));
                }
                write_mode_source_action(&mut out, *mode, *source, action.as_deref());
                out.extend_from_slice(b",\"paths\":[");
                for (i, path) in paths.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    write_path(&mut out, path).map_err(|why| format!("paths[{i}] {why}"))?;
                }
                out.push(b']');
            }
            Request::OpenList { mode, source, action, list } => {
                write_mode_source_action(&mut out, *mode, *source, action.as_deref());
                out.extend_from_slice(b",\"list\":");
                write_path(&mut out, list).map_err(|why| format!("list path {why}"))?;
            }
            Request::Focus | Request::Ping => {}
        }
        out.push(b'}');
        finish_frame(out).map_err(|len| {
            format!("the request is {len} bytes, above the {MAX_MESSAGE_LEN}-byte limit; send a list file instead")
        })
    }
}

/// Writes `path` as a JSON string, made absolute first if it is relative.
fn write_path(out: &mut Vec<u8>, path: &Path) -> Result<(), String> {
    let raw = path.as_os_str();
    // Empty and NUL-holding paths fall through to the writer, which names the problem.
    if path.is_absolute() || raw.is_empty() || raw.as_encoded_bytes().contains(&0) {
        return wire_path::write_json(out, raw).map_err(str::to_owned);
    }
    let absolute = std::path::absolute(path)
        .map_err(|e| format!("is relative and cannot be resolved against the current directory: {e}"))?;
    wire_path::write_json(out, absolute.as_os_str()).map_err(str::to_owned)
}

fn write_mode_source_action(out: &mut Vec<u8>, mode: Option<Mode>, source: Source, action: Option<&str>) {
    if let Some(mode) = mode {
        out.extend_from_slice(b",\"mode\":");
        json::write_str(out, mode.as_str());
    }
    out.extend_from_slice(b",\"source\":");
    json::write_str(out, source.as_str());
    if let Some(action) = action.filter(|s| !s.is_empty()) {
        out.extend_from_slice(b",\"action\":");
        json::write_str(out, action);
    }
}

/// Writes the length prefix into the 4 reserved leading bytes. `Err(body_len)` when too big.
fn finish_frame(mut frame: Vec<u8>) -> Result<Vec<u8>, usize> {
    let body = frame.len() - 4;
    if body > MAX_MESSAGE_LEN {
        return Err(body);
    }
    frame[..4].copy_from_slice(&(body as u32).to_le_bytes());
    Ok(frame)
}

/// The instance's answer to a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The request was taken; `accepted` is the number of paths queued (0 for focus/ping).
    Ack { accepted: u64 },
    /// The request was refused; `message` is human-readable.
    Error { message: String },
}

impl Reply {
    #[cfg(any(feature = "server", test))]
    pub(crate) fn encode_frame(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(b"{\"v\":");
        json::write_u64(&mut out, PROTOCOL_VERSION);
        match self {
            Reply::Ack { accepted } => {
                out.extend_from_slice(b",\"type\":\"ack\",\"accepted\":");
                json::write_u64(&mut out, *accepted);
            }
            Reply::Error { message } => {
                out.extend_from_slice(b",\"type\":\"error\",\"message\":");
                // Keep replies far below MAX_REPLY_LEN whatever the server put in the message.
                json::write_str(&mut out, truncate_at_char(message, 4096));
            }
        }
        out.push(b'}');
        let body = (out.len() - 4) as u32;
        out[..4].copy_from_slice(&body.to_le_bytes());
        out
    }

    pub(crate) fn decode(body: &[u8]) -> Result<Reply, String> {
        let value = json::parse(body).map_err(|e| format!("reply is not valid JSON: {e}"))?;
        if !matches!(value, json::Value::Object(_)) {
            return Err("reply is not a JSON object".into());
        }
        match value.get("v").map(|v| v.as_u64()) {
            Some(Some(PROTOCOL_VERSION)) => {}
            Some(Some(other)) => {
                return Err(format!("reply uses protocol version {other}, expected {PROTOCOL_VERSION}"));
            }
            Some(None) => return Err("reply field \"v\" is not an integer".into()),
            None => return Err("reply has no protocol version \"v\"".into()),
        }
        match value.get("type").and_then(json::Value::as_str) {
            Some("ack") => match value.get("accepted").map(json::Value::as_u64) {
                Some(Some(accepted)) => Ok(Reply::Ack { accepted }),
                Some(None) => Err("ack field \"accepted\" is not a non-negative integer".into()),
                None => Err("ack has no \"accepted\" count".into()),
            },
            Some("error") => match value.get("message").map(json::Value::as_str) {
                Some(Some(message)) => Ok(Reply::Error { message: message.to_owned() }),
                Some(None) => Err("error field \"message\" is not a string".into()),
                None => Err("error reply has no \"message\"".into()),
            },
            Some(other) => Err(format!("unknown reply type {other:?}")),
            None => Err("reply has no \"type\" string".into()),
        }
    }
}

#[cfg(any(feature = "server", test))]
fn truncate_at_char(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(feature = "server")]
pub(crate) use decode::decode_request;

#[cfg(feature = "server")]
mod decode {
    use std::fmt;
    use std::path::PathBuf;

    use serde::Deserialize;
    use serde::de::{self, Deserializer, SeqAccess, Visitor};

    use super::{MAX_PATHS_PER_MESSAGE, Mode, PROTOCOL_VERSION, Request, Source};
    use crate::path::normalize_path;
    use crate::wire_path;

    #[derive(Deserialize)]
    struct RawRequest {
        v: Option<u64>,
        #[serde(rename = "type")]
        kind: Option<String>,
        mode: Option<String>,
        source: Option<String>,
        action: Option<String>,
        paths: Option<PathList>,
        list: Option<WirePath>,
    }

    /// A JSON string decoded as a path, lone surrogate escapes included.
    struct WirePath(PathBuf);

    impl<'de> Deserialize<'de> for WirePath {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_bytes(WirePathVisitor)
        }
    }

    struct WirePathVisitor;

    impl Visitor<'_> for WirePathVisitor {
        type Value = WirePath;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a path string")
        }

        fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<WirePath, E> {
            self.visit_byte_buf(v.to_vec())
        }

        fn visit_byte_buf<E: de::Error>(self, v: Vec<u8>) -> Result<WirePath, E> {
            if v.is_empty() {
                return Err(E::custom("path is empty"));
            }
            if v.contains(&0) {
                return Err(E::custom("path contains a NUL character"));
            }
            let path = wire_path::path_from_wtf8(v).map_err(|why| E::custom(format!("path {why}")))?;
            if !path.is_absolute() {
                return Err(E::custom(format!(
                    "path {:?} is relative; the instance cannot know the sender's working directory, so send an \
                     absolute path",
                    path.display().to_string()
                )));
            }
            Ok(WirePath(normalize_path(path)))
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<WirePath, E> {
            self.visit_byte_buf(v.as_bytes().to_vec())
        }
    }

    struct PathList(Vec<PathBuf>);

    impl<'de> Deserialize<'de> for PathList {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_seq(PathListVisitor)
        }
    }

    struct PathListVisitor;

    impl<'de> Visitor<'de> for PathListVisitor {
        type Value = PathList;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an array of path strings")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<PathList, A::Error> {
            let mut paths = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
            loop {
                if paths.len() == MAX_PATHS_PER_MESSAGE {
                    if seq.next_element::<de::IgnoredAny>()?.is_some() {
                        return Err(de::Error::custom(format!(
                            "more than {MAX_PATHS_PER_MESSAGE} paths in one message; send a list file"
                        )));
                    }
                    break;
                }
                match seq.next_element::<WirePath>() {
                    Ok(Some(path)) => paths.push(path.0),
                    Ok(None) => break,
                    Err(e) => return Err(de::Error::custom(format!("paths[{}]: {e}", paths.len()))),
                }
            }
            Ok(PathList(paths))
        }
    }

    /// Decodes and validates a request body. The error string is sent back verbatim.
    pub(crate) fn decode_request(body: &[u8]) -> Result<Request, String> {
        let text = std::str::from_utf8(body)
            .map_err(|e| format!("message is not valid UTF-8 (invalid byte at offset {})", e.valid_up_to()))?;
        // serde would also accept a struct written as a JSON array.
        if !text.trim_start_matches([' ', '\t', '\n', '\r']).starts_with('{') {
            return Err("message is not a JSON object".into());
        }
        let raw: RawRequest = match serde_json::from_str(text) {
            Ok(raw) => raw,
            Err(e) if e.is_data() => return Err(format!("invalid message: {e}")),
            Err(e) => return Err(format!("message is not valid JSON: {e}")),
        };
        match raw.v {
            Some(PROTOCOL_VERSION) => {}
            Some(v) => {
                return Err(format!(
                    "unsupported protocol version {v}; this instance speaks version {PROTOCOL_VERSION}"
                ));
            }
            None => return Err("message has no protocol version \"v\"".into()),
        }
        let kind = raw.kind.ok_or("message has no \"type\"")?;
        let mode = || raw.mode.as_deref().map(str::parse::<Mode>).transpose().map_err(|e| e.to_string());
        let source = || {
            raw.source
                .as_deref()
                .map(str::parse::<Source>)
                .transpose()
                .map(Option::unwrap_or_default)
                .map_err(|e| e.to_string())
        };
        let action = raw.action.filter(|s| !s.is_empty());
        match kind.as_str() {
            "open" => {
                let mode = mode()?;
                let source = source()?;
                let paths = raw.paths.ok_or("open message has no \"paths\"")?.0;
                if paths.is_empty() {
                    return Err("open message has an empty \"paths\" array".into());
                }
                Ok(Request::Open { mode, source, action, paths })
            }
            "open_list" => {
                let mode = mode()?;
                let source = source()?;
                let list = raw.list.ok_or("open_list message has no \"list\" path")?.0;
                Ok(Request::OpenList { mode, source, action, list })
            }
            "focus" => Ok(Request::Focus),
            "ping" => Ok(Request::Ping),
            other => Err(format!("unknown message type {other:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A root that makes a path absolute on this platform; JSON-safe (no backslash).
    const ROOT: &str = if cfg!(windows) { "C:/" } else { "/" };

    /// `ROOT` + `rest`.
    fn abs(rest: &str) -> PathBuf {
        PathBuf::from(format!("{ROOT}{rest}"))
    }

    /// Replaces each `@/` in a JSON template with `ROOT`.
    fn json(template: &str) -> String {
        template.replace("@/", ROOT)
    }

    fn body(frame: &[u8]) -> &[u8] {
        let len = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(len, frame.len() - 4);
        &frame[4..]
    }

    #[test]
    fn requests_encode_to_the_documented_json() {
        let open = Request::Open {
            mode: Some(Mode::Instant),
            source: Source::Shell,
            action: None,
            paths: vec![abs("a.png"), abs("dir/b \"c\"")],
        };
        assert_eq!(
            std::str::from_utf8(body(&open.encode_frame().unwrap())).unwrap(),
            json(r#"{"v":1,"type":"open","mode":"instant","source":"shell","paths":["@/a.png","@/dir/b \"c\""]}"#)
        );
        let with_action = Request::Open {
            mode: Some(Mode::Instant),
            source: Source::Shell,
            action: Some("gif".into()),
            paths: vec![abs("clip.mp4")],
        };
        assert_eq!(
            std::str::from_utf8(body(&with_action.encode_frame().unwrap())).unwrap(),
            json(r#"{"v":1,"type":"open","mode":"instant","source":"shell","action":"gif","paths":["@/clip.mp4"]}"#)
        );
        let list = Request::OpenList { mode: None, source: Source::Cli, action: None, list: abs("x.list") };
        assert_eq!(
            std::str::from_utf8(body(&list.encode_frame().unwrap())).unwrap(),
            json(r#"{"v":1,"type":"open_list","source":"cli","list":"@/x.list"}"#)
        );
        assert_eq!(
            std::str::from_utf8(body(&Request::Focus.encode_frame().unwrap())).unwrap(),
            r#"{"v":1,"type":"focus"}"#
        );
        assert_eq!(
            std::str::from_utf8(body(&Request::Ping.encode_frame().unwrap())).unwrap(),
            r#"{"v":1,"type":"ping"}"#
        );
    }

    #[test]
    fn invalid_requests_are_refused_before_sending() {
        let empty = Request::Open { mode: None, source: Source::Cli, action: None, paths: vec![] };
        assert!(empty.encode_frame().unwrap_err().contains("at least one path"));
        let blank =
            Request::Open { mode: None, source: Source::Cli, action: None, paths: vec![abs("a"), PathBuf::new()] };
        assert_eq!(blank.encode_frame().unwrap_err(), "paths[1] is empty");
        let nul = Request::OpenList { mode: None, source: Source::Cli, action: None, list: PathBuf::from("a\0b") };
        assert_eq!(nul.encode_frame().unwrap_err(), "list path contains a NUL character");
    }

    #[test]
    fn relative_paths_are_sent_resolved_against_the_working_directory() {
        let cwd = std::env::current_dir().unwrap();
        let open = Request::Open {
            mode: None,
            source: Source::Cli,
            action: None,
            paths: vec![PathBuf::from("photos/a.png"), abs("already/absolute.png")],
        };
        let expected = Request::Open {
            mode: None,
            source: Source::Cli,
            action: None,
            paths: vec![cwd.join("photos").join("a.png"), abs("already/absolute.png")],
        };
        let mut want = Vec::new();
        for path in [cwd.join("photos").join("a.png"), abs("already/absolute.png")] {
            want.push(b',');
            wire_path::write_json(&mut want, path.as_os_str()).unwrap();
        }
        let frame = open.encode_frame().unwrap();
        let text = std::str::from_utf8(body(&frame)).unwrap();
        let paths = text.split_once("\"paths\":[").unwrap().1.strip_suffix("]}").unwrap();
        assert_eq!(paths.as_bytes(), &want[1..]);
        assert_eq!(expected.encode_frame().unwrap(), frame);
    }

    #[test]
    fn enums_parse_and_print() {
        for m in Mode::ALL {
            assert_eq!(m.to_string().parse::<Mode>().unwrap(), m);
        }
        for s in Source::ALL {
            assert_eq!(s.to_string().parse::<Source>().unwrap(), s);
        }
        let err = "fast".parse::<Mode>().unwrap_err();
        assert_eq!(err.to_string(), r#"unknown mode "fast" (expected instant, aggressive or slab)"#);
    }

    #[test]
    fn replies_round_trip() {
        for reply in [
            Reply::Ack { accepted: 0 },
            Reply::Ack { accepted: u64::MAX },
            Reply::Error { message: "nope \"quoted\" ✓\n".into() },
        ] {
            let frame = reply.encode_frame();
            assert_eq!(Reply::decode(body(&frame)).unwrap(), reply);
        }
    }

    #[test]
    fn long_error_messages_are_truncated_on_a_char_boundary() {
        let reply = Reply::Error { message: "é".repeat(10_000) };
        let frame = reply.encode_frame();
        assert!(frame.len() < 4200);
        match Reply::decode(body(&frame)).unwrap() {
            Reply::Error { message } => assert!(message.chars().all(|c| c == 'é')),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn malformed_replies_are_protocol_errors() {
        let cases: &[(&str, &str)] = &[
            ("[]", "not a JSON object"),
            (r#"{"type":"ack","accepted":1}"#, "no protocol version"),
            (r#"{"v":2,"type":"ack","accepted":1}"#, "version 2"),
            (r#"{"v":"1","type":"ack","accepted":1}"#, "not an integer"),
            (r#"{"v":1,"accepted":1}"#, "no \"type\""),
            (r#"{"v":1,"type":"ack"}"#, "no \"accepted\""),
            (r#"{"v":1,"type":"ack","accepted":-1}"#, "non-negative"),
            (r#"{"v":1,"type":"error"}"#, "no \"message\""),
            (r#"{"v":1,"type":"error","message":5}"#, "not a string"),
            (r#"{"v":1,"type":"pong"}"#, "unknown reply type"),
            ("{\"v\":1", "not valid JSON"),
        ];
        for (input, expected) in cases {
            let err = Reply::decode(input.as_bytes()).unwrap_err();
            assert!(err.contains(expected), "{input}: {err}");
        }
        let ok = Reply::decode(br#"{"accepted":3,"future":{"x":[1]},"type":"ack","v":1}"#).unwrap();
        assert_eq!(ok, Reply::Ack { accepted: 3 });
    }

    #[cfg(feature = "server")]
    mod server_side {
        use super::*;

        fn decode(json: &str) -> Result<Request, String> {
            decode_request(json.as_bytes())
        }

        fn decode_json(template: &str) -> Result<Request, String> {
            decode(&json(template))
        }

        #[test]
        fn every_request_round_trips() {
            let requests = [
                Request::Open {
                    mode: Some(Mode::Aggressive),
                    source: Source::Dock,
                    action: None,
                    paths: vec![abs("Ünïcødé/文件.png"), abs("tab\there"), abs("emoji 😀")],
                },
                Request::Open {
                    mode: Some(Mode::Instant),
                    source: Source::Shell,
                    action: Some("gif".into()),
                    paths: vec![abs("clip.mp4")],
                },
                Request::Open { mode: None, source: Source::Uri, action: None, paths: vec![abs("x")] },
                Request::OpenList { mode: Some(Mode::Slab), source: Source::Shell, action: None, list: abs("l.list") },
                Request::OpenList {
                    mode: Some(Mode::Instant),
                    source: Source::Shell,
                    action: Some("combine_pdf".into()),
                    list: abs("imgs.list"),
                },
                Request::Focus,
                Request::Ping,
            ];
            for request in requests {
                let frame = request.encode_frame().unwrap();
                assert_eq!(decode_request(&frame[4..]).unwrap(), request);
            }
        }

        #[cfg(windows)]
        #[test]
        fn lone_surrogates_survive_the_wire() {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;
            let wide: Vec<u16> = r"C:\".encode_utf16().chain([b'a' as u16, 0xDC00, b'b' as u16, 0xD83D]).collect();
            let path = PathBuf::from(OsString::from_wide(&wide));
            let request = Request::Open { mode: None, source: Source::Shell, action: None, paths: vec![path] };
            let frame = request.encode_frame().unwrap();
            assert_eq!(decode_request(&frame[4..]).unwrap(), request);
        }

        #[cfg(unix)]
        #[test]
        fn raw_bytes_survive_the_wire() {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let path = PathBuf::from(OsStr::from_bytes(b"/tmp/\xff\x80\xc3"));
            let request = Request::Open { mode: None, source: Source::Shell, action: None, paths: vec![path] };
            let frame = request.encode_frame().unwrap();
            assert_eq!(decode_request(&frame[4..]).unwrap(), request);
            assert!(decode(r#"{"v":1,"type":"open","paths":["/a\ud800"]}"#).unwrap_err().contains("surrogate"));
        }

        #[test]
        fn defaults_and_ignored_fields() {
            let r = decode_json(r#"{"v":1,"type":"open","paths":["@/a"],"future":{"deep":[1,2,{"x":null}]},"list":5}"#);
            assert!(r.unwrap_err().contains("invalid type: integer `5`, expected a path string"));
            let r = decode_json(r#"{"v":1,"type":"open","paths":["@/a"],"future":{"deep":[1,2,{"x":null}]}}"#).unwrap();
            assert_eq!(r, Request::Open { mode: None, source: Source::Cli, action: None, paths: vec![abs("a")] });
            assert_eq!(decode(r#"{"type":"focus","v":1,"mode":"instant","x":true}"#).unwrap(), Request::Focus);
            assert_eq!(decode_json(r#"{"v":1,"type":"open","mode":null,"source":null,"paths":["@/a"]}"#).unwrap(), r);
        }

        #[test]
        fn relative_paths_are_refused() {
            for template in [
                r#"{"v":1,"type":"open","paths":["@/ok","photos/a.png"]}"#,
                r#"{"v":1,"type":"open","paths":["a"]}"#,
                r#"{"v":1,"type":"open_list","list":"batch.list"}"#,
            ] {
                let err = decode_json(template).unwrap_err();
                assert!(err.contains("is relative") && err.contains("absolute"), "{template}: {err}");
            }
            let err = decode_json(r#"{"v":1,"type":"open","paths":["@/ok","b"]}"#).unwrap_err();
            assert!(err.contains("paths[1]: path \"b\" is relative"), "{err}");
            #[cfg(windows)]
            for relative in [r"\\rooted\\no-drive", "C:drive-relative"] {
                let err = decode(&format!(r#"{{"v":1,"type":"open","paths":["{relative}"]}}"#)).unwrap_err();
                assert!(err.contains("is relative"), "{relative}: {err}");
            }
        }

        #[cfg(windows)]
        #[test]
        fn verbatim_paths_are_normalized_on_arrival() {
            let r = decode(r#"{"v":1,"type":"open","paths":["\\\\?\\C:\\x\\y.png","\\\\?\\C:\\a\\..\\b"]}"#).unwrap();
            assert_eq!(
                r,
                Request::Open {
                    mode: None,
                    source: Source::Cli,
                    action: None,
                    paths: vec![PathBuf::from(r"C:\x\y.png"), PathBuf::from(r"\\?\C:\a\..\b")]
                }
            );
        }

        #[test]
        fn strict_validation_messages() {
            let cases: &[(&str, &str)] = &[
                (r#"{"type":"ping"}"#, "no protocol version"),
                (r#"{"v":2,"type":"ping"}"#, "unsupported protocol version 2"),
                (r#"{"v":"1","type":"ping"}"#, "invalid message"),
                (r#"{"v":1}"#, "no \"type\""),
                (r#"{"v":1,"type":"explode"}"#, "unknown message type \"explode\""),
                (r#"{"v":1,"type":"open"}"#, "no \"paths\""),
                (r#"{"v":1,"type":"open","paths":[]}"#, "empty \"paths\""),
                (r#"{"v":1,"type":"open","paths":["@/a",""]}"#, "paths[1]: path is empty"),
                (r#"{"v":1,"type":"open","paths":["@/a\u0000b"]}"#, "paths[0]: path contains a NUL"),
                (r#"{"v":1,"type":"open","paths":["@/a",7]}"#, "paths[1]"),
                (r#"{"v":1,"type":"open","paths":"@/a"}"#, "expected an array of path strings"),
                (r#"{"v":1,"type":"open","mode":"fast","paths":["@/a"]}"#, "unknown mode \"fast\""),
                (r#"{"v":1,"type":"open","source":"email","paths":["@/a"]}"#, "unknown source \"email\""),
                (r#"{"v":1,"type":"open_list"}"#, "no \"list\""),
                (r#"{"v":1,"type":"open_list","list":""}"#, "path is empty"),
                (r#"{"v":1,"type":"ping","type":"focus"}"#, "duplicate field"),
                (r#"[1,"ping"]"#, "not a JSON object"),
                ("  \n", "not a JSON object"),
                (r#"{"v":1,"type":"ping"} trailing"#, "not valid JSON"),
                ("{\"v\":1,", "not valid JSON"),
                ("", "not a JSON object"),
            ];
            for (input, expected) in cases {
                let err = decode_json(input).unwrap_err();
                assert!(err.contains(expected), "{input}: {err}");
            }
            assert!(
                decode_request(b"{\"v\":1,\"type\":\"open\",\"paths\":[\"/\xff\"]}").unwrap_err().contains("UTF-8")
            );
        }

        #[test]
        fn garbage_never_panics() {
            let seed = br#"{"v":1,"type":"open","mode":"slab","source":"shell","paths":["C:\\a\\b","/\ud800x","/c"]}"#;
            for end in 0..seed.len() {
                let _ = decode_request(&seed[..end]);
            }
            let mut state = 0x9E37_79B9_7F4A_7C15u64;
            for _ in 0..2000 {
                let mut buf = seed.to_vec();
                for _ in 0..4 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let i = (state as usize) % buf.len();
                    buf[i] = (state >> 32) as u8;
                }
                let _ = decode_request(&buf);
            }
        }
    }
}
