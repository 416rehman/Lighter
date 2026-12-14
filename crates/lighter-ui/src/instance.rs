//! One Lighter app per user.
//!
//! The app serves two endpoints on its `lighter-ipc` thread:
//! - its own (`<endpoint>-app`), claimed before the window opens: a second `lighter-app`
//!   hands its files (or a focus request) to the first there and exits;
//! - the shared one every Lighter process uses (`lighter`, the file-manager extensions). It
//!   answers there while open. When a `lighter --from-list` batch holds it, the batch stays
//!   the instance until it finishes (it starts the app with files on the command line,
//!   `Handoff::CommandLineOnly`), and the app takes the endpoint over afterwards. The app never
//!   sends to the shared endpoint: a batch would answer by starting the app again.
//!
//! Files reach the window as [`Remote`] requests through the function given to
//! [`Connector::connect`]; requests that arrive before it are kept until then.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lighter_ipc::{
    Claim, ClientOptions, Endpoint, IpcServer, Mode, Request, Responder, ServerError, Source, list_file,
};
use tokio::sync::oneshot;

use crate::app::Remote;

/// Overrides the shared endpoint (a pipe name on Windows, a socket path elsewhere), as for
/// `lighter`, so tests and side-by-side installs never meet the user's running Lighter.
pub const ENDPOINT_ENV: &str = "LIGHTER_IPC_ENDPOINT";

/// How often the app tries to take the shared endpoint over while a batch holds it.
const TAKEOVER_RETRY: Duration = Duration::from_secs(2);

/// The reply to clicks the app does not handle: Instant and Aggressive run as a batch of
/// their own, with a notification, when the app refuses them.
const NOT_HERE: &str = "the Lighter app opens files in its window only";
const CLOSING: &str = "the Lighter app is closing";

/// The shared endpoint and the app's own.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub shared: Endpoint,
    pub app: Endpoint,
}

impl Endpoints {
    /// From `LIGHTER_IPC_ENDPOINT`, else the per-user endpoint.
    pub fn from_env() -> Result<Endpoints, String> {
        let shared = match std::env::var_os(ENDPOINT_ENV).filter(|v| !v.is_empty()) {
            Some(value) => custom_endpoint(value)?,
            None => Endpoint::for_current_user().map_err(|e| e.to_string())?,
        };
        Endpoints::for_shared(shared)
    }

    /// The app's endpoint beside `shared`.
    pub fn for_shared(shared: Endpoint) -> Result<Endpoints, String> {
        let app = app_endpoint(&shared)?;
        Ok(Endpoints { shared, app })
    }
}

#[cfg(windows)]
fn custom_endpoint(value: OsString) -> Result<Endpoint, String> {
    let text = value.to_string_lossy();
    let name = if text.len() >= 9 && text[..9].eq_ignore_ascii_case(r"\\.\pipe\") {
        value
    } else {
        OsString::from(format!(r"\\.\pipe\{text}"))
    };
    Endpoint::named_pipe(name).map_err(|e| format!("{ENDPOINT_ENV}: {e}"))
}

#[cfg(unix)]
fn custom_endpoint(value: OsString) -> Result<Endpoint, String> {
    Endpoint::unix_socket(PathBuf::from(value)).map_err(|e| format!("{ENDPOINT_ENV}: {e}"))
}

#[cfg(windows)]
fn app_endpoint(shared: &Endpoint) -> Result<Endpoint, String> {
    let mut name = shared.as_os_str().to_os_string();
    name.push("-app");
    Endpoint::named_pipe(name).map_err(|e| e.to_string())
}

/// `ipc.sock` → `ipc-app.sock` in the same private folder.
#[cfg(unix)]
fn app_endpoint(shared: &Endpoint) -> Result<Endpoint, String> {
    let path = shared.path();
    let mut name = path.file_stem().map(OsString::from).unwrap_or_default();
    name.push("-app");
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    Endpoint::unix_socket(path.with_file_name(name)).map_err(|e| e.to_string())
}

/// What this launch of the app was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// Files and folders from the command line (absolute paths).
    Open(Vec<PathBuf>),
    /// `--from-list <file>`: a list file, removed once read when it is a batch file.
    List(PathBuf),
    /// Nothing to open: show the app.
    Focus,
}

impl Launch {
    fn request(&self) -> Request {
        match self {
            Launch::Open(paths) if paths.is_empty() => Request::Focus,
            Launch::Open(paths) => {
                Request::Open { mode: Some(Mode::Slab), source: Source::Dock, action: None, paths: paths.clone() }
            }
            Launch::List(list) => {
                Request::OpenList { mode: Some(Mode::Slab), source: Source::Dock, action: None, list: list.clone() }
            }
            Launch::Focus => Request::Focus,
        }
    }
}

