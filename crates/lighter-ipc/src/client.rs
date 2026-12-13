//! Synchronous client: no async runtime, no serde. Used by the shell extensions, the CLI and
//! the app's own second launches to hand work to the running instance.

use std::fmt;
use std::io;
use std::time::Duration;

use crate::endpoint::{Endpoint, EndpointError};
use crate::protocol::{MAX_REPLY_LEN, Reply, Request, SHUTTING_DOWN};

/// Timeouts for one exchange with the instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientOptions {
    /// How long to wait for the instance to accept the connection (default 200 ms). A missing
    /// instance is reported at once, not after this timeout.
    pub connect_timeout: Duration,
    /// How long any single read or write may make no progress, including the wait for the
    /// reply after the request is sent (default 2 s). Large requests are not penalized: the
    /// limit applies to stalls, not to total transfer time.
    pub io_timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self { connect_timeout: Duration::from_millis(200), io_timeout: Duration::from_secs(2) }
    }
}

/// The instance took the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ack {
    /// Paths queued by the instance (0 for `focus` and `ping`).
    pub accepted: u64,
}

/// The stage of an exchange at which it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Opening the connection; nothing was sent.
    Connect,
    /// Writing the request; the instance did not get a complete request, so it will not act on
    /// it.
    Send,
    /// The request was fully sent; the instance may still act on it.
    Reply,
}

impl Phase {
    fn doing(self) -> &'static str {
        match self {
            Phase::Connect => "connecting",
            Phase::Send => "sending the request",
            Phase::Reply => "waiting for the reply",
        }
    }
}

/// Why a request did not reach (or was refused by) the instance.
#[derive(Debug)]
pub enum ClientError {
    /// No instance is listening, or the one that was hung up on a new connection without
    /// taking the request (it is exiting). The caller should do the work itself (or launch
    /// one).
    NoInstance,
    /// The instance did not respond in time. With [`Phase::Reply`] delivery is unknown.
    Timeout(Phase),
    /// The instance answered with an `error` reply.
    Rejected(String),
    /// The endpoint belongs to another user or security context (an elevated instance, a
    /// squatted pipe name, a foreign runtime directory). It was not used.
    Denied(String),
    /// The peer broke the protocol (bad frame, bad JSON, closed mid-exchange), or the connection
    /// had already failed. With [`Phase::Reply`] delivery is unknown.
    Protocol(Phase, String),
    /// The request cannot be sent as given (no paths, NUL in a path, too large).
    InvalidRequest(String),
    /// The default endpoint could not be determined.
    Endpoint(EndpointError),
    /// The OS reported an error. With [`Phase::Reply`] delivery is unknown.
    Io(Phase, io::Error),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::NoInstance => f.write_str("no Lighter instance is running"),
            ClientError::Timeout(Phase::Connect) => {
                f.write_str("the running Lighter instance did not accept the connection in time")
            }
            ClientError::Timeout(Phase::Send) => {
                f.write_str("the running Lighter instance stopped reading the request")
            }
            ClientError::Timeout(Phase::Reply) => {
                f.write_str("the running Lighter instance did not reply in time; it may still process the request")
            }
            ClientError::Rejected(message) => write!(f, "the running Lighter instance refused the request: {message}"),
            ClientError::Denied(why) => write!(f, "refusing to use the Lighter IPC endpoint: {why}"),
            ClientError::Protocol(_, why) => write!(f, "unexpected response from the Lighter instance: {why}"),
            ClientError::InvalidRequest(why) => write!(f, "invalid request: {why}"),
            ClientError::Endpoint(e) => e.fmt(f),
            ClientError::Io(phase, e) => write!(f, "IPC error while {}: {e}", phase.doing()),
        }
    }
}

impl ClientError {
    /// True when no instance will act on the request, so the caller should do the work itself
    /// (or become the instance): none is running, or the one that was is exiting and refused
    /// the request without passing it to the application.
    pub fn is_no_instance(&self) -> bool {
        match self {
            ClientError::NoInstance => true,
            ClientError::Rejected(message) => message == SHUTTING_DOWN,
            _ => false,
        }
    }

