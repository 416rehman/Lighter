//! End-to-end tests: real server, real client, real OS endpoints (unique per test).
#![cfg(feature = "server")]

use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::{Duration, Instant};

use lighter_ipc::{
    Ack, Claim, ClientError, ClientOptions, Connection, Endpoint, IpcServer, MAX_MESSAGE_LEN, Mode, Phase, Request,
    Responder, ServerError, Source, list_file,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

struct TestEndpoint {
    endpoint: Endpoint,
    #[cfg(unix)]
    _dir: tempfile::TempDir,
}

fn test_endpoint(tag: &str) -> TestEndpoint {
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!(r"\\.\pipe\lighter-ipc-it-{tag}-{}-{nanos}-{n}", std::process::id());
        TestEndpoint { endpoint: Endpoint::named_pipe(name).unwrap() }
    }
    #[cfg(unix)]
    {
        // Short prefix: socket paths are limited to ~104 bytes.
        let dir = tempfile::Builder::new().prefix(&format!("li-{tag}")).tempdir().unwrap();
        TestEndpoint { endpoint: Endpoint::unix_socket(dir.path().join("ipc.sock")).unwrap(), _dir: dir }
    }
}

/// `rest` under a root that makes it absolute on this platform.
fn abs(rest: &str) -> PathBuf {
    PathBuf::from(if cfg!(windows) { format!(r"C:\{rest}") } else { format!("/{rest}") })
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap()
}

/// Binds a server on `rt` and runs `app` for every request on a runtime task. Returns the
/// server's request log.
fn serve<F>(rt: &tokio::runtime::Runtime, endpoint: &Endpoint, app: F) -> std_mpsc::Receiver<Request>
where
    F: Fn(&Request, Responder) + Send + 'static,
{
    let (log_tx, log_rx) = std_mpsc::channel();
    let mut server = rt.block_on(async { IpcServer::try_bind_at(endpoint.clone()) }).unwrap().expect("endpoint free");
    rt.spawn(async move {
        while let Some((request, responder)) = server.recv().await {
            app(&request, responder);
            let _ = log_tx.send(request);
        }
    });
    log_rx
}

fn ack_by_count(request: &Request, responder: Responder) {
    match request {
        Request::Open { paths, .. } => responder.ack(paths.len() as u64),
        Request::OpenList { .. } => responder.ack(7),
        Request::Focus | Request::Ping => responder.ack(0),
    }
}

fn send(endpoint: &Endpoint, request: &Request) -> Result<Ack, ClientError> {
    Connection::connect(endpoint, &ClientOptions::default())?.request(request)
}

#[test]
fn every_request_kind_round_trips() {
    let rt = runtime();
    let t = test_endpoint("kinds");
    let log = serve(&rt, &t.endpoint, ack_by_count);
    let requests = [
        Request::Open {
            mode: Some(Mode::Instant),
            source: Source::Shell,
            action: None,
            paths: vec![abs("Zoë/日本.png"), abs("tmp/😀 x.jpg")],
        },
        Request::Open { mode: None, source: Source::Cli, action: None, paths: vec![abs("a")] },
        Request::Open {
            mode: Some(Mode::Instant),
            source: Source::Shell,
            action: Some("gif".into()),
            paths: vec![abs("clip.mp4")],
        },
        Request::OpenList { mode: Some(Mode::Slab), source: Source::Uri, action: None, list: abs("list.list") },
        Request::Focus,
    ];
    let expected = [2, 1, 1, 7, 0];
    for (request, accepted) in requests.iter().zip(expected) {
        assert_eq!(send(&t.endpoint, request).unwrap(), Ack { accepted });
        assert_eq!(&log.recv_timeout(Duration::from_secs(5)).unwrap(), request);
    }
    // Ping is answered by the IPC layer and never reaches the application.
    assert_eq!(send(&t.endpoint, &Request::Ping).unwrap(), Ack { accepted: 0 });
    assert!(log.recv_timeout(Duration::from_millis(200)).is_err());

    // Several requests on one connection are answered in order.
    let mut connection = Connection::connect(&t.endpoint, &ClientOptions::default()).unwrap();
    for request in &requests {
        connection.request(request).unwrap();
    }
}

