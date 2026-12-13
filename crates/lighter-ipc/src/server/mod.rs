//! The instance side: owns the endpoint exclusively and turns connections into a stream of
//! `(Request, Responder)` pairs.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::client::{Ack, ClientError, ClientOptions, Connection, Phase};
use crate::endpoint::{Endpoint, EndpointError};
use crate::protocol::{MAX_MESSAGE_LEN, Reply, Request, SHUTTING_DOWN, decode_request};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

/// Requests waiting for the application before connection tasks block.
const REQUEST_QUEUE: usize = 64;
/// Connections served at once; further clients wait at the OS level.
const MAX_CONNECTIONS: usize = 64;
/// A connection that makes no progress this long (between or within frames) is closed.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a connection waits for the application to answer a request.
const HANDLER_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Frames are read in steps of this size so a lying length prefix cannot reserve 256 MiB.
const READ_CHUNK: usize = 1024 * 1024;
/// Bodies above this are parsed on the blocking pool instead of a runtime worker.
const INLINE_PARSE_MAX: usize = 64 * 1024;
/// Pause before retrying after an accept or pipe-creation failure.
const RETRY_DELAY: Duration = Duration::from_millis(100);
/// After the server stops, how long connections in the middle of an exchange may take to send
/// their (error) reply before they are cut off.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Stop signal for the accept loop and its connections: the sender is dropped to stop, which
/// wakes every `changed()` with an error.
type StopSignal = watch::Receiver<()>;

/// The running instance's IPC endpoint.
///
/// Dropping it stops accepting connections and (on Unix) removes the socket file at once.
/// Requests that were received but not yet handed to the application, and requests still
/// arriving on open connections, are answered with an error the client recognizes
/// ([`ClientError::is_no_instance`]), so a sender never loses a selection to a closing
/// instance: it starts its own. The remaining connections wind down on the runtime;
/// [`IpcServer::shutdown`] waits for that, so the endpoint is free when it returns.
///
/// ```no_run
/// # async fn instance() -> Result<(), Box<dyn std::error::Error>> {
/// use lighter_ipc::{IpcServer, Request, list_file};
///
/// let Some(mut server) = IpcServer::try_bind()? else {
///     // Another process is the instance: forward the work with lighter_ipc::send(..), or
///     // use IpcServer::claim_or_forward for both steps.
///     return Ok(());
/// };
/// while let Some((request, responder)) = server.recv().await {
///     match request {
///         Request::Open { paths, .. } => responder.ack(paths.len() as u64),
///         Request::OpenList { list, .. } => match list_file::read(&list) {
///             Ok(contents) => {
///                 let _ = list_file::remove_batch_file(&list);
///                 responder.ack(contents.paths.len() as u64);
///             }
///             Err(e) => responder.error(e.to_string()),
///         },
///         Request::Focus | Request::Ping => responder.ack(0),
///     }
/// #   break;
/// }
/// // Done: release the endpoint before exiting so late senders start their own instance.
/// server.shutdown().await;
/// # Ok(()) }
/// ```
pub struct IpcServer {
    endpoint: Endpoint,
    requests: mpsc::Receiver<(Request, Responder)>,
    /// `None` once stopped (dropping the sender is the stop signal).
    stop: Option<watch::Sender<()>>,
    /// `None` after [`IpcServer::shutdown`] took it.
    bound: Option<platform::Bound>,
}

/// Answers one request. Dropping it unanswered replies with an error, so a client never
/// waits on a request the application forgot.
pub struct Responder {
    tx: Option<oneshot::Sender<Reply>>,
}