    /// The stage at which the exchange failed, for the errors that happen during one.
    pub fn phase(&self) -> Option<Phase> {
        match self {
            ClientError::Timeout(phase) | ClientError::Protocol(phase, _) | ClientError::Io(phase, _) => Some(*phase),
            _ => None,
        }
    }

    /// True when the request was fully sent before the failure, so the instance may act on it
    /// even though no reply arrived: the caller must not do the work a second time (and
    /// should not report it as failed). False for every other error, after which the request
    /// certainly was not acted on.
    pub fn may_have_been_delivered(&self) -> bool {
        self.phase() == Some(Phase::Reply)
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ClientError::Endpoint(e) => Some(e),
            ClientError::Io(_, e) => Some(e),
            _ => None,
        }
    }
}

/// Sends `request` to the current user's instance and waits for its reply.
pub fn send(request: &Request, options: &ClientOptions) -> Result<Ack, ClientError> {
    let endpoint = Endpoint::for_current_user().map_err(ClientError::Endpoint)?;
    Connection::connect(&endpoint, options)?.request(request)
}

/// An open connection to the instance. Requests on one connection are answered in order.
/// After any failure other than [`ClientError::Rejected`] the stream may be mid-frame, so the
/// connection refuses further requests; connect again. The instance closes connections that
/// stay idle for 30 seconds.
pub struct Connection {
    stream: Stream,
    broken: bool,
    /// No request was sent yet.
    fresh: bool,
}

#[cfg(windows)]
type Stream = crate::sys::windows::PipeStream;
#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;

/// Bytes per write call; each must complete within `io_timeout`.
const WRITE_CHUNK: usize = 1024 * 1024;

impl Connection {
    /// Connects to `endpoint`, verifying it belongs to the current user.
    pub fn connect(endpoint: &Endpoint, options: &ClientOptions) -> Result<Self, ClientError> {
        let mut stream = open(endpoint, options.connect_timeout)?;
        set_io_timeout(&mut stream, options.io_timeout)?;
        Ok(Self { stream, broken: false, fresh: true })
    }

    /// Sends one request and returns the instance's acknowledgement. Relative paths are
    /// resolved against this process's working directory first.
    ///
    /// On Windows every request but `ping` also lets the instance bring its window to the
    /// front (`AllowSetForegroundWindow`), which the focus-stealing rules otherwise forbid
    /// for a process the user did not just click; the slab needs that for `focus` and for
    /// files opened in slab mode.
    pub fn request(&mut self, request: &Request) -> Result<Ack, ClientError> {
        let frame = request.encode_frame().map_err(ClientError::InvalidRequest)?;
        if self.broken {
            return Err(ClientError::Protocol(Phase::Send, "this connection failed earlier; connect again".into()));
        }
        #[cfg(windows)]
        if !matches!(request, Request::Ping) {
            self.stream.allow_server_foreground();
        }
        let fresh = std::mem::replace(&mut self.fresh, false);
        if let Err(e) = self.write_all(&frame) {
            self.broken = true;
            let hung_up = matches!(&e, ClientError::Io(_, io) if is_disconnect(io));
            // The instance may have refused the request and hung up; prefer its reason.
            if hung_up && let Ok(reply) = self.read_reply() {
                return into_ack(reply);
            }
            // Hanging up on a new connection before reading anything is what an exiting
            // instance does: the request was not taken, so the caller should handle it.
            return Err(if hung_up && fresh { ClientError::NoInstance } else { e });
        }
        let reply = self.read_reply();
        self.broken = reply.is_err();
        into_ack(reply?)
    }

