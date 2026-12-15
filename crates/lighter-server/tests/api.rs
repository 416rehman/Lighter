//! Every HTTP route against a real engine and real files.

mod common;

use std::io::Read;
use std::time::Duration;

use common::{TestServer, eventually, json_part, minified, noise, part, pretty_json, svg};
use reqwest::multipart::Form;
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_page_is_served_with_its_headers() {
    let srv = TestServer::start().await;

    let res = srv.get("/").await;
    assert_eq!(res.status(), 200);
    let h = res.headers().clone();
    assert_eq!(h["content-type"], "text/html; charset=utf-8");
    assert!(h["content-security-policy"].to_str().unwrap().starts_with("default-src 'self'; connect-src 'self'"));
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["referrer-policy"], "no-referrer");
    assert_eq!(h["cache-control"], "no-cache");
    let etag = h["etag"].to_str().unwrap().to_owned();
    assert!(res.text().await.unwrap().contains("<html"));

    // Revalidation answers 304 until the binary changes.
    let res = srv.http.get(srv.url("/")).header("if-none-match", &etag).send().await.unwrap();
    assert_eq!(res.status(), 304);

    for (path, ty) in [
        ("/app.js", "text/javascript; charset=utf-8"),
        ("/js/session.js", "text/javascript; charset=utf-8"),
        ("/app.css", "text/css; charset=utf-8"),
        ("/shaders/tiles.wgsl", "text/wgsl; charset=utf-8"),
        ("/assets/Inter-Variable.woff2", "font/woff2"),
        ("/assets/JetBrainsMono-Variable.woff2", "font/woff2"),
    ] {
        let res = srv.get(path).await;
        assert_eq!(res.status(), 200, "{path}");
        assert_eq!(res.headers()["content-type"], ty, "{path}");
    }

    // Pre-compressed copies, picked by Accept-Encoding.
    let raw = reqwest::Client::builder().no_proxy().no_gzip().no_brotli().build().unwrap();
    let res = raw.get(srv.url("/app.js")).header("accept-encoding", "gzip, br").send().await.unwrap();
    assert_eq!(res.headers()["content-encoding"], "br");
    assert_eq!(res.headers()["vary"], "Accept-Encoding");
    let res = raw.get(srv.url("/app.js")).header("accept-encoding", "gzip").send().await.unwrap();
    assert_eq!(res.headers()["content-encoding"], "gzip");
    let gz = res.bytes().await.unwrap();
    let mut plain = String::new();
    flate2::read::GzDecoder::new(gz.as_ref()).read_to_string(&mut plain).unwrap();
    let identity = raw.get(srv.url("/app.js")).send().await.unwrap();
    assert!(identity.headers().get("content-encoding").is_none());
    assert_eq!(plain, identity.text().await.unwrap());

    // Not part of the page.
    assert_eq!(srv.get("/README.md").await.status(), 404);
    assert_eq!(srv.get("/test/cells.test.mjs").await.status(), 404);
    let res = srv.http.get(srv.url("/missing")).header("accept", "text/html").send().await.unwrap();
    assert_eq!(res.status(), 404);
    assert!(res.text().await.unwrap().contains("href=\"/\""));
    let res = srv.http.post(srv.url("/")).send().await.unwrap();
    assert_eq!(res.status(), 405);
    let res = srv.get("/api/v1/nothing").await;
    assert_eq!(res.status(), 404);
    assert!(res.json::<Value>().await.unwrap()["error"].is_string());
    let res = srv.http.put(srv.url("/api/v1/schema")).send().await.unwrap();
    assert_eq!(res.status(), 405);
    assert!(res.json::<Value>().await.unwrap()["error"].is_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_schema_lists_every_scope_with_effective_defaults() {
    let srv = TestServer::start().await;
    let s = srv.json("/api/v1/schema").await;
    let p = &s["properties"];
    let all = &p["all"];
    assert_eq!(all["x-lighter-scope"], "all");
    assert!(all["properties"].get("output").is_none(), "output is never offered");
    let intensity = &all["properties"]["intensity"];
    assert_eq!(intensity["type"], "string");
    assert_eq!(intensity["enum"], json!(["lossless", "balanced", "aggressive"]));
    assert_eq!(intensity["default"], "balanced");
    assert_eq!(intensity["x-lighter-labels"][0], "Lossless");
    let max_size = &all["properties"]["max_size"];
    assert_eq!(max_size["x-lighter-kind"], "byte_size");
    assert_eq!(max_size["default"], Value::Null);
    assert!(max_size["type"].as_array().unwrap().contains(&json!("string")));
    assert!(max_size["description"].as_str().unwrap().contains("50%"));
    for (scope, group) in p.as_object().unwrap() {
        for (key, def) in group["properties"].as_object().unwrap() {
            assert!(def["description"].as_str().is_some_and(|s| !s.is_empty()), "{scope}.{key}");
        }
    }

    let images = &p["images"];
    assert_eq!(images["x-lighter-scope"], "group");
    assert!(images["x-lighter-index"].is_u64());
    assert_eq!(images["x-lighter-tint"].as_array().unwrap().len(), 3);
    let misc = &p["misc"];
    assert!(misc["x-lighter-extensions"].as_array().unwrap().contains(&json!("json")));

    let codec = &p["json"];
    assert_eq!(codec["x-lighter-scope"], "codec");
    assert_eq!(codec["x-lighter-group"], "misc");
    assert!(codec["x-lighter-extensions"].as_array().unwrap().contains(&json!("geojson")));
    assert_eq!(srv.get("/api/v1/schema").await.headers()["cache-control"], "no-store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn percent_size_targets_are_accepted_with_bounded_whole_percentages() {
    let srv = TestServer::start().await;
    for (size, expected) in [("60%", 200), ("0%", 422), ("12.5%", 422), ("101%", 422)] {
        let form = Form::new()
            .part("config", json_part(&json!({"all":{"max_size":size}})))
            .part("file", part("data.json", pretty_json(1)));
        let res = srv.upload("/api/v1/compress", form).await;
        assert_eq!(res.status(), expected, "{size}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compress_returns_the_result_with_its_sizes() {
    let srv = TestServer::start().await;
    let input = pretty_json(1);
    let form = Form::new().part("file", part("data.json", input.clone()));
    let res = srv.upload("/api/v1/compress", form).await;
    assert_eq!(res.status(), 200);
    let h = res.headers().clone();
    let body = res.bytes().await.unwrap();
    assert_eq!(body.as_ref(), minified(&input).as_slice());
    assert_eq!(h["content-type"], "application/json");
    assert_eq!(h["content-length"].to_str().unwrap(), body.len().to_string());
    assert_eq!(h["x-lighter-result"], "done");
    assert_eq!(h["x-lighter-original-bytes"].to_str().unwrap(), input.len().to_string());
    assert_eq!(h["x-lighter-compressed-bytes"].to_str().unwrap(), body.len().to_string());
    let pct: u32 = h["x-lighter-savings-pct"].to_str().unwrap().parse().unwrap();
    assert!(pct > 20, "{pct}");
    assert_eq!(h["content-disposition"], "attachment; filename=\"data.json\"; filename*=UTF-8''data.json");
    assert_eq!(h["cache-control"], "no-store");

    // Nothing is left behind once the response is complete.
    assert!(eventually(10, || srv.session_dirs().is_empty()).await, "{:?}", srv.session_dirs());
    assert!(eventually(10, || srv.journals() == 0).await, "journals left: {}", srv.journals());

    // Already minimal: the original comes back unchanged.
    let tight = minified(&pretty_json(2));
    let form = Form::new().part("file", part("tight.json", tight.clone()));
    let res = srv.upload("/api/v1/compress", form).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["x-lighter-result"], "optimal");
    assert_eq!(res.headers()["x-lighter-savings-pct"], "0");
    assert_eq!(res.headers()["x-lighter-compressed-bytes"].to_str().unwrap(), tight.len().to_string());
    assert_eq!(res.bytes().await.unwrap().as_ref(), tight.as_slice());

    // A name with a path and odd characters comes back as a safe download name.
    let form = Form::new().part("file", part("..\\dir/évé <1>.json", pretty_json(3)));
    let res = srv.upload("/api/v1/compress", form).await;
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.headers()["content-disposition"],
        "attachment; filename=\"_v_ <1>.json\"; filename*=UTF-8''%C3%A9v%C3%A9%20%3C1%3E.json"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compress_reports_failures_and_bad_requests() {
    let srv = TestServer::start().await;
    let err = |v: Value| v["error"].as_str().unwrap_or_default().to_owned();

    let res = srv.upload("/api/v1/compress", Form::new().part("file", part("blob.bin", noise(4096)))).await;
    assert_eq!(res.status(), 415);
    assert!(err(res.json().await.unwrap()).contains("not a format Lighter compresses"));

    // Looks like JSON for its first kilobytes, then breaks: identified, then fails.
    let res = srv.upload("/api/v1/compress", Form::new().part("file", part("bad.json", broken_json()))).await;
    assert_eq!(res.status(), 422);
    assert!(!err(res.json().await.unwrap()).is_empty());

    let cases: Vec<(Form, u16, &str)> = vec![
        (
            Form::new().part("config", json_part(&json!({ "nope": {} }))).part("file", part("a.json", pretty_json(1))),
            422,
            "unknown scope",
        ),
        (
            Form::new()
                .part("config", json_part(&json!({ "all": { "output": "overwrite" } })))
                .part("file", part("a.json", pretty_json(1))),
            422,
            "output",
        ),
        (
            Form::new()
                .part("config", json_part(&json!({ "all": { "intensity": "max" } })))
                .part("file", part("a.json", pretty_json(1))),
            422,
            "intensity",
        ),
        (
            Form::new()
                .part("config", json_part(&json!({ "all": { "colour": 1 } })))
                .part("file", part("a.json", pretty_json(1))),
            422,
            "not a setting",
        ),
        (
            Form::new()
                .part("overrides", json_part(&json!({ "1": { "intensity": "lossless" } })))
                .part("file", part("a.json", pretty_json(1))),
            422,
            "overrides.1",
        ),
        (
            Form::new().part("file", part("a.json", pretty_json(1))).part("config", json_part(&json!({}))),
            400,
            "before the files",
        ),
        (
            Form::new().part("file", part("a.json", pretty_json(1))).part("file", part("b.json", pretty_json(2))),
            400,
            "/sessions",
        ),
        (Form::new().part("config", json_part(&json!({}))), 400, "no file"),
        (Form::new().part("mystery", part("x", vec![1])), 400, "Unexpected part"),
        (
            Form::new()
                .part("config", part("c.json", b"{not json".to_vec()))
                .part("file", part("a.json", pretty_json(1))),
            400,
            "not valid JSON",
        ),
    ];
    for (form, status, needle) in cases {
        let res = srv.upload("/api/v1/compress", form).await;
        assert_eq!(res.status(), status, "{needle}");
        let message = err(res.json().await.unwrap());
        assert!(message.contains(needle), "{needle}: {message}");
    }
    let res = srv.http.post(srv.url("/api/v1/compress")).body("plain").send().await.unwrap();
    assert_eq!(res.status(), 400);
    assert!(res.json::<Value>().await.unwrap()["error"].is_string());
    assert!(eventually(10, || srv.session_dirs().is_empty()).await, "{:?}", srv.session_dirs());
}

fn broken_json() -> Vec<u8> {
    let mut s = String::from("[\n");
    for i in 0..2000 {
        s.push_str(&format!("  {i},\n"));
    }
    s.push_str("  @oops\n]\n");
    s.into_bytes()
}

fn mixed_session() -> (Form, Vec<(&'static str, Vec<u8>)>) {
    let files: Vec<(&'static str, Vec<u8>)> = vec![
        ("first.json", pretty_json(1)),
        ("drawing.svg", svg("#336699")),
        ("broken.json", broken_json()),
        ("noise.bin", noise(2048)),
        ("first.json", pretty_json(5)),
        ("tight.json", minified(&pretty_json(6))),
    ];
    let mut form = Form::new()
        .part("config", json_part(&json!({ "all": { "intensity": "balanced" } })))
        .part("screen", json_part(&json!({ "width": 2560, "height": 1440 })));
    for (name, bytes) in &files {
        form = form.part("file", part(name, bytes.clone()));
    }
    (form, files)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_runs_and_offers_every_result() {
    let srv = TestServer::start().await;
    let (form, files) = mixed_session();
    let id = srv.session(form).await;
    let s = srv.wait_done(&id).await;

    assert_eq!(s["id"], id.as_str());
    assert_eq!(s["count"], 6);
    assert_eq!(s["done"], 6);
    assert_eq!(s["errors"], 2, "{s}");
    let total_in: u64 = files.iter().map(|(_, b)| b.len() as u64).sum();
    assert_eq!(s["in"], total_in);
    assert_eq!(s["in_done"], total_in);
    assert!(s["out"].as_u64().unwrap() < total_in);
    assert_eq!(s["archive"], format!("/api/v1/sessions/{id}/archive"));
    let group_count: u64 = s["groups"].as_array().unwrap().iter().map(|g| g["count"].as_u64().unwrap()).sum();
    assert_eq!(group_count, 6);

    let entries = s["files"].as_array().unwrap();
    assert_eq!(entries.len(), 6);
    for (i, e) in entries.iter().enumerate() {
        assert_eq!(e["index"], i);
        assert_eq!(e["name"], files[i].0);
        assert_eq!(e["in"], files[i].1.len());
    }
    // Done files carry their size and name; failures carry a message and no size.
    assert_eq!(entries[0]["state"], 2);
    assert_eq!(entries[0]["out"], minified(&files[0].1).len());
    assert_eq!(entries[0]["output"], "first.json");
    assert_eq!(entries[1]["state"], 2, "{}", entries[1]);
    assert!(entries[1]["out"].as_u64().unwrap() < files[1].1.len() as u64);
    assert_eq!(entries[2]["state"], 3);
    assert!(entries[2].get("out").is_none());
    assert!(entries[2]["error"].is_string());
    assert_eq!(entries[3]["state"], 3);
    assert!(entries[3]["error"].as_str().unwrap().contains("Not a format"), "{}", entries[3]);
    assert_eq!(entries[5]["state"], 3, "optimal is final");
    assert_eq!(entries[5]["out"], files[5].1.len());
    assert!(entries[5]["error"].is_null());

    // Downloads.
    let base = format!("/api/v1/sessions/{id}/files");
    let res = srv.get(&format!("{base}/0")).await;
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.headers()["content-disposition"],
        "attachment; filename=\"first.json\"; filename*=UTF-8''first.json"
    );
    assert_eq!(res.bytes().await.unwrap().as_ref(), minified(&files[0].1).as_slice());
    let res = srv.get(&format!("{base}/1")).await;
    assert_eq!(res.headers()["content-type"], "image/svg+xml");
    let svg_out = res.bytes().await.unwrap();
    assert!(svg_out.len() < files[1].1.len() && svg_out.starts_with(b"<svg"));
    assert_eq!(srv.get(&format!("{base}/5")).await.bytes().await.unwrap().as_ref(), files[5].1.as_slice());
    assert_eq!(srv.get(&format!("{base}/2")).await.status(), 404);
    assert_eq!(srv.get(&format!("{base}/3")).await.status(), 404);
    assert_eq!(srv.get(&format!("{base}/6")).await.status(), 404);
    assert_eq!(srv.get(&format!("{base}/x")).await.status(), 400);

    // Listing pages.
    let page = srv.json(&format!("{base}?from=4&limit=64")).await;
    let page = page["files"].as_array().unwrap();
    assert_eq!(page.len(), 2);
    assert_eq!(page[0]["index"], 4);
    assert_eq!(srv.json(&format!("{base}?from=1&limit=2")).await["files"].as_array().unwrap().len(), 2);
    assert_eq!(srv.json(&format!("{base}?from=99")).await["files"].as_array().unwrap().len(), 0);
    assert_eq!(srv.get(&format!("{base}?from=-1")).await.status(), 400);

    // Previews: the SVG has pixels at most `edge` long; JSON has none.
    let res = srv.get(&format!("{base}/1/preview?edge=256")).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "application/vnd.lighter.rgba");
    let px = res.bytes().await.unwrap();
    let (w, h) = (u16::from_le_bytes([px[0], px[1]]) as usize, u16::from_le_bytes([px[2], px[3]]) as usize);
    assert!(w <= 256 && h <= 256 && w.max(h) >= 200, "{w}x{h}");
    assert_eq!(px.len(), 4 + w * h * 4);
    assert_eq!(srv.get(&format!("{base}/0/preview")).await.status(), 204);
    assert_eq!(srv.get(&format!("{base}/1/preview?edge=big")).await.status(), 400);

    // The archive holds every downloadable result under its download name.
    let res = srv.get(&format!("/api/v1/sessions/{id}/archive")).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "application/zip");
    let len: usize = res.headers()["content-length"].to_str().unwrap().parse().unwrap();
    let zip_bytes = res.bytes().await.unwrap();
    assert_eq!(zip_bytes.len(), len);
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes.to_vec())).unwrap();
    let mut names: Vec<String> =
        (0..zip.len()).map(|i| zip.by_index(i).unwrap().name().unwrap().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["drawing.svg", "first (2).json", "first.json", "tight.json"]);
    let mut first = Vec::new();
    zip.by_name("first.json").unwrap().read_to_end(&mut first).unwrap();
    assert_eq!(first, minified(&files[0].1));
    let mut second = Vec::new();
    zip.by_name("first (2).json").unwrap().read_to_end(&mut second).unwrap();
    assert_eq!(second, minified(&files[4].1));

    // DELETE cancels; finished results stay until the session expires.
    let res = srv.http.delete(srv.url(&format!("/api/v1/sessions/{id}"))).send().await.unwrap();
    assert_eq!(res.status(), 204);
    assert_eq!(srv.get(&format!("{base}/0")).await.status(), 200);

    let res = srv.get("/api/v1/sessions/0123456789abcdef").await;
    assert_eq!(res.status(), 404);
    assert!(res.json::<Value>().await.unwrap()["error"].as_str().unwrap().contains("expired"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_overrides_and_apply_rerun_only_what_changed() {
    let srv = TestServer::start().await;
    // Lossless keeps a byte-order mark; the default strips it.
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(&pretty_json(9));
    let form = Form::new()
        .part("overrides", json_part(&json!({ "0": { "intensity": "lossless" } })))
        .part("file", part("a.json", bom.clone()))
        .part("file", part("b.json", bom.clone()))
        .part("file", part("c.json", bom.clone()));
    let id = srv.session(form).await;
    srv.wait_done(&id).await;
    let get = |i: u32| {
        let srv = &srv;
        let id = id.clone();
        async move { srv.get(&format!("/api/v1/sessions/{id}/files/{i}")).await.bytes().await.unwrap().to_vec() }
    };
    assert!(get(0).await.starts_with(&[0xEF, 0xBB, 0xBF]), "file override applied");
    assert!(!get(1).await.starts_with(&[0xEF, 0xBB, 0xBF]));

    // Only file 1 gets an override: only file 1 re-runs.
    let apply = |body: Value| {
        let srv = &srv;
        let id = id.clone();
        async move { srv.http.post(srv.url(&format!("/api/v1/sessions/{id}/apply"))).json(&body).send().await.unwrap() }
    };
    let res = apply(json!({ "config": {}, "overrides": { "0": { "intensity": "lossless" }, "1": { "intensity": "lossless" } }, "files": [1] })).await;
    assert_eq!(res.status(), 202);
    assert_eq!(res.json::<Value>().await.unwrap()["files"], 1);
    srv.wait_done(&id).await;
    assert!(get(1).await.starts_with(&[0xEF, 0xBB, 0xBF]));
    assert!(!get(2).await.starts_with(&[0xEF, 0xBB, 0xBF]));

    // A session setting re-runs every file it reaches; file 1's override is dropped.
    let res = apply(json!({ "config": { "misc": { "intensity": "lossless" } }, "overrides": { "0": { "intensity": "lossless" } }, "files": "all" })).await;
    assert_eq!(res.status(), 202);
    assert_eq!(res.json::<Value>().await.unwrap()["files"], 3);
    srv.wait_done(&id).await;
    for i in 0..3 {
        assert!(get(i).await.starts_with(&[0xEF, 0xBB, 0xBF]), "file {i}");
    }
    let res = apply(json!({ "config": { "all": { "intensity": "balanced" } }, "files": "all" })).await;
    assert_eq!(res.status(), 202);
    srv.wait_done(&id).await;
    assert!(!get(2).await.starts_with(&[0xEF, 0xBB, 0xBF]), "the group setting was dropped");

    for (body, status) in [
        (json!({ "files": [7] }), 422),
        (json!({ "files": "some" }), 400),
        (json!({ "overrides": { "9": { "intensity": "lossless" } } }), 422),
        (json!({ "config": { "all": { "output": "overwrite" } } }), 422),
        (json!([1, 2]), 400),
    ] {
        assert_eq!(apply(body.clone()).await.status(), status, "{body}");
    }
    let res = srv.http.post(srv.url(&format!("/api/v1/sessions/{id}/apply"))).body("{").send().await.unwrap();
    assert_eq!(res.status(), 400);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tokens_guard_the_api_but_not_the_page() {
    let srv = TestServer::start_with(|o| o.auth_token = Some("s3cret-token".into())).await;
    assert_eq!(srv.get("/").await.status(), 200);
    assert_eq!(srv.get("/app.js").await.status(), 200);

    let res = srv.get("/api/v1/schema").await;
    assert_eq!(res.status(), 401);
    assert_eq!(res.headers()["www-authenticate"], "Bearer realm=\"lighter\"");
    assert_eq!(res.json::<Value>().await.unwrap()["error"], "Access token required");
    let res = srv.http.get(srv.url("/api/v1/schema")).bearer_auth("wrong").send().await.unwrap();
    assert_eq!(res.status(), 401);
    assert_eq!(res.json::<Value>().await.unwrap()["error"], "Access token rejected");
    let res = srv.http.get(srv.url("/api/v1/schema")).bearer_auth("s3cret-token").send().await.unwrap();
    assert_eq!(res.status(), 200);

    let form = Form::new().part("file", part("a.json", pretty_json(1)));
    assert_eq!(srv.upload("/api/v1/compress", form).await.status(), 401);
    // An Upgrade header does not skip the check on routes other than the socket.
    let res = srv
        .http
        .get(srv.url("/api/v1/sessions/abc/files/0"))
        .header("upgrade", "websocket")
        .header("connection", "upgrade")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreign_hosts_and_origins_are_refused() {
    let srv = TestServer::start().await;
    let res = srv.http.get(srv.url("/api/v1/schema")).header("host", "evil.example").send().await.unwrap();
    assert_eq!(res.status(), 421);
    let res = srv.http.get(srv.url("/")).header("host", "localhost:1234").send().await.unwrap();
    assert_eq!(res.status(), 200);
    let form = Form::new().part("file", part("a.json", pretty_json(1)));
    let res = srv
        .http
        .post(srv.url("/api/v1/compress"))
        .header("origin", "http://evil.example")
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    let form = Form::new().part("file", part("a.json", pretty_json(1)));
    let res = srv
        .http
        .post(srv.url("/api/v1/compress"))
        .header("origin", srv.base.clone())
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn limits_are_enforced() {
    let srv = TestServer::start_with(|o| {
        o.limits.max_upload_bytes = 64 * 1024;
        o.limits.max_files = 3;
        o.limits.max_sessions = 1;
    })
    .await;
    for path in ["/api/v1/compress", "/api/v1/sessions"] {
        let big = Form::new().part("file", part("big.json", pretty_json(1).repeat(40)));
        let res = srv.upload(path, big).await;
        assert_eq!(res.status(), 413);
        assert_eq!(res.headers()["connection"], "close");
        let body = res.json::<Value>().await.unwrap();
        assert!(body["error"].as_str().unwrap().contains("larger than this server accepts"));
    }
    assert!(srv.session_dirs().is_empty());

    let mut four = Form::new();
    for i in 0..4 {
        four = four.part("file", part(&format!("{i}.json"), pretty_json(i)));
    }
    let res = srv.upload("/api/v1/sessions", four).await;
    assert_eq!(res.status(), 413);
    assert!(eventually(10, || srv.session_dirs().is_empty()).await);

    // One session at a time: a settled session nobody watches makes room for the next.
    let two = || Form::new().part("file", part("a.json", pretty_json(1))).part("file", part("b.json", pretty_json(2)));
    let first = srv.session(two()).await;
    srv.wait_done(&first).await;
    let second = srv.session(two()).await;
    assert_eq!(srv.get(&format!("/api/v1/sessions/{first}")).await.status(), 404);
    srv.wait_done(&second).await;
    assert!(eventually(10, || srv.session_dirs().len() == 1).await, "{:?}", srv.session_dirs());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversized_uploads_do_not_require_a_complete_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let srv = TestServer::start_with(|o| o.limits.max_upload_bytes = 64 * 1024).await;
    for expect in ["Expect: 100-continue\r\n", ""] {
        let mut connection = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
        let headers = format!(
            "POST /api/v1/sessions HTTP/1.1\r\nHost: {}\r\n{expect}\
             Content-Type: multipart/form-data; boundary=test\r\nContent-Length: 131072\r\n\r\n",
            srv.addr
        );
        connection.write_all(headers.as_bytes()).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(5), connection.read_to_string(&mut response)).await.unwrap().unwrap();
        assert!(response.starts_with("HTTP/1.1 413 "), "{response}");
        assert!(response.contains("larger than this server accepts"));
    }
    assert!(srv.session_dirs().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_without_a_content_length_still_obey_the_size_limit() {
    let srv = TestServer::start_with(|o| o.limits.max_upload_bytes = 1024).await;
    let bytes = futures_util::stream::once(async { Ok::<_, std::io::Error>(pretty_json(1)) });
    let file = reqwest::multipart::Part::stream(reqwest::Body::wrap_stream(bytes)).file_name("large.json");
    let res = srv.upload("/api/v1/compress", Form::new().part("file", file)).await;
    assert_eq!(res.status(), 413);
    assert!(eventually(10, || srv.session_dirs().is_empty()).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_in_progress_keep_their_session() {
    let srv = TestServer::start_with(|o| o.limits.max_sessions = 1).await;
    // Already minimal, so the result is the upload itself: large enough to stay in flight
    // while the client reads nothing.
    let big = serde_json::to_vec(&vec!["x".repeat(1 << 20); 48]).unwrap();
    let form = Form::new().part("file", part("big.json", big.clone())).part("file", part("b.json", pretty_json(1)));
    let first = srv.session(form).await;
    srv.wait_done(&first).await;
    let two = || Form::new().part("file", part("a.json", pretty_json(1))).part("file", part("c.json", pretty_json(2)));

    for path in [format!("/api/v1/sessions/{first}/files/0"), format!("/api/v1/sessions/{first}/archive")] {
        let res = srv.get(&path).await;
        assert_eq!(res.status(), 200, "{path}");
        // The only slot holds a settled session, but someone is reading it: no eviction.
        let busy = srv.upload("/api/v1/sessions", two()).await;
        assert_eq!(busy.status(), 503, "{path}");
        let body = res.bytes().await.unwrap();
        if path.ends_with("archive") {
            let mut zip = zip::ZipArchive::new(std::io::Cursor::new(body.to_vec())).unwrap();
            let mut data = Vec::new();
            zip.by_name("big.json").unwrap().read_to_end(&mut data).unwrap();
            assert!(data == big, "the archive is complete");
        } else {
            assert!(body.as_ref() == big.as_slice(), "the download is complete");
        }
    }
    // Once the downloads are over (the server lets go a moment after the last byte), the
    // settled session makes room.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let status = srv.upload("/api/v1/sessions", two()).await.status();
        if status == 201 {
            break;
        }
        assert!(status == 503 && tokio::time::Instant::now() < deadline, "{status}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(srv.get(&format!("/api/v1/sessions/{first}")).await.status(), 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_sessions_expire_and_shutdown_deletes_everything() {
    let mut srv = TestServer::start_with(|o| o.limits.session_ttl = Duration::from_secs(2)).await;
    let form = Form::new().part("file", part("a.json", pretty_json(1))).part("file", part("b.json", pretty_json(2)));
    let id = srv.session(form).await;
    srv.wait_done(&id).await;
    assert_eq!(srv.session_dirs().len(), 1);
    // Requests keep it alive; then it expires.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(srv.get(&format!("/api/v1/sessions/{id}")).await.status(), 200);
    // Requests count as activity, so wait without asking.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(srv.get(&format!("/api/v1/sessions/{id}")).await.status(), 404);
    assert!(eventually(10, || srv.session_dirs().is_empty()).await);
    assert!(eventually(10, || srv.journals() == 0).await, "journals left: {}", srv.journals());

    let form = Form::new().part("file", part("a.json", pretty_json(1))).part("file", part("b.json", pretty_json(2)));
    srv.session(form).await;
    let root = srv.upload_root().expect("upload folder");
    srv.stop().await;
    assert!(!root.exists(), "{} survives shutdown", root.display());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn binding_rules() {
    use lighter_server::{ServeError, ServeOptions, Server};
    let root = tempfile::tempdir().unwrap();
    let options = |bind: &str| {
        let mut o = ServeOptions::new(common::engine(root.path()));
        o.bind = bind.parse().unwrap();
        o.temp_dir = Some(root.path().join("tmp"));
        o
    };
    let refused = Server::bind(options("0.0.0.0:0")).await.unwrap_err();
    assert!(matches!(refused, ServeError::UnauthenticatedRemote { .. }));
    assert!(refused.to_string().contains("--auth-token"));

    let mut allowed = options("0.0.0.0:0");
    allowed.allow_unauthenticated_remote = true;
    let s = Server::bind(allowed).await.unwrap();
    assert!(s.url().starts_with("http://127.0.0.1:"));
    drop(s);

    let mut with_token = options("0.0.0.0:0");
    with_token.auth_token = Some("d3bug-secret".into());
    let shown = format!("{with_token:?}");
    assert!(!shown.contains("d3bug-secret") && shown.contains("<redacted>"), "{shown}");
    let s = Server::bind(with_token).await.unwrap();
    assert!(s.requires_token());
    drop(s);

    let mut bad = options("127.0.0.1:0");
    bad.auth_token = Some("has space".into());
    assert!(matches!(Server::bind(bad).await.unwrap_err(), ServeError::InvalidToken(_)));

    // A port in use is reported with a hint.
    let taken = Server::bind(options("127.0.0.1:0")).await.unwrap();
    let again = Server::bind(options(&taken.local_addr().to_string())).await.unwrap_err();
    assert!(matches!(again, ServeError::Bind { .. }), "{again}");

    // Upload folders of servers that crashed are removed at start.
    let stale = root.path().join("tmp").join("lighter-serve-0123456789ab");
    std::fs::create_dir_all(stale.join("x")).unwrap();
    let lock = std::fs::File::create(stale.join(".lock")).unwrap();
    lock.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
    drop(lock);
    let s = Server::bind(options("127.0.0.1:0")).await.unwrap();
    assert!(!stale.exists());
    drop(s);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn about_names_this_build_and_serves_its_notices() {
    let dir = tempfile::tempdir().unwrap();
    let notices = dir.path().join("THIRD_PARTY_NOTICES.txt");
    std::fs::write(&notices, "ffmpeg: LGPL-2.1-or-later\n").unwrap();
    let srv = TestServer::start_with(|o| {
        o.notices = Some(notices.clone());
        o.auth_token = Some("about-test-token".into());
    })
    .await;
    let bearer = |r: reqwest::RequestBuilder| r.header("authorization", "Bearer about-test-token");

    let about: Value = bearer(srv.http.get(srv.url("/api/v1/about"))).send().await.unwrap().json().await.unwrap();
    assert_eq!(about["name"], "Lighter");
    assert_eq!(about["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(about["license"], "MIT or Apache-2.0");
    assert!(about["target"].as_str().unwrap().starts_with(std::env::consts::ARCH), "{about}");
    assert_eq!(about["releases"], format!("{}/releases", env!("CARGO_PKG_REPOSITORY").trim_end_matches('/')));
    assert_eq!(about["notices"], "/notices.txt");
    // The about document is API: it needs the token. The notices are a plain link: they do not.
    assert_eq!(srv.get("/api/v1/about").await.status(), 401);
    let res = srv.get("/notices.txt").await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "text/plain; charset=utf-8");
    assert_eq!(res.text().await.unwrap(), "ffmpeg: LGPL-2.1-or-later\n");
    assert_eq!(srv.http.head(srv.url("/notices.txt")).send().await.unwrap().status(), 200);

    // Gone from disk: the About row leaves NOTICES out and the link answers 404.
    std::fs::remove_file(&notices).unwrap();
    let about: Value = bearer(srv.http.get(srv.url("/api/v1/about"))).send().await.unwrap().json().await.unwrap();
    assert!(about["notices"].is_null());
    assert_eq!(srv.get("/notices.txt").await.status(), 404);

    let bare = TestServer::start_with(|o| o.notices = None).await;
    assert!(bare.json("/api/v1/about").await["notices"].is_null());
    assert_eq!(bare.get("/notices.txt").await.status(), 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deliberate_edits_survive_the_worker_and_size_check() {
    let srv = TestServer::start().await;
    for (w, h, params, width, height) in [
        (2, 2, json!({"resize":"percent","resize_percent":400,"smaller_only":false}), 8u32, 8u32),
        (96, 64, json!({"resize":"crop","resize_width":32,"resize_height":32}), 32, 32),
        (96, 64, json!({"resize":"fit","resize_width":48,"resize_height":48}), 48, 32),
    ] {
        let input = common::bmp(w, h);
        let before = input.len();
        let form = Form::new()
            .part("config", json_part(&json!({"all":{"intensity":"lossless"},"images":params})))
            .part("file", part("edit.bmp", input));
        let res = srv.upload("/api/v1/compress", form).await;
        let status = res.status();
        let headers = res.headers().clone();
        let data = res.bytes().await.unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&data));
        assert_eq!(headers["x-lighter-result"], "done");
        assert_eq!(&data[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&data[16..20], &width.to_be_bytes());
        assert_eq!(&data[20..24], &height.to_be_bytes());
        if w == 2 {
            assert!(data.len() > before, "the edited PNG should exceed the tiny input");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn results_carry_their_scores_and_originals_stay_readable() {
    let srv = TestServer::start().await;
    // A scored image: the image engines report SSIMULACRA2 with their output.
    let input = common::bmp(96, 64);
    let lossless = || json_part(&json!({ "all": { "intensity": "lossless" } }));
    let form = Form::new().part("config", lossless()).part("file", part("gradient.bmp", input.clone()));
    let res = srv.upload("/api/v1/compress", form).await;
    assert_eq!(res.status(), 200);
    let score: f64 = res.headers()["x-lighter-ssimulacra2"].to_str().unwrap().parse().unwrap();
    assert!((0.0..=100.0).contains(&score), "{score}");
    // Unchanged files score 100; unscored codecs send no header.
    let tight = minified(&pretty_json(2));
    let res = srv.upload("/api/v1/compress", Form::new().part("file", part("tight.json", tight))).await;
    assert_eq!(res.headers()["x-lighter-ssimulacra2"], "100");
    let res = srv.upload("/api/v1/compress", Form::new().part("file", part("data.json", pretty_json(3)))).await;
    assert!(res.headers().get("x-lighter-ssimulacra2").is_none());

    let form = Form::new()
        .part("config", lossless())
        .part("file", part("gradient.bmp", input.clone()))
        .part("file", part("data.json", pretty_json(4)))
        .part("file", part("tight.json", minified(&pretty_json(5))));
    let id = srv.session(form).await;
    let s = srv.wait_done(&id).await;
    assert_eq!(s["settled"], true);
    let files = s["files"].as_array().unwrap();
    assert_eq!(files[0]["state"], 2, "{}", files[0]);
    assert!(files[0]["ssim"].as_f64().is_some_and(|v| (0.0..=100.0).contains(&v)), "{}", files[0]);
    assert!(files[1].get("ssim").is_none(), "{}", files[1]);
    assert_eq!(files[2]["ssim"], 100.0);

    // The upload itself, under its own name, for the loupe's left side.
    let res = srv.get(&format!("/api/v1/sessions/{id}/files/0/original")).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "image/bmp");
    assert_eq!(
        res.headers()["content-disposition"],
        "attachment; filename=\"gradient.bmp\"; filename*=UTF-8''gradient.bmp"
    );
    assert_eq!(res.bytes().await.unwrap().as_ref(), input.as_slice());
    assert_eq!(srv.get(&format!("/api/v1/sessions/{id}/files/3/original")).await.status(), 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removed_files_leave_the_totals_and_the_archive_until_put_back() {
    let srv = TestServer::start().await;
    let files = [("a.json", pretty_json(1)), ("b.json", pretty_json(2)), ("c.json", pretty_json(3))];
    let mut form = Form::new();
    for (name, bytes) in &files {
        form = form.part("file", part(name, bytes.clone()));
    }
    let id = srv.session(form).await;
    let full = srv.wait_done(&id).await;
    let put = |body: Value| srv.http.put(srv.url(&format!("/api/v1/sessions/{id}/removed"))).json(&body).send();

    let res = put(json!({ "files": [1] })).await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.json::<Value>().await.unwrap()["removed"], 1);
    let s = srv.json(&format!("/api/v1/sessions/{id}")).await;
    assert_eq!(s["count"], 3, "indices stay those of the upload");
    assert_eq!(s["removed"], json!([1]));
    assert_eq!(s["done"], 2);
    assert_eq!(s["in"], (files[0].1.len() + files[2].1.len()) as u64);
    assert_eq!(s["out"], (minified(&files[0].1).len() + minified(&files[2].1).len()) as u64);
    let groups: u64 = s["groups"].as_array().unwrap().iter().map(|g| g["count"].as_u64().unwrap()).sum();
    assert_eq!(groups, 2);
    let zip_bytes = srv.get(&format!("/api/v1/sessions/{id}/archive")).await.bytes().await.unwrap();
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes.to_vec())).unwrap();
    let mut names: Vec<String> =
        (0..zip.len()).map(|i| zip.by_index(i).unwrap().name().unwrap().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["a.json", "c.json"]);
    // A removed file keeps its result: putting it back is instant.
    assert_eq!(srv.get(&format!("/api/v1/sessions/{id}/files/1")).await.status(), 200);

    assert_eq!(put(json!({ "files": [] })).await.unwrap().json::<Value>().await.unwrap()["removed"], 0);
    let s = srv.json(&format!("/api/v1/sessions/{id}")).await;
    assert!(s.get("removed").is_none());
    assert_eq!(
        (s["in"].clone(), s["out"].clone(), s["done"].clone()),
        (full["in"].clone(), full["out"].clone(), full["done"].clone())
    );

    assert_eq!(put(json!({ "files": [3] })).await.unwrap().status(), 422);
    assert_eq!(put(json!({ "files": "all" })).await.unwrap().status(), 400);
    let res = srv.http.put(srv.url(&format!("/api/v1/sessions/{id}/removed"))).body("nope").send().await.unwrap();
    assert_eq!(res.status(), 400);
    let res = srv
        .http
        .put(srv.url(&format!("/api/v1/sessions/{id}/removed")))
        .header("origin", "http://evil.example")
        .json(&json!({ "files": [0] }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
}