/// Why the endpoint could not be acquired.
#[derive(Debug)]
pub enum ServerError {
    /// `try_bind` was called outside a Tokio runtime.
    NoRuntime,
    Endpoint(EndpointError),
    /// Unix: the socket directory or file belongs to someone else or is writable by others.
    Insecure(String),
    /// The endpoint is held by another account (pipe squatting); it cannot be used.
    Hijacked(String),
    /// Another instance holds the endpoint but this process may not talk to it (for example
    /// it runs elevated and we do not).
    Denied(String),
    /// [`IpcServer::claim_or_forward`]: the running instance did not take the request.
    Forward(ClientError),
    Io(io::Error),
}

/// Outcome of [`IpcServer::claim_or_forward`].
#[derive(Debug)]
pub enum Claim {
    /// This process is now the instance; the request was not sent anywhere.
    Instance(IpcServer),
    /// Another process is the instance and accepted the request.
    Forwarded(Ack),
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServerError::NoRuntime => {
                f.write_str("IpcServer::try_bind must be called inside a Tokio runtime with I/O enabled")
            }
            ServerError::Endpoint(e) => e.fmt(f),
            ServerError::Insecure(why) => write!(f, "the IPC endpoint is not private to this user: {why}"),
            ServerError::Hijacked(why) => f.write_str(why),
            ServerError::Denied(why) => f.write_str(why),
            ServerError::Forward(e) => e.fmt(f),
            ServerError::Io(e) => write!(f, "cannot open the IPC endpoint: {e}"),
        }
    }
}

impl std::error::Error for ServerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ServerError::Endpoint(e) => Some(e),
            ServerError::Forward(e) => Some(e),
            ServerError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for ServerError {
    fn from(e: io::Error) -> Self {
        ServerError::Io(e)
    }
}

impl IpcServer {
    /// Becomes the instance for the current user, or returns `Ok(None)` if another process
    /// already is (forward the work to it with [`crate::send`]). Must be called inside a
    /// Tokio runtime; the accept loop runs on it.
    pub fn try_bind() -> Result<Option<Self>, ServerError> {
        Self::try_bind_at(Endpoint::for_current_user().map_err(ServerError::Endpoint)?)
    }

    /// [`IpcServer::try_bind`] at a custom endpoint.
    pub fn try_bind_at(endpoint: Endpoint) -> Result<Option<Self>, ServerError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(ServerError::NoRuntime);
        }
        let (tx, requests) = mpsc::channel(REQUEST_QUEUE);
        let (stop, stopped) = watch::channel(());
        let shared = Arc::new(Shared { requests: tx, connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)) });
        Ok(platform::bind(&endpoint, shared, stopped)?.map(|bound| IpcServer {
            endpoint,
            requests,
            stop: Some(stop),
            bound: Some(bound),
        }))
    }

    /// The single-instance handshake in one call: becomes the instance, or hands `request` to
    /// the process that already is. Covers the races where that process exits between the two
    /// steps, is shutting down, or is briefly busy, by trying again.
    ///
    /// Blocks for up to the client timeouts in `options` while forwarding, so call it at
    /// startup or from `spawn_blocking`; like [`IpcServer::try_bind`] it needs a Tokio runtime
    /// context.
    pub fn claim_or_forward(
        endpoint: &Endpoint,
        request: &Request,
        options: &ClientOptions,
    ) -> Result<Claim, ServerError> {
        const ATTEMPTS: u32 = 3;
        let mut last = ClientError::NoInstance;
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(RETRY_DELAY * attempt);
            }
            if let Some(server) = Self::try_bind_at(endpoint.clone())? {
                return Ok(Claim::Instance(server));
            }
            match Connection::connect(endpoint, options).and_then(|mut c| c.request(request)) {
                Ok(ack) => return Ok(Claim::Forwarded(ack)),
                // The holder went away, is exiting (it refused the request unseen), has not
                // bound its socket yet, or is winding down its last connections: try again.
                Err(e) if e.is_no_instance() || matches!(e, ClientError::Timeout(Phase::Connect)) => last = e,
                Err(e) => return Err(ServerError::Forward(e)),
            }
        }
        Err(ServerError::Forward(last))
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The next request. `None` only if the accept loop has stopped.
    pub async fn recv(&mut self) -> Option<(Request, Responder)> {
        self.requests.recv().await
    }

    /// The next request if one is waiting, for event loops that poll once per frame.
    pub fn try_recv(&mut self) -> Option<(Request, Responder)> {
        self.requests.try_recv().ok()
    }

    /// Stops being the instance and waits until the endpoint is released: new clients get
    /// [`ClientError::NoInstance`] once this returns. Requests not yet received with
    /// [`IpcServer::recv`] are refused so their senders handle them; connections in the
    /// middle of an exchange get up to two seconds to receive that answer.
    ///
    /// Call it before a batch process exits, so a selection sent in its last moments is never
    /// lost; answer the [`Responder`]s you still hold first. Dropping the server does the
    /// same without waiting.
    pub async fn shutdown(mut self) {
        self.stop_accepting();
        if let Some(bound) = self.bound.take() {
            bound.release().await;
        }
    }

    fn stop_accepting(&mut self) {
        // Dropping the sender wakes the accept loop and every idle connection.
        self.stop = None;
        // Nothing reaches the application from here on; requests it has not seen are refused
        // with the message clients treat as "no instance", so they process them themselves.
        self.requests.close();
        while let Ok((_, responder)) = self.requests.try_recv() {
            responder.error(SHUTTING_DOWN);
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop_accepting();
    }
}