    fn write_all(&mut self, mut buf: &[u8]) -> Result<(), ClientError> {
        while !buf.is_empty() {
            let chunk = &buf[..buf.len().min(WRITE_CHUNK)];
            match write(&mut self.stream, chunk) {
                Ok(0) => {
                    return Err(ClientError::Protocol(
                        Phase::Send,
                        "the instance closed the connection during the request".into(),
                    ));
                }
                Ok(n) => buf = &buf[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if is_timeout(&e) => return Err(ClientError::Timeout(Phase::Send)),
                Err(e) => return Err(ClientError::Io(Phase::Send, e)),
            }
        }
        Ok(())
    }

    /// Fills `buf`; `Ok(false)` if the stream ended before the first byte.
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<bool, ClientError> {
        let mut filled = 0;
        while filled < buf.len() {
            match read(&mut self.stream, &mut buf[filled..]) {
                Ok(0) if filled == 0 => return Ok(false),
                Ok(0) => return Err(ClientError::Protocol(Phase::Reply, "the reply was cut off".into())),
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if is_timeout(&e) => return Err(ClientError::Timeout(Phase::Reply)),
                Err(e) if is_disconnect(&e) && filled == 0 => return Ok(false),
                Err(e) => return Err(ClientError::Io(Phase::Reply, e)),
            }
        }
        Ok(true)
    }

    fn read_reply(&mut self) -> Result<Reply, ClientError> {
        let mut header = [0u8; 4];
        if !self.read_exact(&mut header)? {
            return Err(ClientError::Protocol(
                Phase::Reply,
                "the instance closed the connection without replying".into(),
            ));
        }
        let len = u32::from_le_bytes(header) as usize;
        if len == 0 || len > MAX_REPLY_LEN {
            return Err(ClientError::Protocol(
                Phase::Reply,
                format!("reply length {len} is outside 1..={MAX_REPLY_LEN}"),
            ));
        }
        let mut body = vec![0u8; len];
        if !self.read_exact(&mut body)? {
            return Err(ClientError::Protocol(Phase::Reply, "the reply was cut off".into()));
        }
        Reply::decode(&body).map_err(|why| ClientError::Protocol(Phase::Reply, why))
    }
}

fn into_ack(reply: Reply) -> Result<Ack, ClientError> {
    match reply {
        Reply::Ack { accepted } => Ok(Ack { accepted }),
        Reply::Error { message } => Err(ClientError::Rejected(message)),
    }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
}

fn is_disconnect(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted)
}

#[cfg(windows)]
fn open(endpoint: &Endpoint, timeout: Duration) -> Result<Stream, ClientError> {
    use crate::sys::windows::{self, ConnectError};
    let user = windows::current_user().map_err(|e| ClientError::Endpoint(EndpointError::Identity(e)))?;
    windows::connect(endpoint.as_os_str(), timeout, user).map_err(|e| match e {
        ConnectError::NotFound => ClientError::NoInstance,
        ConnectError::TimedOut => ClientError::Timeout(Phase::Connect),
        ConnectError::AccessDenied => ClientError::Denied(
            "access denied; Lighter is probably running with different privileges (for example as administrator)"
                .into(),
        ),
        ConnectError::ForeignOwner => {
            ClientError::Denied(format!("{endpoint} is owned by another account (possible pipe squatting)"))
        }
        ConnectError::Io(e) => ClientError::Io(Phase::Connect, e),
    })
}

#[cfg(unix)]
fn open(endpoint: &Endpoint, timeout: Duration) -> Result<Stream, ClientError> {
    use crate::sys::unix;
    match unix::check_private_dir(endpoint.dir()).map_err(|e| ClientError::Io(Phase::Connect, e))? {
        Ok(true) => {}
        Ok(false) => return Err(ClientError::NoInstance),
        Err(untrusted) => return Err(ClientError::Denied(untrusted.to_string())),
    }
    match unix::check_socket(endpoint.path()).map_err(|e| ClientError::Io(Phase::Connect, e))? {
        Ok(true) => {}
        Ok(false) => return Err(ClientError::NoInstance),
        Err(untrusted) => return Err(ClientError::Denied(untrusted.to_string())),
    }
    unix::connect(endpoint.path(), timeout).map_err(|e| match e.kind() {
        // A leftover socket file with no listener refuses connections: nobody is running.
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ClientError::NoInstance,
        io::ErrorKind::TimedOut => ClientError::Timeout(Phase::Connect),
        io::ErrorKind::PermissionDenied => ClientError::Denied(format!("permission denied connecting to {endpoint}")),
        _ => ClientError::Io(Phase::Connect, e),
    })
}

#[cfg(windows)]
fn set_io_timeout(stream: &mut Stream, timeout: Duration) -> Result<(), ClientError> {
    stream.set_timeout(timeout);
    Ok(())
}

