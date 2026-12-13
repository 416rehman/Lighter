//! Serves the real web mirror on a real engine, for a browser to drive.
//!
//! `LIGHTER_MIRROR_SERVE=<seconds>` keeps a server on 127.0.0.1 (port `LIGHTER_MIRROR_PORT`, or a
//! free one) for that long, prints `LIGHTER_MIRROR_URL=<url>` and then shuts down cleanly.
//! `LIGHTER_MIRROR_TOKEN` requires a token. Without
//! `LIGHTER_MIRROR_SERVE` it does nothing, so `cargo test` passes straight through.

mod common;

use std::io::Write as _;
use std::time::Duration;

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let Some(seconds) = std::env::var("LIGHTER_MIRROR_SERVE").ok().and_then(|s| s.parse::<u64>().ok()) else {
        println!("mirror: set LIGHTER_MIRROR_SERVE=<seconds> to serve the web mirror for a browser");
        return;
    };
    let port: u16 = std::env::var("LIGHTER_MIRROR_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(0);
    let token = std::env::var("LIGHTER_MIRROR_TOKEN").ok().filter(|t| !t.is_empty());
    let root = tempfile::Builder::new().prefix("lighter-mirror").tempdir().expect("temp dir");
    let mut options = lighter_server::ServeOptions::new(common::engine(root.path()));
    options.bind = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    options.auth_token = token;
    options.temp_dir = Some(root.path().join("tmp"));
    let server = lighter_server::Server::bind(options).await.expect("bind");
    println!("LIGHTER_MIRROR_URL={}", server.url());
    let _ = std::io::stdout().flush();
    server.run(tokio::time::sleep(Duration::from_secs(seconds))).await.expect("serve");
    println!("mirror: stopped");
}
