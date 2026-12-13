use std::path::PathBuf;

use crate::package::LayoutError;

/// Errors of the registration and packaging API. Every variant names what was being done and,
/// where Windows gives one, the HRESULT.
#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    #[error("{context}: {message} (0x{code:08X})")]
    Os { context: String, code: u32, message: String },
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{action} failed: {message} (0x{code:08X}). {hint}")]
    Deployment { action: &'static str, code: u32, message: String, hint: String },
    #[error("{tool} failed ({status}): {output}")]
    Tool { tool: PathBuf, status: String, output: String },
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Layout(#[from] LayoutError),
}

impl ShellError {
    pub(crate) fn os(context: impl Into<String>, error: &windows_core::Error) -> Self {
        let message = error.message();
        let message = message.trim();
        ShellError::Os {
            context: context.into(),
            code: error.code().0 as u32,
            message: if message.is_empty() { "unknown error".to_owned() } else { message.to_owned() },
        }
    }

    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        ShellError::Io { context: context.into(), source }
    }

    /// The HRESULT behind the error, when there is one.
    pub fn code(&self) -> Option<u32> {
        match self {
            ShellError::Os { code, .. } | ShellError::Deployment { code, .. } => Some(*code),
            ShellError::Io { source, .. } => source.raw_os_error().map(|c| 0x8007_0000 | (c as u32 & 0xFFFF)),
            _ => None,
        }
    }
}

pub(crate) trait Context<T> {
    fn context(self, context: impl FnOnce() -> String) -> Result<T, ShellError>;
}

impl<T> Context<T> for windows_core::Result<T> {
    fn context(self, context: impl FnOnce() -> String) -> Result<T, ShellError> {
        self.map_err(|e| ShellError::os(context(), &e))
    }
}