#[test]
fn twenty_thousand_long_paths_in_one_message() {
    let rt = runtime();
    let t = test_endpoint("bulk");
    let log = serve(&rt, &t.endpoint, ack_by_count);
    let root = if cfg!(windows) { "C:\\" } else { "/" };
    let paths: Vec<PathBuf> = (0..20_000)
        .map(|i| {
            let mut s = format!("{root}Users{0}Zoë{0}Pictures{0}batch-{i:05}{0}", std::path::MAIN_SEPARATOR);
            while s.chars().count() < 196 {
                s.push_str("ü文");
            }
            s.truncate(s.char_indices().nth(196).map_or(s.len(), |(at, _)| at));
            s.push_str(".png");
            assert_eq!(s.chars().count(), 200);
            PathBuf::from(s)
        })
        .collect();
    let total_chars: usize = paths.iter().map(|p| p.to_str().unwrap().chars().count() + 1).sum();
    assert!(total_chars > 32_767 * 100);
    let request = Request::Open { mode: Some(Mode::Aggressive), source: Source::Shell, action: None, paths };
    let start = Instant::now();
    assert_eq!(send(&t.endpoint, &request).unwrap(), Ack { accepted: 20_000 });
    let elapsed = start.elapsed();
    assert_eq!(log.recv_timeout(Duration::from_secs(5)).unwrap(), request);
    eprintln!("20,000 x 200-char paths ({total_chars} chars) delivered and acknowledged in {elapsed:?}");
}

#[test]
fn concurrent_clients_are_all_served() {
    let rt = runtime();
    let t = test_endpoint("many");
    let log = serve(&rt, &t.endpoint, ack_by_count);
    let clients: Vec<_> = (0..32)
        .map(|c| {
            let endpoint = t.endpoint.clone();
            thread::spawn(move || {
                for r in 0..8 {
                    let paths: Vec<PathBuf> = (0..=r).map(|i| abs(&format!("c{c}/r{r}/{i}"))).collect();
                    let request = Request::Open { mode: None, source: Source::Cli, action: None, paths };
                    let options = ClientOptions { connect_timeout: Duration::from_secs(5), ..ClientOptions::default() };
                    let ack = Connection::connect(&endpoint, &options).unwrap().request(&request).unwrap();
                    assert_eq!(ack.accepted, r as u64 + 1);
                }
            })
        })
        .collect();
    for client in clients {
        client.join().unwrap();
    }
    let mut distinct = std::collections::HashSet::new();
    for _ in 0..32 * 8 {
        match log.recv_timeout(Duration::from_secs(5)).unwrap() {
            Request::Open { paths, .. } => assert!(distinct.insert(paths[0].clone())),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(distinct.len(), 256);
}

#[test]
fn only_one_server_per_endpoint() {
    let rt = runtime();
    let t = test_endpoint("single");
    let _guard = rt.enter();
    let first = IpcServer::try_bind_at(t.endpoint.clone()).unwrap().expect("first bind wins");
    assert!(IpcServer::try_bind_at(t.endpoint.clone()).unwrap().is_none());
    assert!(IpcServer::try_bind_at(t.endpoint.clone()).unwrap().is_none());
    drop(first);
    // The pipe/listener closes when the runtime cancels the accept task.
    let deadline = Instant::now() + Duration::from_secs(5);
    let second = loop {
        if let Some(server) = IpcServer::try_bind_at(t.endpoint.clone()).unwrap() {
            break server;
        }
        assert!(Instant::now() < deadline, "endpoint was not released after drop");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(second.endpoint(), &t.endpoint);
}

#[test]
fn claim_or_forward_picks_one_instance_and_forwards_the_rest() {
    let rt = runtime();
    let t = test_endpoint("claim");
    let _guard = rt.enter();
    let open = |name: &str| Request::Open { mode: None, source: Source::Cli, action: None, paths: vec![abs(name)] };
    let options = ClientOptions::default();
    let Claim::Instance(mut instance) = IpcServer::claim_or_forward(&t.endpoint, &open("first"), &options).unwrap()
    else {
        panic!("the first caller becomes the instance");
    };
    let app = rt.spawn(async move {
        let (request, responder) = instance.recv().await.unwrap();
        responder.ack(1);
        (request, instance)
    });
    let second = rt.block_on(async {
        let endpoint = t.endpoint.clone();
        tokio::task::spawn_blocking(move || IpcServer::claim_or_forward(&endpoint, &open("second"), &options))
            .await
            .unwrap()
    });
    assert!(matches!(second, Ok(Claim::Forwarded(Ack { accepted: 1 }))), "{second:?}");
    let (request, instance) = rt.block_on(app).unwrap();
    assert_eq!(request, open("second"));
    drop(instance);
}

#[test]
fn try_bind_needs_a_runtime() {
    let t = test_endpoint("nort");
    assert!(matches!(IpcServer::try_bind_at(t.endpoint.clone()), Err(ServerError::NoRuntime)));
}

trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Duplex for T {}

async fn raw_connect(endpoint: &Endpoint) -> Box<dyn Duplex> {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match ClientOptions::new().open(endpoint.as_os_str()) {
                Ok(client) => return Box::new(client),
                Err(_) if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(e) => panic!("raw connect failed: {e}"),
            }
        }
    }
    #[cfg(unix)]
    {
        Box::new(tokio::net::UnixStream::connect(endpoint.path()).await.unwrap())
    }
}

/// Reads one reply frame; `None` on EOF.
async fn read_reply(stream: &mut Box<dyn Duplex>) -> Option<serde_json::Value> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await.ok()?;
    let mut body = vec![0u8; u32::from_le_bytes(header) as usize];
    stream.read_exact(&mut body).await.ok()?;
    Some(serde_json::from_slice(&body).unwrap())
}

