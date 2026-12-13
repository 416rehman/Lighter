//! `lighter serve`: the embedded HTTP and WebSocket server
//! and the static WebGPU/Canvas mirror of the desktop slab (`web/`, contract in `web/README.md`).
//!
//! The CLI creates the [`Engine`] (it owns `config.toml`, plugins and their diagnostics) and hands
//! it to the server:
//!
//! ```no_run
//! # async fn run(engine: lighter_core::session::Engine) -> Result<(), lighter_server::ServeError> {
//! let mut options = lighter_server::ServeOptions::new(engine);
//! options.bind = "127.0.0.1:8080".parse().expect("address");
//! let server = lighter_server::Server::bind(options).await?;
//! eprintln!("Lighter is serving on {}", server.url());
//! server.run(async { let _ = tokio::signal::ctrl_c().await; }).await
//! # }
//! ```
//!
//! [`serve`] does both steps in one call. Both must run inside a Tokio runtime.
//!
//! # Routes
//!
//! - `GET /` and the mirror's files, embedded at build time with strong ETags and pre-compressed
//!   Brotli/gzip copies (`Cache-Control: no-cache`: the URLs are not content-addressed, so the
//!   browser revalidates and gets `304` until the binary changes).
//! - `GET /notices.txt`: the install's third-party notices ([`ServeOptions::notices`]), linked
//!   from the mirror's About row.
//! - `GET /api/v1/about`, `GET /api/v1/schema`, `POST /api/v1/compress`, `POST /api/v1/sessions`,
//!   `GET|DELETE /api/v1/sessions/{id}` (summary, or the WebSocket on `Upgrade`),
//!   `GET /api/v1/sessions/{id}/files[/{index}[/preview|/original]]`,
//!   `GET /api/v1/sessions/{id}/archive`, `POST /api/v1/sessions/{id}/apply`,
//!   `PUT /api/v1/sessions/{id}/removed`; shapes are in `web/README.md`.
//!
//! # Security
//!
//! - With an access token every `/api/*` request needs `Authorization: Bearer <token>`; the
//!   WebSocket also accepts it as the `lighter.bearer.<base64url>` subprotocol and closes with
//!   `4401` when it is missing or wrong. Tokens are compared in constant time (SHA-256 digests).
//! - Binding to an address other than loopback without a token is refused
//!   ([`ServeError::UnauthenticatedRemote`]) unless [`ServeOptions::allow_unauthenticated_remote`]
//!   is set, which logs a warning instead: anyone who can reach the port could use the server.
//! - On loopback binds the `Host` header must name a loopback host (DNS-rebinding defence);
//!   cross-origin `Origin`s are rejected on state-changing requests and WebSocket upgrades.
//! - Responses carry the CSP, `nosniff` and `no-referrer` headers of `web/README.md`; API
//!   responses get a sandboxing CSP and `no-store`.
//!
//! # Resources
//!
//! Uploads stream to disk (never buffered whole in memory) under one folder per server in the
//! OS temp directory (or [`ServeOptions::temp_dir`]; private to the user on Unix), one
//! sub-folder per session. Results are written beside the uploads and streamed back; the
//! `output` setting is not exposed. Limits: [`Limits`]. Settled sessions nobody watches or
//! downloads expire after [`Limits::session_ttl`] and are the first evicted when sessions or disk
//! space run short; running sessions and sessions being downloaded are never evicted.
//! Everything is deleted when a session ends, when the server stops, and (for servers that
//! crashed) when the next server starts.

mod about;
mod api;
mod archive;
mod assets;
mod disk;
mod error;
mod names;
mod preview;
mod schema;
mod security;
mod sessions;
mod settings;
mod upload;
mod ws;

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use lighter_core::session::Engine;

/// How long the server waits for open requests after shutdown is requested.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Resource limits. The defaults suit a workstation; every value is a ceiling, not a reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Largest request body of one upload (`/compress` or `/sessions`), in bytes.
    pub max_upload_bytes: u64,
    /// Most files in one session.
    pub max_files: u32,
    /// Most sessions kept at once. Settled sessions nobody watches or downloads are evicted
    /// (least recently used first) to make room; when none is, new uploads get `503`.
    pub max_sessions: usize,
    /// A settled session with no open WebSocket or download is deleted this long after its last
    /// request.
    pub session_ttl: Duration,
    /// Free space kept on the temp volume. Uploads that would go below it evict settled sessions
    /// first and are refused with `507` when that is not enough.
    pub min_free_disk_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_upload_bytes: 64 << 30,
            max_files: 100_000,
            max_sessions: 32,
            session_ttl: Duration::from_secs(60 * 60),
            min_free_disk_bytes: 1 << 30,
        }
    }
}

/// What [`Server::bind`] needs. Its `Debug` output never shows the access token.
#[derive(Clone)]
pub struct ServeOptions {
    /// The engine every session runs on (global defaults, codecs, pools).
    pub engine: Engine,
    /// Address to listen on. Default `127.0.0.1:8080`; port 0 picks a free port.
    pub bind: SocketAddr,
    /// Required `Authorization: Bearer` token for `/api/*` and the WebSocket. Printable ASCII
    /// without spaces, 1-1024 characters.
    pub auth_token: Option<String>,
    /// Serve on a non-loopback address without a token (logs a warning). Off by default: such a
    /// bind is refused with [`ServeError::UnauthenticatedRemote`].
    pub allow_unauthenticated_remote: bool,
    /// Parent folder of the server's upload folder; `None` = the OS temp directory.
    pub temp_dir: Option<PathBuf>,
    pub limits: Limits,
    /// Third-party notices served at `/notices.txt` for the mirror's About row; `None` serves
    /// none and the page leaves `NOTICES` out. Default: the install's `THIRD_PARTY_NOTICES.txt`
    /// beside the executable (or in the macOS bundle's `Resources`, or the Linux packages'
    /// documentation folder) when it has one.
    pub notices: Option<PathBuf>,
}