impl fmt::Debug for IpcServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IpcServer").field("endpoint", &self.endpoint).finish_non_exhaustive()
    }
}

impl Responder {
    fn new(tx: oneshot::Sender<Reply>) -> Self {
        Self { tx: Some(tx) }
    }

    /// Accepts the request; `accepted` is the number of paths queued (0 for focus).
    pub fn ack(self, accepted: u64) {
        self.reply(Reply::Ack { accepted });
    }

    /// Refuses the request with a message shown to the sender.
    pub fn error(self, message: impl Into<String>) {
        self.reply(Reply::Error { message: message.into() });
    }

    pub fn reply(mut self, reply: Reply) {
        if let Some(tx) = self.tx.take() {
            // The client may have given up already; nothing to do then.
            let _ = tx.send(reply);
        }
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Reply::Error { message: "the instance dropped the request without handling it".into() });
        }
    }
}

impl fmt::Debug for Responder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Responder").field("answered", &self.tx.is_none()).finish()
    }
}

struct Shared {
    requests: mpsc::Sender<(Request, Responder)>,
    connections: Arc<Semaphore>,
}

/// Holds a connection slot; dropped when the connection task ends.
type ConnectionPermit = tokio::sync::OwnedSemaphorePermit;

enum FrameError {
    /// The length prefix is 0 or above the limit; the stream cannot be resynchronized.
    BadLength(usize),
    /// Closed, timed out or failed mid-frame.
    Broken,
}

/// Serves request/reply exchanges on one connection until the client closes it.
async fn serve_connection<S>(mut stream: S, shared: Arc<Shared>, _permit: ConnectionPermit, mut stop: StopSignal)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let body = match read_frame(&mut stream, &mut stop).await {
            Ok(Some(body)) => body,
            Ok(None) => return,
            Err(FrameError::BadLength(len)) => {
                let message = if len == 0 {
                    "empty message".to_owned()
                } else {
                    format!("message of {len} bytes exceeds the {MAX_MESSAGE_LEN}-byte limit")
                };
                let _ = write_reply(&mut stream, &Reply::Error { message }).await;
                return;
            }
            Err(FrameError::Broken) => return,
        };
        let reply = match decode(body).await {
            Ok(request) => dispatch(&shared, request).await,
            Err(message) => Reply::Error { message },
        };
        if write_reply(&mut stream, &reply).await.is_err() {
            return;
        }
    }
}

