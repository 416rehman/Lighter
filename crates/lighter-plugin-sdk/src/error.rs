use std::fmt;
use std::io;

/// Why a codec could not produce output. Every variant carries a message a user can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// The file is valid but this codec cannot process this variant of the format.
    Unsupported(String),
    /// The input is malformed or truncated.
    Corrupt(String),
    /// A safety limit was hit: decompression ratio, dimensions, memory, fuel, time.
    LimitExceeded(String),
    /// The job was cancelled by the user or the scheduler.
    Cancelled,
    /// The engine is not compiled into this executable (it runs in a worker instead).
    EngineUnavailable(String),
    /// A bundled external tool (FFmpeg, qpdf) failed.
    Tool(String),
    /// Reading or writing failed.
    Io(String),
    Other(String),
    /// Not a failure: the input is already as small as this codec can make it, so there is no
    /// output to write. The core marks the file optimal (as it does for an output that is not
    /// smaller) without the codec copying the input to say so. The message says why
    /// (`"already stored with maximum compression"`); it is logged, not shown as an error.
    AlreadyOptimal(String),
}

impl CodecError {
    /// Stable machine name of the variant (worker protocol, `--json`, server errors).
    pub fn kind(&self) -> &'static str {
        match self {
            CodecError::Unsupported(_) => "Unsupported",
            CodecError::Corrupt(_) => "Corrupt",
            CodecError::LimitExceeded(_) => "LimitExceeded",
            CodecError::Cancelled => "Cancelled",
            CodecError::EngineUnavailable(_) => "EngineUnavailable",
            CodecError::Tool(_) => "Tool",
            CodecError::Io(_) => "Io",
            CodecError::Other(_) => "Other",
            CodecError::AlreadyOptimal(_) => "AlreadyOptimal",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            CodecError::Cancelled => "cancelled",
            CodecError::Unsupported(m)
            | CodecError::Corrupt(m)
            | CodecError::LimitExceeded(m)
            | CodecError::EngineUnavailable(m)
            | CodecError::Tool(m)
            | CodecError::Io(m)
            | CodecError::Other(m)
            | CodecError::AlreadyOptimal(m) => m,
        }
    }

    /// Rebuild from `kind()` + `message()`.
    pub fn from_parts(kind: &str, message: impl Into<String>) -> Self {
        let m = message.into();
        match kind {
            "Unsupported" => CodecError::Unsupported(m),
            "Corrupt" => CodecError::Corrupt(m),
            "LimitExceeded" => CodecError::LimitExceeded(m),
            "Cancelled" => CodecError::Cancelled,
            "EngineUnavailable" => CodecError::EngineUnavailable(m),
            "Tool" => CodecError::Tool(m),
            "Io" => CodecError::Io(m),
            "AlreadyOptimal" => CodecError::AlreadyOptimal(m),
            _ => CodecError::Other(m),
        }
    }
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::Cancelled => f.write_str("cancelled"),
            CodecError::Unsupported(m) => write!(f, "unsupported: {m}"),
            CodecError::Corrupt(m) => write!(f, "corrupt input: {m}"),
            CodecError::LimitExceeded(m) => write!(f, "safety limit exceeded: {m}"),
            CodecError::EngineUnavailable(m) => write!(f, "engine unavailable: {m}"),
            CodecError::Tool(m) => write!(f, "tool failed: {m}"),
            CodecError::Io(m) => write!(f, "i/o error: {m}"),
            CodecError::Other(m) => f.write_str(m),
            CodecError::AlreadyOptimal(m) => write!(f, "already optimal: {m}"),
        }
    }
}

impl std::error::Error for CodecError {}

impl From<io::Error> for CodecError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => CodecError::Corrupt(e.to_string()),
            io::ErrorKind::Interrupted => CodecError::Cancelled,
            _ => CodecError::Io(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip() {
        let all = [
            CodecError::Unsupported("a".into()),
            CodecError::Corrupt("b".into()),
            CodecError::LimitExceeded("c".into()),
            CodecError::Cancelled,
            CodecError::EngineUnavailable("d".into()),
            CodecError::Tool("e".into()),
            CodecError::Io("f".into()),
            CodecError::Other("g".into()),
            CodecError::AlreadyOptimal("h".into()),
        ];
        for e in all {
            assert_eq!(CodecError::from_parts(e.kind(), e.message()), e);
        }
        assert_eq!(CodecError::from_parts("Unknown", "x"), CodecError::Other("x".into()));
    }
}