/// The outcome of [`claim`].
pub enum Claimed {
    /// The app that already runs took this launch's request: exit.
    Forwarded,
    /// This process is the app.
    Instance(Instance),
}

/// What a click means when the request does not say (the `[shell] mode` Global Default);
/// `None` when it cannot be read.
pub type DefaultMode = Arc<dyn Fn() -> Option<Mode> + Send + Sync>;

/// Becomes the app for this user, or hands `launch` to the app that already is. Blocks only
/// while handing over (up to the IPC client timeouts). Failures to use the endpoints leave
/// this process running on its own, logged.
pub fn claim(launch: &Launch, endpoints: Endpoints, default_mode: DefaultMode) -> Claimed {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::warn!(%e, "no IPC runtime; running without single-instance handling");
            return Claimed::Instance(Instance::standalone());
        }
    };
    let claimed = {
        let _entered = runtime.enter();
        IpcServer::claim_or_forward(&endpoints.app, &launch.request(), &ClientOptions::default())
    };
    let server = match claimed {
        Ok(Claim::Forwarded(_)) => return Claimed::Forwarded,
        Ok(Claim::Instance(server)) => server,
        // The other app has the request but did not confirm it: opening the files here as
        // well would show them twice.
        Err(ServerError::Forward(e)) if e.may_have_been_delivered() => {
            tracing::warn!(%e, "handed the files to the running Lighter app; it has not confirmed");
            return Claimed::Forwarded;
        }
        Err(e) => {
            tracing::warn!(%e, "running without single-instance handling");
            return Claimed::Instance(Instance::standalone());
        }
    };
    let delivery = Arc::new(Delivery::default());
    let (stop, stopped) = oneshot::channel();
    let serving = Serving { delivery: Arc::clone(&delivery), default_mode };
    let thread = std::thread::Builder::new()
        .name("lighter-ipc".into())
        .spawn(move || runtime.block_on(serving.run(server, endpoints.shared, stopped)));
    match thread {
        Ok(thread) => Claimed::Instance(Instance { delivery, stop: Some(stop), thread: Some(thread) }),
        Err(e) => {
            tracing::warn!(%e, "cannot start the IPC thread; running without single-instance handling");
            Claimed::Instance(Instance::standalone())
        }
    }
}

