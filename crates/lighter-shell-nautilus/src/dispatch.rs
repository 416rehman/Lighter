//! Handing a selection over: to the running instance over the per-user socket when there is
//! one, otherwise through a list file and one `lighter --from-list` process. Never one process
//! per file, and never a command line that grows with the selection. The same rules as the
//! Explorer handler, so both file managers behave alike.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use lighter_ipc::list_file::{self, ListFileError};
use lighter_ipc::{ClientOptions, Connection, Endpoint, MAX_PATHS_PER_MESSAGE, Mode, Request, Source};
use lighter_shell_ext::protocol::{INLINE_LIMIT_BYTES, inline_message_len};

use crate::launch;

/// Where a selection can go, captured on Nautilus's main thread so the worker thread never
/// reads the process environment.
#[derive(Debug, Clone)]
pub(crate) struct Route {
    /// The instance's endpoint; `None` when it cannot be determined (no user identity).
    pub endpoint: Option<Endpoint>,
    /// Directory for list files (`$TMPDIR`, else `/tmp`).
    pub temp_dir: PathBuf,
    /// The extension's own file, to find the CLI of the same installation.
    pub module: Option<PathBuf>,
    /// `$PATH`, the CLI fallback.
    pub path_var: Option<OsString>,
}

/// How the selection was handed over.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The running instance acknowledged it.
    Instance,
    /// Sent completely to an instance whose reply never arrived (too slow, or it broke off). It
    /// may still act on it, so starting a batch process as well could process the files twice.
    Unconfirmed,
    /// No instance took it; a `lighter --from-list` process was started.
    Batch,
}

/// Why nothing will process the selection.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The list file could not be written.
    List(ListFileError),
    /// No `lighter` executable next to the extension or on `PATH`.
    NoCli,
    /// `lighter` exists but could not be started.
    Spawn { program: PathBuf, error: io::Error },
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::List(ListFileError::Io { source, .. }) => {
                write!(f, "Couldn’t save the selection for Lighter: {}.", os_message(source))
            }
            Failure::List(error) => write!(f, "Couldn’t save the selection for Lighter: {error}."),
            Failure::NoCli => f.write_str("The lighter command is missing. Reinstall Lighter, then try again."),
            Failure::Spawn { program, error } => {
                write!(f, "Couldn’t run {}: {}.", program.display(), os_message(error))
            }
        }
    }
}

/// An OS error as a sentence fragment: "No space left on device", without "(os error 28)".
fn os_message(error: &io::Error) -> String {
    let text = error.to_string();
    match text.rfind(" (os error ") {
        Some(cut) if error.raw_os_error().is_some() => text[..cut].to_owned(),
        _ => text,
    }
}

/// At most 200 ms to reach the instance. After that a stalled read or write gives up
/// after 2 s; this runs on a worker thread, so Nautilus never waits for it.
const OPTIONS: ClientOptions = ClientOptions {
    connect_timeout: std::time::Duration::from_millis(200),
    io_timeout: std::time::Duration::from_secs(2),
};

enum Delivery {
    Accepted,
    Unconfirmed,
    Unavailable,
}

/// Hands `paths` (absolute, non-empty) to Lighter in `mode`.
pub(crate) fn hand_over(
    mode: Mode,
    action: Option<&str>,
    paths: &[PathBuf],
    route: &Route,
) -> Result<Outcome, Failure> {
    // A six-figure selection goes as an `open_list` pointing at a list file, which keeps the
    // socket write short; the instance reads the file like a batch process would.
    let inline = paths.len() <= MAX_PATHS_PER_MESSAGE && inline_message_len(paths) <= INLINE_LIMIT_BYTES;
    let mut list = None;
    let action_owned = action.map(str::to_owned);
    let request = if inline {
        Request::Open { mode: Some(mode), source: Source::Shell, action: action_owned, paths: paths.to_vec() }
    } else {
        let written = write_list(&route.temp_dir, paths)?;
        list = Some(written.clone());
        Request::OpenList { mode: Some(mode), source: Source::Shell, action: action_owned, list: written }
    };
    match route.endpoint.as_ref().map_or(Delivery::Unavailable, |endpoint| deliver(endpoint, &request)) {
        Delivery::Accepted => return Ok(Outcome::Instance),
        Delivery::Unconfirmed => return Ok(Outcome::Unconfirmed),
        Delivery::Unavailable => {}
    }
    // An undelivered `open_list` was never read, so the batch process takes over its file.
    let list = match list {
        Some(list) => list,
        None => write_list(&route.temp_dir, paths)?,
    };
    launch_batch(mode, action, &list, route).inspect_err(|_| {
        let _ = list_file::remove_batch_file(&list);
    })?;
    Ok(Outcome::Batch)
}

