//! One app per user: requests over the real endpoints reach the window, a second launch hands
//! its files over, and a running batch keeps the shared endpoint until it finishes.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lighter_ipc::{Ack, ClientError, ClientOptions, Connection, Endpoint, IpcServer, Mode, Request, Source, list_file};
use lighter_ui::app::Remote;
use lighter_ui::instance::{self, Claimed, DefaultMode, Endpoints, Instance, Launch};

static COUNTER: AtomicU32 = AtomicU32::new(0);
const WAIT: Duration = Duration::from_secs(10);

/// A test's own endpoints; on Unix their socket directory goes away with them.
struct TestEndpoints {
    endpoints: Endpoints,
    #[cfg(unix)]
    dir: PathBuf,
}

impl std::ops::Deref for TestEndpoints {
    type Target = Endpoints;

    fn deref(&self) -> &Endpoints {
        &self.endpoints
    }
}

impl Drop for TestEndpoints {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn endpoints(name: &str) -> TestEndpoints {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    #[cfg(windows)]
    let shared = Endpoint::named_pipe(format!(r"\\.\pipe\lighter-ui-test-{name}-{}-{n}", std::process::id())).unwrap();
    #[cfg(unix)]
    let dir = std::env::temp_dir().join(format!("lu-{name}-{}-{n}", std::process::id()));
    #[cfg(unix)]
    let shared = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        Endpoint::unix_socket(dir.join("ipc.sock")).unwrap()
    };
    TestEndpoints {
        endpoints: Endpoints::for_shared(shared).unwrap(),
        #[cfg(unix)]
        dir,
    }
}

fn slab_default() -> DefaultMode {
    Arc::new(|| Some(Mode::Slab))
}

fn request(endpoint: &Endpoint, request: &Request) -> Result<Ack, ClientError> {
    Connection::connect(endpoint, &ClientOptions::default()).and_then(|mut c| c.request(request))
}

/// An absolute path (requests carry absolute paths; the sender resolves relative ones).
fn p(name: &str) -> PathBuf {
    std::env::temp_dir().join("lighter-ui-ipc").join(name)
}

fn ps(names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(|n| p(n)).collect()
}

fn open(mode: Option<Mode>, names: &[&str]) -> Request {
    Request::Open { mode, source: Source::Shell, action: None, paths: ps(names) }
}

fn instance(launch: &Launch, eps: &Endpoints, mode: DefaultMode) -> Instance {
    match instance::claim(launch, eps.clone(), mode) {
        Claimed::Instance(i) => i,
        Claimed::Forwarded => panic!("no other app runs on this endpoint"),
    }
}

/// Retries until the shared endpoint answers (the app binds it on its thread).
fn request_when_up(endpoint: &Endpoint, req: &Request) -> Result<Ack, ClientError> {
    let deadline = Instant::now() + WAIT;
    loop {
        match request(endpoint, req) {
            Err(e) if e.is_no_instance() && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            other => return other,
        }
    }
}