/// `Ok(None)` on a clean close between frames, or when the server stops while the client is
/// idle. A frame that has started is always read to the end so its sender gets an answer.
async fn read_frame<S: AsyncRead + Unpin>(
    stream: &mut S,
    stop: &mut StopSignal,
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut header = [0u8; 4];
    let mut filled = 0;
    while filled < header.len() {
        let read = timeout(IDLE_TIMEOUT, stream.read(&mut header[filled..]));
        let result = if filled == 0 {
            tokio::select! {
                // Data already sent is read first: its sender is owed a reply.
                biased;
                result = read => result,
                _ = stop.changed() => return Ok(None),
            }
        } else {
            read.await
        };
        match result {
            Ok(Ok(0)) if filled == 0 => return Ok(None),
            Ok(Ok(0)) => return Err(FrameError::Broken),
            Ok(Ok(n)) => filled += n,
            Ok(Err(e)) if filled == 0 && e.kind() == io::ErrorKind::BrokenPipe => return Ok(None),
            Ok(Err(_)) | Err(_) => return Err(FrameError::Broken),
        }
    }
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > MAX_MESSAGE_LEN {
        return Err(FrameError::BadLength(len));
    }
    // Memory grows with the bytes that actually arrive (doubling, capped at `len`), so a
    // lying length prefix costs at most READ_CHUNK. Reads go straight into the spare
    // capacity: no zero-filling, and `take` keeps them inside this frame.
    let mut body = Vec::with_capacity(len.min(READ_CHUNK));
    while body.len() < len {
        if body.len() == body.capacity() {
            let target = (body.len() * 2).clamp(READ_CHUNK, len);
            body.reserve_exact(target - body.len());
        }
        let room = (body.capacity() - body.len()).min(len - body.len());
        match timeout(IDLE_TIMEOUT, (&mut *stream).take(room as u64).read_buf(&mut body)).await {
            Ok(Ok(n)) if n > 0 => {}
            _ => return Err(FrameError::Broken),
        }
    }
    Ok(Some(body))
}

async fn decode(body: Vec<u8>) -> Result<Request, String> {
    if body.len() <= INLINE_PARSE_MAX {
        return decode_request(&body);
    }
    tokio::task::spawn_blocking(move || decode_request(&body))
        .await
        .unwrap_or_else(|_| Err("the instance failed to parse the message".into()))
}

async fn dispatch(shared: &Shared, request: Request) -> Reply {
    if shared.requests.is_closed() {
        return Reply::Error { message: SHUTTING_DOWN.into() };
    }
    if matches!(request, Request::Ping) {
        return Reply::Ack { accepted: 0 };
    }
    let (tx, rx) = oneshot::channel();
    if shared.requests.send((request, Responder::new(tx))).await.is_err() {
        return Reply::Error { message: SHUTTING_DOWN.into() };
    }
    match timeout(HANDLER_TIMEOUT, rx).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(_)) => Reply::Error { message: "the instance dropped the request without handling it".into() },
        Err(_) => Reply::Error { message: "the instance did not handle the request in time".into() },
    }
}

/// After the accept loop stops: lets connections finish the exchange they are in (their
/// requests are refused, the application no longer listens), then cuts off stragglers.
async fn wind_down(mut connections: JoinSet<()>) {
    let drained = timeout(SHUTDOWN_GRACE, async { while connections.join_next().await.is_some() {} }).await;
    if drained.is_err() {
        connections.shutdown().await;
    }
}

