//! `lighter serve`: the web mirror and HTTP API on this machine's engine.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use clap::ArgMatches;
use lighter_server::{ServeOptions, Server};

use crate::Exit;
use crate::console::{Stream, Style, stdout_is_terminal};
use crate::engine::Loaded;

/// `8080`, `127.0.0.1:8080`, `[::1]:8080`, `0.0.0.0:80` or `localhost:8080`.
pub async fn parse_bind(text: &str) -> Result<SocketAddr, String> {
    let text = text.trim();
    if let Ok(port) = text.parse::<u16>() {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    if let Ok(addr) = text.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, 8080));
    }
    let with_port = if text.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) {
        text.to_owned()
    } else {
        format!("{text}:8080")
    };
    let mut addrs =
        tokio::net::lookup_host(with_port.as_str()).await.map_err(|e| format!("cannot use --bind {text}: {e}"))?;
    addrs.next().ok_or_else(|| format!("cannot use --bind {text}: the name has no address"))
}

pub async fn run(loaded: Loaded, matches: &ArgMatches) -> Exit {
    let bind_text = matches.get_one::<String>("bind").map_or("127.0.0.1:8080", String::as_str);
    let bind = match parse_bind(bind_text).await {
        Ok(b) => b,
        Err(e) => return crate::fail(e),
    };
    let started = match loaded.start() {
        Ok(s) => s,
        Err(e) => return crate::fail(format!("{e:#}")),
    };
    started.warn(false);
    let engine = started.engine.clone();
    let mut options = ServeOptions::new(engine.clone());
    options.bind = bind;
    options.auth_token = matches.get_one::<String>("auth-token").cloned().filter(|t| !t.is_empty());
    options.allow_unauthenticated_remote = matches.get_flag("allow-unauthenticated-remote");
    let server = match Server::bind(options).await {
        Ok(s) => s,
        Err(e) => return crate::fail(e),
    };
    let style = Style::for_stream(stdout_is_terminal(), Stream::Stdout);
    println!("Lighter is serving {}", style.strong(&server.url()));
    if server.requires_token() {
        println!("{}", style.muted("API requests need the access token; the page asks for it once"));
    }
    println!("{}", style.muted("Press Ctrl+C to stop"));
    let result = server
        .run(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    engine.shutdown();
    match result {
        Ok(()) => Exit::Ok,
        Err(e) => crate::fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bind_forms() {
        assert_eq!(parse_bind("9000").await.unwrap(), "127.0.0.1:9000".parse().unwrap());
        assert_eq!(parse_bind("0.0.0.0:80").await.unwrap(), "0.0.0.0:80".parse().unwrap());
        assert_eq!(parse_bind("[::1]:81").await.unwrap(), "[::1]:81".parse().unwrap());
        assert_eq!(parse_bind("127.0.0.2").await.unwrap(), "127.0.0.2:8080".parse().unwrap());
        assert!(parse_bind("localhost:8081").await.unwrap().ip().is_loopback());
    }
}
