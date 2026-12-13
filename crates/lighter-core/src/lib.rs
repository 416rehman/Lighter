//! Lighter's engine: discovery, the 3-tier configuration cascade, scheduling across the I/O,
//! compute and hardware-video pools, the target-size solver, atomic writes, trash and undo,
//! and the OS sandbox that runs untrusted-input native code.
//!
//! Module ownership during the initial build:
//! runtime workstream - `paths`, `config`, `cascade`, `discovery`, `files`, `cells`,
//! `scheduler`, `solver`, `output`, `trash`, `undo`, `session`, `power`, `format`, `host`,
//! `pipeline`, `preview`; sandbox workstream - `sandbox`, `worker_protocol`, `tools`.

pub mod cascade;
pub mod cells;
#[cfg(any(feature = "codec-client", feature = "wasm-plugins"))]
pub mod codec_host;
pub mod config;
pub mod discovery;
pub mod files;
pub mod format;
pub mod host;
pub mod output;
pub mod paths;
pub mod pipeline;
pub mod power;
pub mod preview;
pub mod sandbox;
pub mod scheduler;
pub mod session;
pub mod solver;
pub mod tools;
pub mod trash;
pub mod undo;
pub mod worker_protocol;

pub use cascade::{Scope, Target, View};
pub use cells::{Cell, CellState, CellUpdate};
pub use files::{FileId, FileStatus};
pub use session::{
    ApplyMode, ApplyPlan, Engine, EngineError, EngineOptions, FileInfo, PreviewData, Priority, Session, SessionEvent,
    SessionOptions, Totals,
};
