//! A real engine (in-process JSON, XML and SVG codecs) behind a real server on a free loopback
//! port, with every file under one temporary folder (`TMP`/`TEMP` decide where).

#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lighter_core::config::GlobalDefaults;
use lighter_core::paths::Paths;
use lighter_core::scheduler::PoolSizes;
use lighter_core::session::{Engine, EngineOptions};
use lighter_server::{Limits, ServeOptions, Server};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub struct TestServer {
    pub addr: SocketAddr,
    pub base: String,
    pub http: reqwest::Client,
    /// Parent of the server's upload folder.
    pub temp: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<Result<(), lighter_server::ServeError>>>,
    root: tempfile::TempDir,
}

pub fn engine(root: &Path) -> Engine {
    codec_misc::link();
    codec_images::link();
    Engine::new(EngineOptions {
        paths: Some(Paths::rooted(root.join("home"))),
        load_plugins: false,
        global: Some(GlobalDefaults::new()),
        pools: Some(PoolSizes { compute_threads: 2, io_threads: 2 }),
        ..EngineOptions::default()
    })
    .expect("engine starts")
}

impl TestServer {
    pub async fn start() -> TestServer {
        Self::start_with(|_| {}).await
    }

    pub async fn start_with(configure: impl FnOnce(&mut ServeOptions)) -> TestServer {
        let root = tempfile::Builder::new().prefix("lighter-server-test").tempdir().expect("temp dir");
        let temp = root.path().join("tmp");
        std::fs::create_dir_all(&temp).unwrap();
        let mut options = ServeOptions::new(engine(root.path()));
        options.bind = "127.0.0.1:0".parse().unwrap();
        options.temp_dir = Some(temp.clone());
        options.limits = Limits { session_ttl: Duration::from_secs(600), ..Limits::default() };
        configure(&mut options);
        let server = Server::bind(options).await.expect("server binds");
        let addr = server.local_addr();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(async move {
            let _ = stopped.await;
        }));
        TestServer {
            addr,
            base: format!("http://{addr}"),
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            temp,
            stop: Some(stop),
            task: Some(task),
            root,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Stops the server and waits for it to finish cleaning up.
    pub async fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            tokio::time::timeout(Duration::from_secs(20), task)
                .await
                .expect("server stops in time")
                .expect("server task")
                .expect("server ran cleanly");
        }
    }

    /// The server's own upload folder (`lighter-serve-*`).
    pub fn upload_root(&self) -> Option<PathBuf> {
        std::fs::read_dir(&self.temp)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("lighter-serve-")))
    }

    /// Session folders currently in the upload folder.
    /// Undo journals the engine wrote (the server deletes those of its sessions).
    pub fn journals(&self) -> usize {
        std::fs::read_dir(self.root.path().join("home").join("data").join("journal")).map_or(0, |d| d.count())
    }

    pub fn session_dirs(&self) -> Vec<PathBuf> {
        let Some(root) = self.upload_root() else { return Vec::new() };
        std::fs::read_dir(root).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()
    }

    pub async fn get(&self, path: &str) -> reqwest::Response {
        self.http.get(self.url(path)).send().await.unwrap()
    }

    pub async fn json(&self, path: &str) -> Value {
        let res = self.get(path).await;
        assert!(res.status().is_success(), "GET {path}: {}", res.status());
        res.json().await.unwrap()
    }

    pub async fn upload(&self, path: &str, form: reqwest::multipart::Form) -> reqwest::Response {
        self.http.post(self.url(path)).multipart(form).send().await.unwrap()
    }

    /// Creates a session and returns its id.
    pub async fn session(&self, form: reqwest::multipart::Form) -> String {
        let res = self.upload("/api/v1/sessions", form).await;
        assert_eq!(res.status(), 201, "{}", res.text().await.unwrap_or_default());
        let v: Value = res.json().await.unwrap();
        v["id"].as_str().unwrap().to_owned()
    }

    /// Polls the summary until every file is finished.
    pub async fn wait_done(&self, id: &str) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let s = self.json(&format!("/api/v1/sessions/{id}")).await;
            // Settled: a zip is offered, or nothing could be compressed.
            let settled = s.get("archive").is_some() || s["errors"] == s["count"];
            if s["done"] == s["count"] && settled {
                return s;
            }
            assert!(tokio::time::Instant::now() < deadline, "session {id} did not finish: {s}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for TestServer {
    /// Stops the server and waits for its cleanup, so the temporary folder can go with it.
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            tokio::task::block_in_place(|| {
                let _ = tokio::runtime::Handle::current().block_on(tokio::time::timeout(Duration::from_secs(20), task));
            });
        }
    }
}

pub fn part(name: &str, bytes: Vec<u8>) -> reqwest::multipart::Part {
    reqwest::multipart::Part::bytes(bytes).file_name(name.to_owned())
}

pub fn json_part(v: &Value) -> reqwest::multipart::Part {
    reqwest::multipart::Part::bytes(serde_json::to_vec(v).unwrap())
        .file_name("part.json")
        .mime_str("application/json")
        .unwrap()
}

/// Pretty-printed JSON that minifies to about a third of its size.
pub fn pretty_json(seed: u32) -> Vec<u8> {
    let items: Vec<Value> = (0..40)
        .map(|i| serde_json::json!({ "id": i + seed, "name": format!("item {i}"), "tags": ["a", "b", "c"], "ok": i % 2 == 0 }))
        .collect();
    serde_json::to_string_pretty(&serde_json::json!({ "seed": seed, "items": items })).unwrap().into_bytes()
}

/// What the JSON codec produces: the same document without insignificant whitespace.
pub fn minified(bytes: &[u8]) -> Vec<u8> {
    let start = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
    let v: Value = serde_json::from_slice(&bytes[start..]).unwrap();
    serde_json::to_vec(&v).unwrap()
}

/// An SVG with whitespace and comments the SVG codec removes; it also gets an RGBA preview.
pub fn svg(color: &str) -> Vec<u8> {
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- a test drawing -->\n");
    s.push_str("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"640\" height=\"400\" viewBox=\"0 0 640 400\">\n");
    s.push_str(&format!("    <rect x=\"0\" y=\"0\" width=\"640\" height=\"400\" fill=\"{color}\"/>\n"));
    for i in 0..24 {
        s.push_str(&format!(
            "    <circle cx=\"{}.000\" cy=\"{}.000\" r=\"{}.000\" fill=\"#ffffff\" fill-opacity=\"0.250\"/>\n",
            30 + i * 25,
            140 + (i * 37) % 120,
            10 + i % 7 * 3
        ));
    }
    s.push_str("</svg>\n");
    s.into_bytes()
}

/// Bytes no codec recognises.
pub fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9u32;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        })
        .collect()
}

/// Waits until `cond` holds, for up to `secs` seconds.
pub async fn eventually(secs: u64, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cond()
}

/// An RGB gradient as an uncompressed 24-bit BMP, which the native worker's engine shrinks and
/// scores.
pub fn bmp(w: u32, h: u32) -> Vec<u8> {
    let stride = (w * 3).div_ceil(4) * 4;
    let size = 54 + stride * h;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(stride * h).to_le_bytes());
    out.extend_from_slice(&[0; 16]);
    for y in (0..h).rev() {
        let row = out.len();
        for x in 0..w {
            out.extend_from_slice(&[((x + y) % 256) as u8, (y * 255 / h.max(1)) as u8, (x * 255 / w.max(1)) as u8]);
        }
        out.resize(row + stride as usize, 0);
    }
    out
}