/// This process as the app: serves the endpoints until [`Instance::shutdown`].
pub struct Instance {
    delivery: Arc<Delivery>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Instance {
    fn standalone() -> Instance {
        Instance { delivery: Arc::new(Delivery::default()), stop: None, thread: None }
    }

    /// True when other processes can reach this app.
    pub fn is_serving(&self) -> bool {
        self.thread.is_some()
    }

    /// Where the window connects once its event loop exists.
    pub fn connector(&self) -> Connector {
        Connector(Arc::clone(&self.delivery))
    }

    /// Stops answering: later senders start or reach another process. Requests not yet
    /// delivered are refused so their senders handle them.
    pub fn shutdown(mut self) {
        self.delivery.close();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.delivery.close();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

/// Hands requests to the window ([`Instance::connector`]).
pub struct Connector(Arc<Delivery>);

impl Connector {
    /// Delivers requests to the window from now on, and those that came before. `deliver`
    /// returns false once the window is gone.
    pub fn connect(&self, deliver: impl Fn(Remote) -> bool + Send + 'static) {
        self.0.connect(Box::new(deliver));
    }
}

type Deliver = Box<dyn Fn(Remote) -> bool + Send>;

#[derive(Default)]
struct Delivery {
    state: Mutex<DeliveryState>,
}

enum DeliveryState {
    /// The window is not connected yet; requests wait here.
    Held(Vec<Remote>),
    Connected(Deliver),
    Closed,
}

impl Default for DeliveryState {
    fn default() -> Self {
        DeliveryState::Held(Vec::new())
    }
}

impl Delivery {
    fn lock(&self) -> std::sync::MutexGuard<'_, DeliveryState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn connect(&self, deliver: Deliver) {
        let mut state = self.lock();
        match std::mem::take(&mut *state) {
            DeliveryState::Held(held) => {
                for remote in held {
                    deliver(remote);
                }
                *state = DeliveryState::Connected(deliver);
            }
            DeliveryState::Connected(_) => *state = DeliveryState::Connected(deliver),
            DeliveryState::Closed => *state = DeliveryState::Closed,
        }
    }

    /// False when the window is gone.
    fn deliver(&self, remote: Remote) -> bool {
        let mut state = self.lock();
        match &mut *state {
            DeliveryState::Held(held) => {
                held.push(remote);
                true
            }
            DeliveryState::Connected(deliver) => deliver(remote),
            DeliveryState::Closed => false,
        }
    }

    fn close(&self) {
        *self.lock() = DeliveryState::Closed;
    }
}

struct Serving {
    delivery: Arc<Delivery>,
    default_mode: DefaultMode,
}

enum Next {
    Request(Request, Responder),
    /// The shared endpoint's accept loop stopped: bind it again.
    SharedStopped,
    TryShared,
    Stop,
}

impl Serving {
    async fn run(self, mut app: IpcServer, shared: Endpoint, mut stopped: oneshot::Receiver<()>) {
        let mut held: Option<IpcServer> = None;
        // Cleared when the shared endpoint cannot be used at all (another account holds it).
        let mut take_over = true;
        let mut next_try = tokio::time::Instant::now();
        loop {
            if held.is_none() && take_over && tokio::time::Instant::now() >= next_try {
                match IpcServer::try_bind_at(shared.clone()) {
                    Ok(Some(server)) => held = Some(server),
                    // A batch is the instance until it finishes.
                    Ok(None) => next_try = tokio::time::Instant::now() + TAKEOVER_RETRY,
                    Err(e) => {
                        tracing::warn!(%e, "cannot serve the shared Lighter endpoint");
                        take_over = false;
                    }
                }
            }
            let waiting = held.is_none() && take_over;
            let next = tokio::select! {
                r = app.recv() => match r {
                    Some((request, responder)) => Next::Request(request, responder),
                    None => Next::Stop,
                },
                r = recv_held(&mut held) => match r {
                    Some((request, responder)) => Next::Request(request, responder),
                    None => Next::SharedStopped,
                },
                () = tokio::time::sleep_until(next_try), if waiting => Next::TryShared,
                _ = &mut stopped => Next::Stop,
            };
            match next {
                Next::Request(request, responder) => self.handle(request, responder).await,
                Next::SharedStopped => {
                    held = None;
                    next_try = tokio::time::Instant::now() + TAKEOVER_RETRY;
                }
                Next::TryShared => {}
                Next::Stop => break,
            }
        }
        app.shutdown().await;
        if let Some(server) = held {
            server.shutdown().await;
        }
    }

    async fn handle(&self, request: Request, responder: Responder) {
        match request {
            Request::Open { mode, paths, .. } => {
                if !self.opens_here(mode).await {
                    return responder.error(NOT_HERE);
                }
                let n = paths.len() as u64;
                self.deliver(Remote::Open(paths), n, responder);
            }
            Request::OpenList { mode, list, .. } => {
                if !self.opens_here(mode).await {
                    return responder.error(NOT_HERE);
                }
                match tokio::task::spawn_blocking(move || read_list(&list)).await {
                    Ok(Ok(paths)) => {
                        let n = paths.len() as u64;
                        self.deliver(Remote::Open(paths), n, responder);
                    }
                    Ok(Err(e)) => responder.error(e),
                    Err(e) => responder.error(e.to_string()),
                }
            }
            Request::Focus => self.deliver(Remote::Focus, 0, responder),
            Request::Ping => responder.ack(0),
        }
    }

    fn deliver(&self, remote: Remote, accepted: u64, responder: Responder) {
        if self.delivery.deliver(remote) {
            responder.ack(accepted);
        } else {
            responder.error(CLOSING);
        }
    }

    /// Slab requests open here; Instant and Aggressive are refused (their sender runs them as
    /// a batch). A request without a mode follows the `[shell] mode` default.
    async fn opens_here(&self, mode: Option<Mode>) -> bool {
        let mode = match mode {
            Some(m) => Some(m),
            None => {
                let resolve = Arc::clone(&self.default_mode);
                tokio::task::spawn_blocking(move || resolve()).await.ok().flatten()
            }
        };
        mode == Some(Mode::Slab)
    }
}

async fn recv_held(held: &mut Option<IpcServer>) -> Option<(Request, Responder)> {
    match held {
        Some(server) => server.recv().await,
        None => std::future::pending().await,
    }
}

/// The paths of a list file; a batch file is removed once read.
pub fn read_list(list: &Path) -> Result<Vec<PathBuf>, String> {
    let contents = list_file::read(list).map_err(|e| format!("{}: {e}", list.display()))?;
    if let Err(e) = list_file::remove_batch_file(list) {
        tracing::warn!(%e, list = %list.display(), "cannot delete the list file");
    }
    for rejected in contents.rejected.iter().take(5) {
        tracing::warn!(list = %list.display(), "{rejected}");
    }
    Ok(contents.paths)
}