async fn write_reply<S: AsyncWrite + Unpin>(stream: &mut S, reply: &Reply) -> io::Result<()> {
    let frame = reply.encode_frame();
    match timeout(WRITE_TIMEOUT, async {
        stream.write_all(&frame).await?;
        stream.flush().await
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "reply write timed out")),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncWriteExt, duplex};

    use super::*;
    use crate::protocol::MAX_REPLY_LEN;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    fn frame(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn frames_are_read_exactly_even_when_they_arrive_together_or_in_pieces() {
        runtime().block_on(async {
            let (mut client, mut server) = duplex(64 * 1024);
            let (_stop_tx, mut stop) = watch::channel(());
            let big: Vec<u8> = (0..5 * READ_CHUNK + 12_345).map(|i| (i % 251) as u8).collect();
            let mut wire = frame(b"first");
            wire.extend(frame(&big));
            wire.extend(frame(b"third"));
            let writer = tokio::spawn(async move {
                // Odd-sized pieces so frame boundaries fall inside writes.
                for piece in wire.chunks(7_777) {
                    client.write_all(piece).await.unwrap();
                }
                client
            });
            assert_eq!(read_frame(&mut server, &mut stop).await.ok().flatten().unwrap(), b"first");
            assert_eq!(read_frame(&mut server, &mut stop).await.ok().flatten().unwrap(), big);
            assert_eq!(read_frame(&mut server, &mut stop).await.ok().flatten().unwrap(), b"third");
            drop(writer.await.unwrap());
            assert!(matches!(read_frame(&mut server, &mut stop).await, Ok(None)));
        });
    }

    #[test]
    fn bad_lengths_and_truncation_are_reported() {
        runtime().block_on(async {
            let (_stop_tx, mut stop) = watch::channel(());
            for (wire, expect_len) in
                [(0u32.to_le_bytes().to_vec(), Some(0)), ((MAX_MESSAGE_LEN as u32 + 1).to_le_bytes().to_vec(), None)]
            {
                let (mut client, mut server) = duplex(1024);
                client.write_all(&wire).await.unwrap();
                match read_frame(&mut server, &mut stop).await {
                    Err(FrameError::BadLength(len)) => {
                        assert_eq!(len, expect_len.unwrap_or(MAX_MESSAGE_LEN + 1));
                    }
                    _ => panic!("bad length not reported"),
                }
            }
            // A length prefix far larger than what arrives: the client vanishes mid-body.
            let (mut client, mut server) = duplex(1024);
            client.write_all(&(MAX_MESSAGE_LEN as u32).to_le_bytes()).await.unwrap();
            client.write_all(b"{\"v\":1").await.unwrap();
            drop(client);
            assert!(matches!(read_frame(&mut server, &mut stop).await, Err(FrameError::Broken)));
            // Half a header.
            let (mut client, mut server) = duplex(1024);
            client.write_all(&[9, 0]).await.unwrap();
            drop(client);
            assert!(matches!(read_frame(&mut server, &mut stop).await, Err(FrameError::Broken)));
        });
    }

    #[test]
    fn stopping_closes_idle_connections_but_finishes_started_frames() {
        runtime().block_on(async {
            // Idle: returns at once when stopped.
            let (_client, mut server) = duplex(1024);
            let (stop_tx, mut stop) = watch::channel(());
            drop(stop_tx);
            assert!(matches!(read_frame(&mut server, &mut stop).await, Ok(None)));

            // A request already sent is still read so it can be answered.
            let (mut client, mut server) = duplex(1024);
            client.write_all(&frame(b"{}")).await.unwrap();
            assert_eq!(read_frame(&mut server, &mut stop).await.ok().flatten().unwrap(), b"{}");

            // A frame in progress is finished.
            let (mut client, mut server) = duplex(1024);
            client.write_all(&[4, 0]).await.unwrap();
            let rest = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                client.write_all(&[0, 0, b'a', b'b', b'c', b'd']).await.unwrap();
                client
            });
            assert_eq!(read_frame(&mut server, &mut stop).await.ok().flatten().unwrap(), b"abcd");
            drop(rest.await.unwrap());
        });
    }

    /// Runs a fake instance that reads one request and answers with `answer` (raw bytes), then
    /// keeps the connection open for `hold` before closing it. Returns the client's result.
    fn against_fake_instance(answer: Vec<u8>, hold: Duration) -> Result<Ack, ClientError> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        #[cfg(windows)]
        let (endpoint, accept) = {
            use crate::sys::windows::{SecurityDescriptor, current_user};
            let name = format!(r"\\.\pipe\lighter-ipc-fake-{}-{}", std::process::id(), crate::rand::uuid_v4());
            let endpoint = Endpoint::named_pipe(name).unwrap();
            let descriptor = SecurityDescriptor::for_user(current_user().unwrap()).unwrap();
            let pipe = rt.block_on(async { windows::create(endpoint.as_os_str(), &descriptor, true) }).unwrap();
            (endpoint, async move {
                pipe.connect().await.unwrap();
                pipe
            })
        };
        #[cfg(unix)]
        let (endpoint, accept, _dir) = {
            let dir = tempfile::Builder::new().prefix("li-fake").tempdir().unwrap();
            let endpoint = Endpoint::unix_socket(dir.path().join("ipc.sock")).unwrap();
            let listener = rt.block_on(async { tokio::net::UnixListener::bind(endpoint.path()) }).unwrap();
            (endpoint, async move { listener.accept().await.unwrap().0 }, dir)
        };
        let instance = rt.spawn(async move {
            let mut stream = accept.await;
            let (_stop_tx, mut stop) = watch::channel(());
            assert!(read_frame(&mut stream, &mut stop).await.ok().flatten().is_some());
            stream.write_all(&answer).await.unwrap();
            stream.flush().await.unwrap();
            tokio::time::sleep(hold).await;
        });
        let options = ClientOptions { io_timeout: Duration::from_millis(300), ..ClientOptions::default() };
        let result = Connection::connect(&endpoint, &options).and_then(|mut c| c.request(&Request::Ping));
        rt.block_on(instance).unwrap();
        result
    }

    #[test]
    fn the_client_survives_a_broken_or_hostile_instance() {
        let short = Duration::from_millis(50);
        let protocol = |answer: Vec<u8>, expected: &str| match against_fake_instance(answer, short) {
            Err(ClientError::Protocol(Phase::Reply, why)) => assert!(why.contains(expected), "{why}"),
            other => panic!("expected a protocol error containing {expected:?}, got {other:?}"),
        };
        protocol(0u32.to_le_bytes().to_vec(), "reply length 0");
        protocol(((MAX_REPLY_LEN + 1) as u32).to_le_bytes().to_vec(), "outside");
        protocol(u32::MAX.to_le_bytes().to_vec(), "outside");
        protocol(frame(b"not json!!"), "not valid JSON");
        protocol(frame(br#"{"v":1,"type":"ack","accepted":-1}"#), "non-negative");
        protocol(frame(br#"{"v":2,"type":"ack","accepted":1}"#), "version 2");
        protocol(Vec::new(), "without replying");
        let mut cut = 100u32.to_le_bytes().to_vec();
        cut.extend_from_slice(b"{\"v\":1,");
        protocol(cut, "cut off");
        protocol(frame(&vec![b'['; MAX_REPLY_LEN]), "nesting too deep");
        // As many distinct keys as fit: duplicate detection must stay cheap.
        let mut keys = b"{".to_vec();
        let mut i = 0;
        while keys.len() < MAX_REPLY_LEN - 16 {
            keys.extend_from_slice(format!("\"k{i}\":0,").as_bytes());
            i += 1;
        }
        keys.extend_from_slice(b"\"z\":0}");
        let start = std::time::Instant::now();
        protocol(frame(&keys), "no protocol version");
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());

        // A reply that starts and then stalls times out instead of hanging the caller.
        let mut stalled = 100u32.to_le_bytes().to_vec();
        stalled.extend_from_slice(b"{");
        let result = against_fake_instance(stalled, Duration::from_millis(1500));
        assert!(matches!(result, Err(ClientError::Timeout(Phase::Reply))), "{result:?}");
    }
}
