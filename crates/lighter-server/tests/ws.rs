//! The session socket: header, one snapshot, deltas, results or totals, end, auth close codes.

mod common;

use std::time::Duration;

use base64::Engine as _;
use common::{TestServer, json_part, noise, part, pretty_json, svg};
use futures_util::StreamExt;
use reqwest::multipart::Form;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(srv: &TestServer, id: &str, protocols: &str) -> Result<(Socket, Option<String>), WsError> {
    let mut req = format!("ws://{}/api/v1/sessions/{id}", srv.addr).into_client_request().unwrap();
    if !protocols.is_empty() {
        req.headers_mut().insert("sec-websocket-protocol", HeaderValue::from_str(protocols).unwrap());
    }
    let (socket, res) = tokio_tungstenite::connect_async(req).await?;
    let selected = res.headers().get("sec-websocket-protocol").map(|v| v.to_str().unwrap().to_owned());
    Ok((socket, selected))
}

/// Everything the page would learn from one connection, until `end`.
#[derive(Default)]
struct Seen {
    header: Value,
    cells: Vec<u32>,
    binary_frames: usize,
    snapshot_len: usize,
    results: Vec<Value>,
    totals: Vec<Value>,
    ended: bool,
}

async fn follow(socket: &mut Socket) -> Seen {
    let mut seen = Seen::default();
    let first = tokio::time::timeout(Duration::from_secs(10), socket.next()).await.unwrap().unwrap().unwrap();
    seen.header = serde_json::from_str(first.to_text().unwrap()).unwrap();
    let count = seen.header["count"].as_u64().unwrap() as usize;
    seen.cells = vec![0; count];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !seen.ended {
        let msg = tokio::time::timeout_at(deadline, socket.next()).await.expect("end arrives").unwrap().unwrap();
        match msg {
            Message::Binary(b) => {
                assert_eq!(b.len() % 8, 0);
                if seen.binary_frames == 0 {
                    seen.snapshot_len = b.len() / 8;
                }
                seen.binary_frames += 1;
                for u in b.chunks_exact(8) {
                    let i = u32::from_le_bytes(u[..4].try_into().unwrap()) as usize;
                    seen.cells[i] = u32::from_le_bytes(u[4..].try_into().unwrap());
                }
            }
            Message::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                match v["type"].as_str() {
                    Some("results") => seen.results.extend(v["items"].as_array().unwrap().iter().cloned()),
                    Some("totals") => seen.totals.push(v),
                    Some("end") => seen.ended = true,
                    other => panic!("unexpected message {other:?}: {v}"),
                }
            }
            Message::Close(f) => panic!("closed early: {f:?}"),
            _ => {}
        }
    }
    seen
}

