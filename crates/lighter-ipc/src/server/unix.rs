//! Unix-socket server. Exclusivity comes from an advisory lock (`ipc.sock.lock`, released by
//! the kernel when the process dies), so stale sockets are safe to replace and two starting
//! processes can never both bind.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UnixListener;
use tokio::task::{JoinHandle, JoinSet};

use super::{RETRY_DELAY, ServerError, Shared, StopSignal, serve_connection, wind_down};
use crate::endpoint::Endpoint;
use crate::sys::unix as sys;

/// How long try_bind spends checking whether an existing socket is alive.
const PROBE_TIMEOUT: Duration = Duration::from_millis(100);

pub(super) struct Bound {
    task: JoinHandle<()>,
    socket: SocketGuard,
}

impl Bound {
    /// Removes the socket file and releases the lock at once (new clients see no instance),
    /// then waits for the listener and the remaining connections to close.
    pub(super) async fn release(self) {
        drop(self.socket);
        let _ = self.task.await;
    }
}

/// Removes our socket file on drop (only if it is still ours), then releases the lock.
struct SocketGuard {
    path: PathBuf,
    dev: u64,
    ino: u64,
    _lock: File,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && meta.dev() == self.dev
            && meta.ino() == self.ino
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(super) fn bind(endpoint: &Endpoint, shared: Arc<Shared>, stop: StopSignal) -> Result<Option<Bound>, ServerError> {
    let path = endpoint.path();
    sys::ensure_private_dir(endpoint.dir())?.map_err(|why| ServerError::Insecure(why.to_string()))?;

    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(ServerError::Io(e)),
    }

    // With the lock held a socket file is stale, unless something that ignores the lock is
    // serving it: test with a connect before deleting anything.
    match sys::check_socket(path)? {
        Ok(false) => {}
        Ok(true) => match sys::connect(path, PROBE_TIMEOUT) {
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => return Ok(None),
            Err(_) => match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(ServerError::Io(e)),
            },
        },
        Err(why) => return Err(ServerError::Insecure(why.to_string())),
    }

    let listener = UnixListener::bind(path)?;
    // The directory is already 0700; this keeps the socket private even if it is moved.
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let meta = fs::symlink_metadata(path)?;
    let socket = SocketGuard { path: path.to_owned(), dev: meta.dev(), ino: meta.ino(), _lock: lock };
    let task = tokio::spawn(accept_loop(listener, shared, stop));
    Ok(Some(Bound { task, socket }))
}

async fn accept_loop(listener: UnixListener, shared: Arc<Shared>, mut stop: StopSignal) {
    let uid = sys::euid();
    let mut connections = JoinSet::new();
    loop {
        let permit = tokio::select! {
            // While a slot is free, go on to serve a client that is already waiting.
            biased;
            permit = shared.connections.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
            _ = stop.changed() => break,
        };
        let accepted = tokio::select! {
            // Clients already in the backlog are served (and refused, if the server is
            // stopping) rather than cut off.
            biased;
            accepted = listener.accept() => accepted,
            _ = stop.changed() => break,
        };
        match accepted {
            Ok((stream, _)) => {
                // The 0700 directory already keeps other users out; this also covers a socket
                // reached through a descriptor passed to another user.
                match stream.peer_cred() {
                    Ok(cred) if cred.uid() == uid => {
                        connections.spawn(serve_connection(stream, shared.clone(), permit, stop.clone()));
                    }
                    Ok(cred) => tracing::warn!(peer_uid = cred.uid(), "rejected IPC connection from another user"),
                    Err(e) => tracing::debug!(error = %e, "cannot read IPC peer credentials; connection dropped"),
                }
            }
            Err(e) => {
                // Usually EMFILE/ENFILE: back off instead of spinning.
                tracing::warn!(error = %e, "IPC accept failed; retrying");
                tokio::select! {
                    _ = tokio::time::sleep(RETRY_DELAY) => {}
                    _ = stop.changed() => break,
                }
            }
        }
        while connections.try_join_next().is_some() {}
    }
    drop(listener);
    wind_down(connections).await;
}