async fn write_frame(stream: &mut Box<dyn Duplex>, body: &[u8]) {
    stream.write_all(&(body.len() as u32).to_le_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
}

async fn assert_eof(stream: &mut Box<dyn Duplex>) {
    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte)).await.expect("server closed");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
}

#[test]
fn malformed_and_oversize_frames_are_rejected_without_killing_the_server() {
    let rt = runtime();
    let t = test_endpoint("hostile");
    let _log = serve(&rt, &t.endpoint, ack_by_count);
    rt.block_on(async {
        // Bad JSON: error reply, connection stays usable.
        let mut s = raw_connect(&t.endpoint).await;
        for body in [
            &b"{not json"[..],
            b"\xff\xfe\x00garbage",
            br#"{"v":1,"type":"selfdestruct"}"#,
            br#"{"v":9,"type":"ping"}"#,
            br#"{"v":1,"type":"open","paths":[]}"#,
            br#"{"v":1,"type":"open","paths":["relative/to/someone-else.png"]}"#,
            br#"["v",1]"#,
        ] {
            write_frame(&mut s, body).await;
            let reply = read_reply(&mut s).await.expect("error reply");
            assert_eq!(reply["type"], "error", "{reply}");
            assert!(!reply["message"].as_str().unwrap().is_empty());
        }
        write_frame(&mut s, br#"{"v":1,"type":"ping","unknown_field":[1,{"x":2}]}"#).await;
        assert_eq!(read_reply(&mut s).await.unwrap()["type"], "ack");
        drop(s);

        // Oversize length: error reply, then the server hangs up (it cannot resync).
        let mut s = raw_connect(&t.endpoint).await;
        s.write_all(&((MAX_MESSAGE_LEN as u32) + 1).to_le_bytes()).await.unwrap();
        let reply = read_reply(&mut s).await.expect("error reply");
        assert!(reply["message"].as_str().unwrap().contains("exceeds"), "{reply}");
        assert_eof(&mut s).await;

        // Zero length: same.
        let mut s = raw_connect(&t.endpoint).await;
        s.write_all(&0u32.to_le_bytes()).await.unwrap();
        assert!(read_reply(&mut s).await.unwrap()["message"].as_str().unwrap().contains("empty"));
        assert_eof(&mut s).await;

        // Truncated frame and a lying length prefix: the client vanishes mid-body.
        let mut s = raw_connect(&t.endpoint).await;
        s.write_all(&100u32.to_le_bytes()).await.unwrap();
        s.write_all(b"{\"v\":1,").await.unwrap();
        drop(s);
        let mut s = raw_connect(&t.endpoint).await;
        s.write_all(&(MAX_MESSAGE_LEN as u32).to_le_bytes()).await.unwrap();
        drop(s);
        // Half a header.
        let mut s = raw_connect(&t.endpoint).await;
        s.write_all(&[1, 0]).await.unwrap();
        drop(s);
    });
    // The server is still healthy for regular clients.
    let request = Request::Open { mode: None, source: Source::Cli, action: None, paths: vec![abs("still/alive")] };
    assert_eq!(send(&t.endpoint, &request).unwrap(), Ack { accepted: 1 });
}

#[test]
fn reply_timeout_and_unanswered_requests() {
    let rt = runtime();
    let t = test_endpoint("slow");
    let (hold_tx, hold_rx) = std_mpsc::channel::<Responder>();
    let hold_tx = std::sync::Mutex::new(hold_tx);
    let _log = serve(&rt, &t.endpoint, move |request, responder| match request {
        // The application sits on the request without answering.
        Request::Focus => hold_tx.lock().unwrap().send(responder).unwrap(),
        Request::Open { .. } => responder.error("disk is read-only"),
        Request::OpenList { .. } => drop(responder),
        Request::Ping => unreachable!(),
    });

    let options = ClientOptions { io_timeout: Duration::from_millis(300), ..ClientOptions::default() };
    let start = Instant::now();
    let mut connection = Connection::connect(&t.endpoint, &options).unwrap();
    let result = connection.request(&Request::Focus);
    assert!(matches!(result, Err(ClientError::Timeout(Phase::Reply))), "{result:?}");
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    // A late reply would desynchronize the stream, so the connection refuses more requests.
    let refused = connection.request(&Request::Ping);
    assert!(matches!(refused, Err(ClientError::Protocol(Phase::Send, _))), "{refused:?}");
    assert!(!refused.unwrap_err().may_have_been_delivered(), "nothing was sent on the broken connection");
    // Answering after the client gave up is harmless.
    hold_rx.recv_timeout(Duration::from_secs(5)).unwrap().ack(0);

    let open = Request::Open { mode: None, source: Source::Cli, action: None, paths: vec![abs("x")] };
    match send(&t.endpoint, &open) {
        Err(ClientError::Rejected(message)) => assert_eq!(message, "disk is read-only"),
        other => panic!("{other:?}"),
    }
    let list = Request::OpenList { mode: None, source: Source::Cli, action: None, list: abs("x.list") };
    match send(&t.endpoint, &list) {
        Err(e @ ClientError::Rejected(_)) => {
            assert!(e.to_string().contains("without handling"), "{e}");
            // The application saw it: not a "no instance" case, the sender must not redo it.
            assert!(!e.is_no_instance());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn relative_paths_arrive_absolute() {
    let rt = runtime();
    let t = test_endpoint("relative");
    let log = serve(&rt, &t.endpoint, ack_by_count);
    let request = Request::Open {
        mode: None,
        source: Source::Cli,
        action: None,
        paths: vec![PathBuf::from("photos").join("a.png")],
    };
    assert_eq!(send(&t.endpoint, &request).unwrap(), Ack { accepted: 1 });
    let cwd = std::env::current_dir().unwrap();
    let expected =
        Request::Open { mode: None, source: Source::Cli, action: None, paths: vec![cwd.join("photos").join("a.png")] };
    assert_eq!(log.recv_timeout(Duration::from_secs(5)).unwrap(), expected);
}

#[test]
fn requests_pending_when_the_instance_stops_are_refused_not_lost() {
    let rt = runtime();
    let t = test_endpoint("stopping");
    let server = rt.block_on(async { IpcServer::try_bind_at(t.endpoint.clone()) }).unwrap().unwrap();
    // The application never reads: the request waits in the queue when the server goes away.
    let options = ClientOptions { io_timeout: Duration::from_secs(5), ..ClientOptions::default() };
    let mut connection = Connection::connect(&t.endpoint, &options).unwrap();
    let sender = thread::spawn(move || {
        connection.request(&Request::Open {
            mode: None,
            source: Source::Shell,
            action: None,
            paths: vec![abs("late.png")],
        })
    });
    thread::sleep(Duration::from_millis(300));
    drop(server);
    let result = sender.join().unwrap();
    // Not a timeout or a dropped connection: an answer that tells the sender to do it itself.
    assert!(matches!(&result, Err(e) if e.is_no_instance()), "{result:?}");
}

#[test]
fn shutdown_releases_the_endpoint_before_returning() {
    let rt = runtime();
    let t = test_endpoint("shutdown");
    let server = rt.block_on(async { IpcServer::try_bind_at(t.endpoint.clone()) }).unwrap().unwrap();
    // An idle client must not hold the shutdown up.
    let mut idle = Connection::connect(&t.endpoint, &ClientOptions::default()).unwrap();
    let start = Instant::now();
    rt.block_on(server.shutdown());
    assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
    let after = send(&t.endpoint, &Request::Ping);
    assert!(matches!(after, Err(ClientError::NoInstance)), "{after:?}");
    // The instance hung up on the connection opened before the shutdown: nothing was taken.
    let late = idle.request(&Request::Ping);
    assert!(matches!(late, Err(ClientError::NoInstance)), "{late:?}");
    // No retry loop: the name or socket is free now.
    let again = rt.block_on(async { IpcServer::try_bind_at(t.endpoint.clone()) }).unwrap();
    assert!(again.is_some(), "endpoint still held after shutdown");
}

#[test]
fn claim_or_forward_takes_over_from_a_stopping_instance() {
    let rt = runtime();
    let t = test_endpoint("takeover");
    let old = rt.block_on(async { IpcServer::try_bind_at(t.endpoint.clone()) }).unwrap().unwrap();
    let handle = rt.handle().clone();
    let endpoint = t.endpoint.clone();
    let newcomer = thread::spawn(move || {
        let _guard = handle.enter();
        let request = Request::Open { mode: None, source: Source::Shell, action: None, paths: vec![abs("new.png")] };
        let options = ClientOptions { io_timeout: Duration::from_secs(5), ..ClientOptions::default() };
        IpcServer::claim_or_forward(&endpoint, &request, &options)
    });
    // The old instance stops while the newcomer's request waits in its queue.
    thread::sleep(Duration::from_millis(300));
    drop(old);
    match newcomer.join().unwrap() {
        Ok(Claim::Instance(server)) => assert_eq!(server.endpoint(), &t.endpoint),
        other => panic!("the newcomer should have become the instance: {other:?}"),
    }
}

#[test]
fn missing_instance_is_reported_quickly() {
    let t = test_endpoint("absent");
    let start = Instant::now();
    assert!(matches!(send(&t.endpoint, &Request::Ping), Err(ClientError::NoInstance)));
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn shell_handoff_through_a_list_file() {
    let rt = runtime();
    let t = test_endpoint("list");
    let (paths_tx, paths_rx) = std_mpsc::channel();
    let paths_tx = std::sync::Mutex::new(paths_tx);
    let _log = serve(&rt, &t.endpoint, move |request, responder| match request {
        Request::OpenList { list, .. } => match list_file::read(list) {
            Ok(contents) => {
                assert!(list_file::remove_batch_file(list).unwrap());
                responder.ack(contents.paths.len() as u64);
                paths_tx.lock().unwrap().send(contents.paths).unwrap();
            }
            Err(e) => responder.error(e.to_string()),
        },
        _ => responder.error("unexpected"),
    });
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<PathBuf> = (0..12_000).map(|i| abs(&format!("home/zoë/Bilder/Größe {i} — ファイル.jpg"))).collect();
    let list = list_file::write_in(dir.path(), &paths).unwrap();
    let request =
        Request::OpenList { mode: Some(Mode::Instant), source: Source::Shell, action: None, list: list.clone() };
    assert_eq!(send(&t.endpoint, &request).unwrap(), Ack { accepted: 12_000 });
    assert_eq!(paths_rx.recv_timeout(Duration::from_secs(5)).unwrap(), paths);
    assert!(!list.exists());
}

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn socket_and_directory_are_private_and_cleaned_up() {
        let rt = runtime();
        let base = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::unix_socket(base.path().join("rt").join("ipc.sock")).unwrap();
        let _guard = rt.enter();
        let server = IpcServer::try_bind_at(endpoint.clone()).unwrap().unwrap();
        let dir_mode = fs::metadata(base.path().join("rt")).unwrap().mode() & 0o777;
        let sock_mode = fs::symlink_metadata(endpoint.path()).unwrap().mode() & 0o777;
        assert_eq!((dir_mode, sock_mode), (0o700, 0o600));
        drop(server);
        assert!(!endpoint.path().exists(), "socket removed on drop");
    }

    #[test]
    fn stale_sockets_are_replaced_but_live_ones_are_not() {
        let rt = runtime();
        let t = test_endpoint("stale");
        // A crashed instance leaves its socket file behind.
        drop(UnixListener::bind(t.endpoint.path()).unwrap());
        assert!(t.endpoint.path().exists());
        let _guard = rt.enter();
        let server = IpcServer::try_bind_at(t.endpoint.clone()).unwrap().expect("stale socket replaced");
        drop(server);

        // A live listener that does not use our lock is detected by the connect test.
        let live = UnixListener::bind(t.endpoint.path()).unwrap();
        assert!(IpcServer::try_bind_at(t.endpoint.clone()).unwrap().is_none());
        assert!(t.endpoint.path().exists(), "a live socket must never be deleted");
        drop(live);
    }

    #[test]
    fn foreign_or_open_directories_are_refused() {
        let rt = runtime();
        let base = tempfile::tempdir().unwrap();
        let open = base.path().join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
        let endpoint = Endpoint::unix_socket(open.join("ipc.sock")).unwrap();
        // The client refuses a directory others can write to.
        assert!(matches!(send(&endpoint, &Request::Ping), Err(ClientError::Denied(_))));
        // The server owns it, so it tightens it to 0700 and proceeds.
        let _guard = rt.enter();
        let _server = IpcServer::try_bind_at(endpoint.clone()).unwrap().unwrap();
        assert_eq!(fs::metadata(&open).unwrap().mode() & 0o777, 0o700);

        // Directories owned by another user (root's /) are refused outright.
        if fs::metadata("/").unwrap().uid() != lighter_ipc_euid() {
            let foreign = Endpoint::unix_socket("/ipc.sock").unwrap();
            assert!(matches!(IpcServer::try_bind_at(foreign.clone()), Err(ServerError::Insecure(_))));
            assert!(matches!(send(&foreign, &Request::Ping), Err(ClientError::Denied(_))));
        }
    }

    fn lighter_ipc_euid() -> u32 {
        let dir = tempfile::tempdir().unwrap();
        fs::metadata(dir.path()).unwrap().uid()
    }

    #[test]
    fn send_stalls_time_out() {
        let t = test_endpoint("stall");
        let listener = UnixListener::bind(t.endpoint.path()).unwrap();
        let accepted = thread::spawn(move || listener.accept().map(|(stream, _)| stream));
        let options = ClientOptions { io_timeout: Duration::from_millis(300), ..ClientOptions::default() };
        let mut connection = Connection::connect(&t.endpoint, &options).unwrap();
        let _held = accepted.join().unwrap().unwrap();
        let paths: Vec<PathBuf> = (0..100_000).map(|i| PathBuf::from(format!("/never/read/{i:0>150}"))).collect();
        let start = Instant::now();
        let result = connection.request(&Request::Open { mode: None, source: Source::Cli, action: None, paths });
        assert!(matches!(result, Err(ClientError::Timeout(Phase::Send))), "{result:?}");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn connect_times_out_when_the_backlog_is_full() {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn listen(fd: i32, backlog: i32) -> i32;
        }
        let t = test_endpoint("backlog");
        let listener = UnixListener::bind(t.endpoint.path()).unwrap();
        // SAFETY: re-listening on a valid listening socket only changes its backlog.
        assert_eq!(unsafe { listen(listener.as_raw_fd(), 0) }, 0);
        // Fill the queue without ever accepting.
        let mut parked = Vec::new();
        for _ in 0..4 {
            let path = t.endpoint.path().to_owned();
            let (tx, rx) = std_mpsc::channel();
            thread::spawn(move || {
                let _ = tx.send(std::os::unix::net::UnixStream::connect(path));
            });
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(stream) => parked.push(stream.unwrap()),
                Err(_) => break,
            }
        }
        let options = ClientOptions { connect_timeout: Duration::from_millis(200), ..ClientOptions::default() };
        let start = Instant::now();
        let result = Connection::connect(&t.endpoint, &options);
        assert!(matches!(result, Err(ClientError::Timeout(Phase::Connect))), "{:?}", result.err());
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(150) && elapsed < Duration::from_secs(2), "{elapsed:?}");
        drop(listener);
    }
}
