//! Single-instance IPC.
//!
//! Whoever owns the per-user [`Endpoint`] is "the instance": `lighter-app` while it is open,
//! otherwise a `lighter --from-list` batch process while it runs. Every other launch (the
//! Explorer and Nautilus extensions, a second CLI invocation, dock drops, `lighter://` URIs)
//! hands its paths to the instance instead of starting a second batch.
//!
//! The instance side is `IpcServer` (feature `server`).
//!
//! Client side (no async runtime needed):
//!
//! ```no_run
//! use lighter_ipc::{ClientOptions, Mode, Request, Source};
//!
//! let request = Request::Open { mode: Some(Mode::Instant), source: Source::Shell, action: None, paths: vec!["C:\\a.png".into()] };
//! match lighter_ipc::send(&request, &ClientOptions::default()) {
//!     Ok(ack) => println!("queued {}", ack.accepted),
//!     // None running, or it is exiting and refused the request unseen.
//!     Err(e) if e.is_no_instance() => { /* write a list file and launch lighter --from-list */ }
//!     Err(e) => eprintln!("{e}"),
//! }
//! ```
//!
//! # Features
//!
//! - `server` (default): `IpcServer` on Tokio, request parsing with `serde_json`.
//! - Without it the crate is the synchronous client, a hand-written JSON writer/reader, and
//!   the [`list_file`] helpers, depending only on std (and `windows-sys` on Windows), which
//!   keeps the Explorer shell DLL small.
//!
//! # Security
//!
//! Windows: the pipe's owner is the user and its protected DACL grants access only to the
//! user and SYSTEM; remote clients are rejected; the default medium integrity label keeps
//! low-integrity processes from writing. Clients connect with `SECURITY_IDENTIFICATION` (no
//! impersonation) and refuse a pipe owned by another account.
//!
//! Unix: the socket lives in a 0700 directory owned by the user; both sides refuse a
//! directory or socket owned by someone else or writable by others, and the server checks
//! each peer's uid.

#[cfg(not(any(windows, unix)))]
compile_error!("lighter-ipc supports Windows and Unix targets only");

mod client;
mod endpoint;
mod json;
pub mod list_file;
mod path;
#[cfg(feature = "server")]
pub mod pdf_action;
mod protocol;
mod rand;
#[cfg(feature = "server")]
mod server;
mod sys;
mod wire_path;

pub use client::{Ack, ClientError, ClientOptions, Connection, Phase, send};
pub use endpoint::{Endpoint, EndpointError};
pub use path::normalize_path;
pub use protocol::{
    MAX_MESSAGE_LEN, MAX_PATHS_PER_MESSAGE, Mode, PROTOCOL_VERSION, Reply, Request, Source, UnknownValue,
};
#[cfg(feature = "server")]
pub use server::{Claim, IpcServer, Responder, ServerError};