const fn state(c: u32) -> u32 {
    c >> 8 & 3
}
const fn value(c: u32) -> u32 {
    c >> 11 & 0xFF
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_small_session_streams_cells_results_and_end() {
    let srv = TestServer::start().await;
    let form = Form::new()
        .part("screen", json_part(&json!({ "width": 1920, "height": 1080 })))
        .part("file", part("a.json", pretty_json(1)))
        .part("file", part("b.svg", svg("#884422")))
        .part("file", part("c.bin", noise(1000)))
        .part("file", part("d.json", pretty_json(2)));
    let id = srv.session(form).await;
    let (mut socket, selected) = connect(&srv, &id, "lighter.v1").await.unwrap();
    assert_eq!(selected.as_deref(), Some("lighter.v1"));
    let seen = follow(&mut socket).await;

    assert_eq!(seen.header["type"], "header");
    assert_eq!(seen.header["v"], 1);
    assert_eq!(seen.header["id"], id.as_str());
    assert_eq!(seen.header["count"], 4);
    let groups = seen.header["groups"].as_array().unwrap();
    assert_eq!(groups.iter().map(|g| g["count"].as_u64().unwrap()).sum::<u64>(), 4);
    assert!(groups.iter().all(|g| g["key"].is_string() && g["name"].is_string()));
    assert_eq!(seen.snapshot_len, 4, "the snapshot restates every cell in one frame");

    // Final cells: JSON and SVG done, the unknown file an error.
    assert_eq!(state(seen.cells[0]), 2);
    assert_eq!(state(seen.cells[1]), 2);
    assert_eq!((state(seen.cells[2]), value(seen.cells[2])), (3, 255));
    assert_eq!(state(seen.cells[3]), 2);
    let misc = groups.iter().find(|g| g["key"] == "misc").unwrap()["index"].as_u64().unwrap() as u32;
    assert_eq!(seen.cells[2] & 0xFF, misc, "unrecognised files show in the misc group");

    // Exact per-file results, matching the summary.
    assert!(seen.totals.is_empty());
    let summary = srv.json(&format!("/api/v1/sessions/{id}")).await;
    let mut results = seen.results.clone();
    results.sort_by_key(|r| r[0].as_u64());
    assert_eq!(results.len(), 3, "{results:?}");
    for r in &results {
        let i = r[0].as_u64().unwrap() as usize;
        assert_eq!(r[1], summary["files"][i]["out"]);
        assert_eq!(r[2], summary["files"][i]["output"]);
        // The score is the fourth item: null for codecs that do not score their output.
        assert_eq!(r.as_array().unwrap().len(), 4, "{r}");
        assert_eq!(r[3], summary["files"][i].get("ssim").cloned().unwrap_or(Value::Null));
    }

    // A reconnect gets the final state at once, then end.
    let (mut again, _) = connect(&srv, &id, "").await.unwrap();
    let seen2 = follow(&mut again).await;
    assert_eq!(
        seen2.cells.iter().map(|&c| c & 0x07FF_FFFF).collect::<Vec<_>>(),
        seen.cells.iter().map(|&c| c & 0x07FF_FFFF).collect::<Vec<_>>()
    );
    assert_eq!(seen2.binary_frames, 1);
    let _ = again.close(None).await;

    // Unknown sessions fail the handshake with 404.
    match connect(&srv, "ffffffffffffffff", "lighter.v1").await {
        Err(WsError::Http(res)) => assert_eq!(res.status(), 404),
        other => panic!("expected 404, got {:?}", other.map(|_| ())),
    }
}

/// Reads an open socket until the next `end`, like `follow` without the header and snapshot.
async fn follow_more(socket: &mut Socket, seen: &mut Seen) {
    seen.ended = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !seen.ended {
        let msg =
            tokio::time::timeout_at(deadline, socket.next()).await.expect("another end arrives").unwrap().unwrap();
        match msg {
            Message::Binary(b) => {
                for u in b.chunks_exact(8) {
                    let i = u32::from_le_bytes(u[..4].try_into().unwrap()) as usize;
                    seen.cells[i] = u32::from_le_bytes(u[4..].try_into().unwrap());
                }
            }
            Message::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                match v["type"].as_str() {
                    Some("results") => seen.results.extend(v["items"].as_array().unwrap().iter().cloned()),
                    Some("totals") => seen.totals.push(v),
                    Some("end") => seen.ended = true,
                    other => panic!("unexpected message {other:?}: {v}"),
                }
            }
            Message::Close(f) => panic!("closed early: {f:?}"),
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rerun_on_an_open_socket_reports_new_results_and_ends_again() {
    let srv = TestServer::start().await;
    // Lossless keeps the byte-order mark, so a re-run under it changes every output size.
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(&pretty_json(4));
    let form = Form::new()
        .part("file", part("a.json", bom.clone()))
        .part("file", part("b.json", bom.clone()))
        .part("file", part("c.json", bom));
    let id = srv.session(form).await;
    let (mut socket, _) = connect(&srv, &id, "lighter.v1").await.unwrap();
    let mut seen = follow(&mut socket).await;
    let before = srv.json(&format!("/api/v1/sessions/{id}")).await;

    // Small files re-run in less than one tick of the socket: Done → Queued → Active → Done
    // arrives in one drain, and the page must still learn the new sizes and a fresh `end`.
    let res = srv
        .http
        .post(srv.url(&format!("/api/v1/sessions/{id}/apply")))
        .json(&json!({ "config": { "all": { "intensity": "lossless" } }, "files": "all" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 202);
    seen.results.clear();
    follow_more(&mut socket, &mut seen).await;

    let after = srv.json(&format!("/api/v1/sessions/{id}")).await;
    for i in 0..3usize {
        assert_eq!(after["files"][i]["out"], before["files"][i]["out"].as_u64().unwrap() + 3, "file {i} kept its BOM");
        let latest = seen.results.iter().rev().find(|r| r[0] == i).unwrap_or_else(|| panic!("no result for {i}"));
        assert_eq!(latest[1], after["files"][i]["out"], "file {i}: {:?}", seen.results);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_session_streams_totals() {
    let srv = TestServer::start().await;
    let mut form = Form::new();
    let mut total = 0u64;
    for i in 0..130u32 {
        let bytes = pretty_json(i);
        total += bytes.len() as u64;
        form = form.part("file", part(&format!("f{i}.json"), bytes));
    }
    let id = srv.session(form).await;
    let (mut socket, _) = connect(&srv, &id, "lighter.v1").await.unwrap();
    let seen = follow(&mut socket).await;
    assert!(seen.results.is_empty(), "no per-file results above 100 files");
    let last = seen.totals.last().expect("totals arrive");
    assert_eq!(last["in"], total);
    assert_eq!(last["in_done"], total);
    assert!(last["out_done"].as_u64().unwrap() < total / 2);
    let g = &last["groups"].as_array().unwrap()[0];
    assert_eq!(g["in"], total);
    assert!(seen.cells.iter().all(|&c| state(c) == 2));
    let summary = srv.json(&format!("/api/v1/sessions/{id}")).await;
    assert_eq!(summary["out"], last["out_done"]);
    assert!(summary.get("files").is_none(), "no file list above 100 files");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sockets_need_the_token_and_close_with_4401() {
    let srv = TestServer::start_with(|o| o.auth_token = Some("tok3n".to_owned())).await;
    let form = Form::new().part("file", part("a.json", pretty_json(1))).part("file", part("b.json", pretty_json(2)));
    let res = srv.http.post(srv.url("/api/v1/sessions")).bearer_auth("tok3n").multipart(form).send().await.unwrap();
    assert_eq!(res.status(), 201);
    let id = res.json::<Value>().await.unwrap()["id"].as_str().unwrap().to_owned();

    for protocols in ["", "lighter.v1", "lighter.v1, lighter.bearer.d3Jvbmc"] {
        let (mut socket, _) = connect(&srv, &id, protocols).await.unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(5), socket.next()).await.unwrap().unwrap().unwrap();
        let Message::Close(Some(frame)) = msg else { panic!("expected a close frame, got {msg:?}") };
        assert_eq!(frame.code, CloseCode::from(4401), "{protocols}");
    }
    // Unknown sessions look the same without a token, so ids cannot be probed.
    let (mut socket, _) = connect(&srv, "ffffffffffffffff", "lighter.v1").await.unwrap();
    let msg = socket.next().await.unwrap().unwrap();
    assert!(matches!(msg, Message::Close(Some(f)) if f.code == CloseCode::from(4401)));

    let bearer = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("tok3n");
    let (mut socket, selected) = connect(&srv, &id, &format!("lighter.v1, lighter.bearer.{bearer}")).await.unwrap();
    assert_eq!(selected.as_deref(), Some("lighter.v1"), "never the bearer entry");
    let seen = follow(&mut socket).await;
    assert_eq!(seen.header["count"], 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_closes_sockets_with_1001() {
    let mut srv = TestServer::start().await;
    let form = Form::new().part("file", part("a.json", pretty_json(1))).part("file", part("b.json", pretty_json(2)));
    let id = srv.session(form).await;
    let (mut socket, _) = connect(&srv, &id, "lighter.v1").await.unwrap();
    let _ = follow(&mut socket).await;
    let reader = tokio::spawn(async move {
        loop {
            match socket.next().await {
                Some(Ok(Message::Close(Some(f)))) => return Some(f.code),
                Some(Ok(_)) => continue,
                _ => return None,
            }
        }
    });
    srv.stop().await;
    let code = tokio::time::timeout(Duration::from_secs(10), reader).await.unwrap().unwrap();
    assert_eq!(code, Some(CloseCode::Away));
}