#[cfg(unix)]
fn set_io_timeout(stream: &mut Stream, timeout: Duration) -> Result<(), ClientError> {
    // A zero timeout means "block forever" to the OS; the smallest real wait is 1 µs.
    let timeout = Some(timeout.max(Duration::from_micros(1)));
    stream.set_read_timeout(timeout).map_err(|e| ClientError::Io(Phase::Connect, e))?;
    stream.set_write_timeout(timeout).map_err(|e| ClientError::Io(Phase::Connect, e))
}

#[cfg(windows)]
fn write(stream: &mut Stream, buf: &[u8]) -> io::Result<usize> {
    stream.write(buf)
}

#[cfg(windows)]
fn read(stream: &mut Stream, buf: &mut [u8]) -> io::Result<usize> {
    stream.read(buf)
}

#[cfg(unix)]
fn write(stream: &mut Stream, buf: &[u8]) -> io::Result<usize> {
    crate::sys::unix::write(stream, buf)
}

#[cfg(unix)]
fn read(stream: &mut Stream, buf: &mut [u8]) -> io::Result<usize> {
    crate::sys::unix::read(stream, buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_shell_contract() {
        let options = ClientOptions::default();
        assert_eq!(options.connect_timeout, Duration::from_millis(200));
        assert_eq!(options.io_timeout, Duration::from_secs(2));
    }

    #[test]
    fn error_messages_are_actionable() {
        assert_eq!(ClientError::NoInstance.to_string(), "no Lighter instance is running");
        assert!(ClientError::Timeout(Phase::Reply).to_string().contains("may still process"));
        assert!(ClientError::Rejected("busy".into()).to_string().ends_with(": busy"));
    }

    #[test]
    fn a_stopping_instance_counts_as_no_instance() {
        assert!(ClientError::NoInstance.is_no_instance());
        assert!(ClientError::Rejected(SHUTTING_DOWN.into()).is_no_instance());
        assert!(!ClientError::Rejected("disk is read-only".into()).is_no_instance());
        assert!(!ClientError::Timeout(Phase::Reply).is_no_instance());
        assert!(!ClientError::Protocol(Phase::Reply, "x".into()).is_no_instance());
        assert!(ClientError::Protocol(Phase::Reply, "x".into()).may_have_been_delivered());
        assert!(ClientError::Io(Phase::Reply, io::ErrorKind::BrokenPipe.into()).may_have_been_delivered());
        assert!(ClientError::Timeout(Phase::Reply).may_have_been_delivered());
        assert!(!ClientError::Protocol(Phase::Send, "x".into()).may_have_been_delivered());
        assert!(!ClientError::Io(Phase::Send, io::ErrorKind::BrokenPipe.into()).may_have_been_delivered());
        assert!(!ClientError::Timeout(Phase::Connect).may_have_been_delivered());
        assert!(!ClientError::NoInstance.may_have_been_delivered());
        assert_eq!(ClientError::Io(Phase::Connect, io::ErrorKind::Other.into()).phase(), Some(Phase::Connect));
        assert_eq!(ClientError::Rejected("x".into()).phase(), None);
        assert!(
            ClientError::Io(Phase::Send, io::ErrorKind::BrokenPipe.into()).to_string().contains("sending the request")
        );
    }

    #[cfg(windows)]
    #[test]
    fn missing_instance_is_reported_without_waiting() {
        let endpoint = Endpoint::named_pipe(r"\\.\pipe\lighter-ipc-test-nobody-4c1b").unwrap();
        let start = std::time::Instant::now();
        let options = ClientOptions { connect_timeout: Duration::from_secs(5), ..ClientOptions::default() };
        assert!(matches!(Connection::connect(&endpoint, &options), Err(ClientError::NoInstance)));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn missing_instance_is_reported_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::unix_socket(dir.path().join("ipc.sock")).unwrap();
        let options = ClientOptions { connect_timeout: Duration::from_secs(5), ..ClientOptions::default() };
        let start = std::time::Instant::now();
        assert!(matches!(Connection::connect(&endpoint, &options), Err(ClientError::NoInstance)));
        // A stale socket file (listener gone) is also "no instance".
        drop(std::os::unix::net::UnixListener::bind(endpoint.path()).unwrap());
        assert!(matches!(Connection::connect(&endpoint, &options), Err(ClientError::NoInstance)));
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