fn deliver(endpoint: &Endpoint, request: &Request) -> Delivery {
    match Connection::connect(endpoint, &OPTIONS).and_then(|mut connection| connection.request(request)) {
        Ok(_) => Delivery::Accepted,
        // The whole request reached the instance and only the reply is missing (slow, or it
        // broke off while answering): it may be working on the selection, so starting a batch
        // as well could process every file twice.
        Err(error) if error.may_have_been_delivered() => Delivery::Unconfirmed,
        // Everything else means no live instance has the selection: none running or shutting
        // down, refused, busy past the connect budget, or a foreign socket. The batch process
        // reports whatever it cannot do through its own notification.
        Err(_) => Delivery::Unavailable,
    }
}

/// Writes the list and returns its absolute path. A relative `$TMPDIR` names a directory
/// relative to Nautilus's working directory, while the batch process starts in `/`.
fn write_list(dir: &Path, paths: &[PathBuf]) -> Result<PathBuf, Failure> {
    if dir.is_absolute() {
        return list_file::write_in(dir, paths).map_err(Failure::List);
    }
    let dir = std::fs::canonicalize(dir)
        .map_err(|source| Failure::List(ListFileError::Io { path: dir.to_owned(), source }))?;
    list_file::write_in(&dir, paths).map_err(Failure::List)
}