impl std::fmt::Debug for ServeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeOptions")
            .field("engine", &self.engine)
            .field("bind", &self.bind)
            .field("auth_token", &self.auth_token.as_ref().map(|_| "<redacted>"))
            .field("allow_unauthenticated_remote", &self.allow_unauthenticated_remote)
            .field("temp_dir", &self.temp_dir)
            .field("limits", &self.limits)
            .field("notices", &self.notices)
            .finish()
    }
}

impl ServeOptions {
    /// Loopback on port 8080, no token, default limits, this install's notices.
    pub fn new(engine: Engine) -> Self {
        ServeOptions {
            engine,
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080),
            auth_token: None,
            allow_unauthenticated_remote: false,
            temp_dir: None,
            limits: Limits::default(),
            notices: about::locate_notices(),
        }
    }
}

/// Why the server could not start or stopped.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(
        "refusing to serve on {addr} without an access token: anyone who can reach this address could use the server. \
         Set an access token (--auth-token <secret>; the page asks for it once per tab), or bind to 127.0.0.1"
    )]
    UnauthenticatedRemote { addr: SocketAddr },
    #[error("the access token {0}")]
    InvalidToken(&'static str),
    #[error("cannot listen on {addr}: {source}{}", bind_hint(source))]
    Bind {
        addr: SocketAddr,
        #[source]
        source: io::Error,
    },
    #[error("cannot create the upload folder in {}: {source}", path.display())]
    TempDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("the server stopped: {0}")]
    Io(#[from] io::Error),
}

fn bind_hint(e: &io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::AddrInUse => " (another program uses this port; pick another with --bind)",
        io::ErrorKind::PermissionDenied => " (ports below 1024 need administrator rights on some systems)",
        io::ErrorKind::AddrNotAvailable => " (this machine has no such address)",
        _ => "",
    }
}

/// A bound server, ready to [`Server::run`].
pub struct Server {
    listener: tokio::net::TcpListener,
    addr: SocketAddr,
    state: Arc<sessions::AppState>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").field("addr", &self.addr).finish()
    }
}

impl Server {
    /// Validates the options, prepares the upload folder (removing ones left by servers that
    /// crashed) and binds the listener.
    pub async fn bind(options: ServeOptions) -> Result<Server, ServeError> {
        if let Some(token) = &options.auth_token {
            security::validate_token(token).map_err(ServeError::InvalidToken)?;
        }
        let loopback = options.bind.ip().is_loopback();
        if !loopback && options.auth_token.is_none() {
            if !options.allow_unauthenticated_remote {
                return Err(ServeError::UnauthenticatedRemote { addr: options.bind });
            }
            tracing::warn!(
                addr = %options.bind,
                "serving without an access token on a non-loopback address: anyone who can reach it can use the server"
            );
        }
        let base = options.temp_dir.clone().unwrap_or_else(std::env::temp_dir);
        let temp = tokio::task::spawn_blocking({
            let base = base.clone();
            move || disk::TempRoot::create(&base)
        })
        .await
        .map_err(|e| ServeError::TempDir { path: base.clone(), source: io::Error::other(e) })?
        .map_err(|source| ServeError::TempDir { path: base, source })?;
        let listener = tokio::net::TcpListener::bind(options.bind)
            .await
            .map_err(|source| ServeError::Bind { addr: options.bind, source })?;
        let addr = listener.local_addr().map_err(|source| ServeError::Bind { addr: options.bind, source })?;
        let state = Arc::new(sessions::AppState::new(options, temp, loopback));
        Ok(Server { listener, addr, state })
    }

    /// The address actually bound (useful with port 0).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// A URL that opens the mirror from this machine (`0.0.0.0`/`::` become loopback).
    pub fn url(&self) -> String {
        let ip = match self.addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            ip => ip,
        };
        format!("http://{}/", SocketAddr::new(ip, self.addr.port()))
    }

    /// Whether `/api/*` requires a token.
    pub fn requires_token(&self) -> bool {
        self.state.auth.is_some()
    }

    /// Serves until `shutdown` completes, then closes WebSockets, gives open requests a short
    /// grace period, cancels running sessions and deletes every uploaded and produced file.
    pub async fn run<F>(self, shutdown: F) -> Result<(), ServeError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let Server { listener, addr, state } = self;
        tracing::info!(%addr, "lighter serve listening");
        let app = api::router(Arc::clone(&state));
        let maintenance = tokio::spawn(sessions::maintenance(Arc::clone(&state)));
        let stopping = {
            let state = Arc::clone(&state);
            async move {
                shutdown.await;
                state.begin_shutdown();
            }
        };
        let serve = axum::serve(listener, app).with_graceful_shutdown(stopping).into_future();
        let mut stopped = state.stopping.subscribe();
        let result = tokio::select! {
            r = serve => r,
            () = async move {
                let _ = stopped.wait_for(|s| *s).await;
                tokio::time::sleep(SHUTDOWN_GRACE).await;
            } => Ok(()),
        };
        maintenance.abort();
        state.close_all().await;
        tracing::info!(%addr, "lighter serve stopped");
        result.map_err(ServeError::Io)
    }
}

/// [`Server::bind`] then [`Server::run`].
pub async fn serve<F>(options: ServeOptions, shutdown: F) -> Result<(), ServeError>
where
    F: Future<Output = ()> + Send + 'static,
{
    Server::bind(options).await?.run(shutdown).await
}