#[test]
fn requests_reach_the_window_and_a_second_launch_hands_over() {
    let eps = endpoints("serve");
    let app = instance(&Launch::Focus, &eps, slab_default());
    assert!(app.is_serving());

    // Before the window connects, requests wait.
    assert_eq!(request(&eps.app, &Request::Focus).unwrap().accepted, 0);
    let (tx, rx) = mpsc::channel();
    app.connector().connect(move |r| tx.send(r).is_ok());
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Remote::Focus);

    // The shared endpoint: Slab opens here, a request without a mode follows [shell] mode.
    assert_eq!(request_when_up(&eps.shared, &open(Some(Mode::Slab), &["a", "b"])).unwrap().accepted, 2);
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Remote::Open(ps(&["a", "b"])));
    assert_eq!(request(&eps.shared, &open(None, &["c"])).unwrap().accepted, 1);
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Remote::Open(ps(&["c"])));
    assert_eq!(request(&eps.shared, &Request::Focus).unwrap().accepted, 0);
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Remote::Focus);
    assert_eq!(request(&eps.shared, &Request::Ping).unwrap().accepted, 0);

    // Instant and Aggressive run as their own batch.
    for mode in [Mode::Instant, Mode::Aggressive] {
        match request(&eps.shared, &open(Some(mode), &["d"])) {
            Err(ClientError::Rejected(m)) => assert!(m.contains("window"), "{m}"),
            other => panic!("{mode:?}: {other:?}"),
        }
    }
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());

    // A list file is read and, being a batch file, removed.
    let dir = std::env::temp_dir().join(format!("lighter-ui-list-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let list = list_file::write_in(&dir, ps(&["e", "f", "g"])).unwrap();
    let req = Request::OpenList { mode: Some(Mode::Slab), source: Source::Cli, action: None, list: list.clone() };
    assert_eq!(request(&eps.shared, &req).unwrap().accepted, 3);
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Remote::Open(ps(&["e", "f", "g"])));
    assert!(!list.exists());
    let _ = std::fs::remove_dir_all(&dir);

    // A second app hands its files to this one and exits.
    let second = instance::claim(&Launch::Open(ps(&["h"])), eps.clone(), slab_default());
    assert!(matches!(second, Claimed::Forwarded));
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Remote::Open(ps(&["h"])));
    assert!(matches!(instance::claim(&Launch::Focus, eps.clone(), slab_default()), Claimed::Forwarded));
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Remote::Focus);

    // Closed: later senders find no instance and do the work themselves.
    app.shutdown();
    assert!(request(&eps.shared, &Request::Focus).unwrap_err().is_no_instance());
    assert!(request(&eps.app, &Request::Focus).unwrap_err().is_no_instance());
}

#[test]
fn a_click_without_a_mode_follows_the_shell_setting() {
    let eps = endpoints("mode");
    let app = instance(&Launch::Focus, &eps, Arc::new(|| Some(Mode::Instant)));
    let (tx, rx) = mpsc::channel();
    app.connector().connect(move |r| tx.send(r).is_ok());
    match request_when_up(&eps.shared, &open(None, &["a"])) {
        Err(ClientError::Rejected(_)) => {}
        other => panic!("{other:?}"),
    }
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    app.shutdown();
}

#[test]
fn a_running_batch_keeps_the_shared_endpoint_until_it_finishes() {
    let eps = endpoints("batch");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut batch = {
        let _entered = rt.enter();
        IpcServer::try_bind_at(eps.shared.clone()).unwrap().expect("the endpoint is free")
    };
    let answered = rt.spawn(async move {
        let (req, responder) = batch.recv().await.expect("a request");
        responder.ack(99);
        batch.shutdown().await;
        req
    });

    let app = instance(&Launch::Focus, &eps, slab_default());
    let (tx, rx) = mpsc::channel();
    app.connector().connect(move |r| tx.send(r).is_ok());
    // Answered by the app's loop, which first tried the shared endpoint and found it held.
    assert_eq!(request(&eps.app, &Request::Focus).unwrap().accepted, 0);
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Remote::Focus);

    // The batch answers on the shared endpoint; the app never sends there.
    assert_eq!(request(&eps.shared, &Request::Focus).unwrap().accepted, 99);
    assert_eq!(rt.block_on(answered).unwrap(), Request::Focus);
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());

    // Once the batch is gone the app takes the endpoint over (it retries every 2 s).
    let deadline = Instant::now() + WAIT;
    let ack = loop {
        match request(&eps.shared, &Request::Focus) {
            Ok(ack) => break ack,
            Err(e) if e.is_no_instance() && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(ack.accepted, 0);
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), Remote::Focus);
    app.shutdown();
}

#[test]
fn the_app_endpoint_sits_beside_the_shared_one() {
    let eps = endpoints("names");
    let shared = eps.shared.as_os_str().to_string_lossy().into_owned();
    let app = eps.app.as_os_str().to_string_lossy().into_owned();
    #[cfg(windows)]
    assert_eq!(app, format!("{shared}-app"));
    #[cfg(unix)]
    assert_eq!(app, shared.replace("ipc.sock", "ipc-app.sock"));
}