fn launch_batch(mode: Mode, action: Option<&str>, list: &Path, route: &Route) -> Result<(), Failure> {
    let program = launch::find_cli(route.module.as_deref(), route.path_var.as_deref()).ok_or(Failure::NoCli)?;
    launch::spawn_detached(&program, &launch::arguments(list, mode, action))
        .map_err(|error| Failure::Spawn { program, error })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    use lighter_ipc::IpcServer;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Fixture { dir: tempfile::tempdir().expect("temp dir") }
        }

        fn endpoint(&self) -> Endpoint {
            let run = self.dir.path().join("run");
            std::fs::create_dir_all(&run).expect("mkdir");
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).expect("chmod");
            Endpoint::unix_socket(run.join("ipc.sock")).expect("endpoint")
        }

        fn lists(&self) -> PathBuf {
            let lists = self.dir.path().join("lists");
            std::fs::create_dir_all(&lists).expect("mkdir");
            lists
        }

        /// A `lighter` stub on PATH that copies its arguments and the list it was given.
        fn cli(&self) -> PathBuf {
            let bin = self.dir.path().join("bin");
            std::fs::create_dir_all(&bin).expect("mkdir");
            let report = self.dir.path().join("cli-report");
            let script = format!(
                "#!/bin/sh\n{{ printf '%s\\n' \"$@\"; echo ---; cat \"$2\"; echo END; }} > '{0}.tmp'\nmv '{0}.tmp' '{0}'\n",
                report.display()
            );
            std::fs::write(bin.join("lighter"), script).expect("write stub");
            std::fs::set_permissions(bin.join("lighter"), std::fs::Permissions::from_mode(0o755)).expect("chmod");
            bin
        }

        fn route(&self, endpoint: Option<Endpoint>, path_var: Option<PathBuf>) -> Route {
            Route { endpoint, temp_dir: self.lists(), module: None, path_var: path_var.map(Into::into) }
        }

        fn cli_report(&self) -> String {
            let report = self.dir.path().join("cli-report");
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(text) = std::fs::read_to_string(&report)
                    && text.ends_with("END\n")
                {
                    return text;
                }
                assert!(Instant::now() < deadline, "the CLI stub did not run");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn list_files(&self) -> Vec<PathBuf> {
            std::fs::read_dir(self.lists()).expect("read lists").map(|e| e.expect("entry").path()).collect()
        }
    }

    fn selection() -> Vec<PathBuf> {
        vec!["/home/ana/Pictures/a b.png".into(), "/home/ana/Documents".into(), "/tmp/日本.pdf".into()]
    }

    #[test]
    fn running_instance_receives_one_open_request() {
        let fixture = Fixture::new();
        let endpoint = fixture.endpoint();
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let mut server = runtime
            .block_on(async { IpcServer::try_bind_at(endpoint.clone()) })
            .expect("bind")
            .expect("endpoint is free");
        let route = fixture.route(Some(endpoint), None);
        let paths = selection();
        let sent = paths.clone();
        let client = std::thread::spawn(move || hand_over(Mode::Aggressive, None, &sent, &route));
        let (request, responder) = runtime.block_on(server.recv()).expect("request");
        responder.ack(3);
        assert_eq!(client.join().expect("client thread").expect("hand over"), Outcome::Instance);
        assert_eq!(request, Request::Open { mode: Some(Mode::Aggressive), source: Source::Shell, action: None, paths });
        assert!(fixture.list_files().is_empty(), "no list file for an inline request");
    }

    #[test]
    fn without_an_instance_one_batch_process_gets_the_list() {
        let fixture = Fixture::new();
        let bin = fixture.cli();
        // The endpoint exists as a path but nothing listens on it.
        let route = fixture.route(Some(fixture.endpoint()), Some(bin));
        assert_eq!(hand_over(Mode::Slab, None, &selection(), &route).expect("hand over"), Outcome::Batch);

        let report = fixture.cli_report();
        let (args, rest) = report.split_once("---\n").expect("separator");
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(args.len(), 4, "{args:?}");
        assert_eq!((args[0], args[2], args[3]), ("--from-list", "--mode", "slab"));
        let list = PathBuf::from(args[1]);
        assert!(list_file::is_batch_file(&list), "{}", list.display());
        assert_eq!(list.parent(), Some(fixture.lists().as_path()));
        let listed: Vec<&str> = rest.trim_end_matches("END\n").lines().collect();
        assert_eq!(listed, ["/home/ana/Pictures/a b.png", "/home/ana/Documents", "/tmp/日本.pdf"]);
        assert_eq!(list_file::read(&list).expect("read list").paths, selection());
    }

    #[test]
    fn a_relative_temp_dir_still_gives_the_batch_an_absolute_list() {
        let fixture = Fixture::new();
        let bin = fixture.cli();
        // `$TMPDIR` as a path relative to this process's working directory (`..` at `/` stays
        // at `/`, so climbing once per component always reaches the root).
        let cwd = std::env::current_dir().expect("working directory");
        let mut relative: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
        relative.push(fixture.lists().strip_prefix("/").expect("absolute temp dir"));
        assert!(relative.is_relative());
        let mut route = fixture.route(None, Some(bin));
        route.temp_dir = relative;

        assert_eq!(hand_over(Mode::Instant, None, &selection(), &route).expect("hand over"), Outcome::Batch);
        let report = fixture.cli_report();
        let list = PathBuf::from(report.lines().nth(1).expect("list argument"));
        assert!(list.is_absolute(), "the batch process runs in / and got {}", list.display());
        assert_eq!(list.parent(), Some(fixture.lists().as_path()));
        assert!(report.contains("/tmp/日本.pdf\n"), "the batch process could not read its list: {report}");
    }

    #[test]
    fn a_refusing_instance_falls_back_to_a_batch_process() {
        let fixture = Fixture::new();
        let endpoint = fixture.endpoint();
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let mut server = runtime
            .block_on(async { IpcServer::try_bind_at(endpoint.clone()) })
            .expect("bind")
            .expect("endpoint is free");
        let route = fixture.route(Some(endpoint), Some(fixture.cli()));
        let client = std::thread::spawn(move || hand_over(Mode::Instant, None, &selection(), &route));
        let (_, responder) = runtime.block_on(server.recv()).expect("request");
        responder.error("busy elsewhere");
        assert_eq!(client.join().expect("client thread").expect("hand over"), Outcome::Batch);
        assert!(fixture.cli_report().starts_with("--from-list\n"));
    }

    #[test]
    fn an_instance_that_hangs_up_after_reading_is_not_doubled_by_a_batch() {
        use std::io::Read;
        use std::os::unix::net::UnixListener;

        let fixture = Fixture::new();
        let endpoint = fixture.endpoint();
        // Reads the whole frame (u32 LE length + JSON), then closes without replying, like an
        // instance that crashes while handling the request.
        let listener = UnixListener::bind(endpoint.path()).expect("bind");
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut length = [0; 4];
            stream.read_exact(&mut length).expect("length");
            let mut body = vec![0; u32::from_le_bytes(length) as usize];
            stream.read_exact(&mut body).expect("body");
            body
        });
        let route = fixture.route(Some(endpoint), Some(fixture.cli()));
        assert_eq!(hand_over(Mode::Instant, None, &selection(), &route).expect("hand over"), Outcome::Unconfirmed);
        assert!(String::from_utf8(peer.join().expect("peer")).expect("json").contains("\"type\":\"open\""));
        assert!(!fixture.dir.path().join("cli-report").exists(), "a batch process was started as well");
        assert!(fixture.list_files().is_empty(), "{:?}", fixture.list_files());
    }

    #[test]
    fn missing_cli_is_reported_and_leaves_no_list_behind() {
        let fixture = Fixture::new();
        let empty = fixture.dir.path().join("empty-bin");
        std::fs::create_dir_all(&empty).expect("mkdir");
        let route = fixture.route(None, Some(empty));
        let failure = hand_over(Mode::Instant, None, &selection(), &route).expect_err("no CLI");
        assert!(matches!(failure, Failure::NoCli), "{failure:?}");
        assert_eq!(failure.to_string(), "The lighter command is missing. Reinstall Lighter, then try again.");
        assert!(fixture.list_files().is_empty(), "list file left behind: {:?}", fixture.list_files());
    }

    #[test]
    fn unwritable_list_directory_is_reported() {
        let fixture = Fixture::new();
        let mut route = fixture.route(None, Some(fixture.cli()));
        route.temp_dir = fixture.dir.path().join("does-not-exist");
        let failure = hand_over(Mode::Instant, None, &selection(), &route).expect_err("no list dir");
        assert!(matches!(failure, Failure::List(_)), "{failure:?}");
        assert_eq!(failure.to_string(), "Couldn’t save the selection for Lighter: No such file or directory.");
    }

    #[test]
    fn spawn_errors_read_as_sentences() {
        let failure =
            Failure::Spawn { program: "/usr/bin/lighter".into(), error: io::Error::from_raw_os_error(libc::EACCES) };
        assert_eq!(failure.to_string(), "Couldn’t run /usr/bin/lighter: Permission denied.");
    }

    #[test]
    fn huge_selections_go_through_a_list_file() {
        let fixture = Fixture::new();
        let endpoint = fixture.endpoint();
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let mut server = runtime
            .block_on(async { IpcServer::try_bind_at(endpoint.clone()) })
            .expect("bind")
            .expect("endpoint is free");
        // 70,000 paths of about 250 bytes: over the 16 MiB inline limit.
        let long = "x".repeat(240);
        let paths: Vec<PathBuf> = (0..70_000).map(|i| PathBuf::from(format!("/data/{long}/{i:06}.png"))).collect();
        assert!(inline_message_len(&paths) > INLINE_LIMIT_BYTES);
        let route = fixture.route(Some(endpoint), None);
        let sent = paths.clone();
        let client = std::thread::spawn(move || hand_over(Mode::Instant, None, &sent, &route));
        let (request, responder) = runtime.block_on(server.recv()).expect("request");
        responder.ack(paths.len() as u64);
        assert_eq!(client.join().expect("client thread").expect("hand over"), Outcome::Instance);
        let Request::OpenList { mode, source, action, list } = request else { panic!("expected open_list") };
        assert_eq!((mode, source, action), (Some(Mode::Instant), Source::Shell, None));
        assert_eq!(list_file::read(&list).expect("read list").paths, paths);
    }
}
