//! The download cache: each pinned archive is downloaded once, verified against its SHA-256 and
//! kept under `$LIGHTER_DEPS_CACHE` (default: the per-user cache directory). This is the only
//! place xtask touches the network.
//!
//! `LIGHTER_DEPS_MIRROR` names a directory or an http(s) base URL laid out like the cache (fill
//! one by copying a cache directory, or with `cargo xtask deps mirror`); it is tried before the
//! upstream URL. Hashes always apply. Cache names use only `A-Z a-z 0-9 . _ -`, so a cache
//! directory uploads to a GitHub release (`deps-<lockhash>`) without GitHub renaming anything.

use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::lock::Pinned;
use crate::ui;

const ATTEMPTS: u32 = 3;
/// No pinned archive comes close; a source that sends more is refused before it fills the disk.
const MAX_DOWNLOAD_BYTES: u64 = 4_000_000_000;
/// A connection that delivers nothing for this long is abandoned (and retried).
const STALL_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct Cache {
    pub dir: PathBuf,
    mirror: Option<String>,
    /// Whether upstream URLs may be used; without, only the mirror is (`--mirror-only`).
    upstream: bool,
}

/// What the cache holds for one pinned archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Verified(PathBuf),
    Missing(PathBuf),
    /// Present but with another digest (truncated download, tampering, replaced upstream file).
    Mismatch {
        path: PathBuf,
        actual: String,
    },
}

impl Cache {
    /// `$LIGHTER_DEPS_CACHE`, else `<user cache dir>/lighter-build/deps`.
    pub fn from_env() -> Result<Cache> {
        let dir = match std::env::var_os("LIGHTER_DEPS_CACHE").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => dirs::cache_dir()
                .context("no per-user cache directory on this system; set LIGHTER_DEPS_CACHE")?
                .join("lighter-build")
                .join("deps"),
        };
        let mirror = std::env::var("LIGHTER_DEPS_MIRROR").ok().filter(|m| !m.trim().is_empty());
        Ok(Cache { dir, mirror, upstream: true })
    }

    pub fn with_dir(dir: PathBuf) -> Cache {
        Cache { dir, mirror: None, upstream: true }
    }

    /// Downloads only from the mirror, never from upstream: proves that a mirror is complete.
    pub fn mirror_only(self) -> Result<Cache> {
        if self.mirror.is_none() {
            bail!("--mirror-only needs LIGHTER_DEPS_MIRROR (a directory or the deps-<lockhash> release URL)");
        }
        Ok(Cache { upstream: false, ..self })
    }

    pub fn mirror(&self) -> Option<&str> {
        self.mirror.as_deref()
    }

    /// `<cache>/<first 16 hex digits>-<file name>`: distinct for every pin even when upstream
    /// file names repeat (`ffmpeg.zip` for two architectures).
    pub fn path(&self, item: &dyn Pinned) -> PathBuf {
        self.dir.join(cache_name(item))
    }

    /// Hashes the cached file, if any.
    pub fn check(&self, item: &dyn Pinned) -> Result<Entry> {
        let path = self.path(item);
        if !path.is_file() {
            return Ok(Entry::Missing(path));
        }
        let actual = sha256_file(&path)?;
        Ok(if actual == item.sha256() { Entry::Verified(path) } else { Entry::Mismatch { path, actual } })
    }

    /// The verified cached file, downloading it first when `online`.
    pub fn get(&self, item: &dyn Pinned, online: bool) -> Result<PathBuf> {
        match self.check(item)? {
            Entry::Verified(path) => Ok(path),
            Entry::Mismatch { path, actual } if !online => bail!(
                "{} in the cache ({}) has SHA-256 {actual}, expected {}; run `{}` to download it again",
                item.label(),
                path.display(),
                item.sha256(),
                item.fetch_command()
            ),
            Entry::Missing(_) if !online => bail!(
                "{} is not in the dependency cache ({}); run `{}` first",
                item.label(),
                self.dir.display(),
                item.fetch_command()
            ),
            Entry::Mismatch { path, .. } => {
                ui::warn(format!("{} in the cache is corrupt; downloading it again", item.label()));
                std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
                self.download(item)
            }
            Entry::Missing(_) => self.download(item),
        }
    }

    fn download(&self, item: &dyn Pinned) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.dir).with_context(|| format!("creating {}", self.dir.display()))?;
        let dest = self.path(item);
        let name = cache_name(item);
        let mut sources = Vec::new();
        if let Some(mirror) = &self.mirror {
            sources.push(join_mirror(mirror, &name));
        }
        if self.upstream {
            sources.push(item.url().to_owned());
        }
        let mut last_error = None;
        for source in &sources {
            match fetch_to(source, &dest, item) {
                Ok(()) => return Ok(dest),
                Err(e) => {
                    if sources.len() > 1 {
                        ui::warn(format!("{source}: {e:#}"));
                    }
                    last_error = Some(e);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no source")).context(format!("downloading {}", item.label())))
    }
}

fn join_mirror(mirror: &str, name: &str) -> String {
    if mirror.starts_with("https://") || mirror.starts_with("http://") {
        format!("{}/{name}", mirror.trim_end_matches('/'))
    } else {
        Path::new(mirror).join(name).display().to_string()
    }
}

/// The name a pinned file has in the cache and in a mirror.
pub fn cache_name(item: &dyn Pinned) -> String {
    let sha256 = item.sha256();
    format!("{}-{}", &sha256[..16.min(sha256.len())], item.file_name())
}

/// The last path segment of a URL (without query), made safe as a file and release-asset name.
pub fn url_file_name(url: &str) -> String {
    safe_file_name(&url_file_name_raw(url))
}

/// The last path segment of a URL (without query), percent-decoded: `glibc_2.41-12+deb13u6.dsc`.
pub fn url_file_name_raw(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    percent_decode(path.rsplit('/').next().unwrap_or(path))
}

/// Keeps `A-Z a-z 0-9 . _ -` and replaces everything else with `_`; GitHub renames release
/// assets with other characters, which would break mirror lookups.
pub fn safe_file_name(name: &str) -> String {
    let clean: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect();
    let clean = clean.trim_start_matches('.');
    if clean.is_empty() { "download".to_owned() } else { clean.to_owned() }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (bytes[i], bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Copies or downloads `source` to `dest` through a `.part` file, verifying the digest before
/// the final rename so the cache never holds an unverified file.
fn fetch_to(source: &str, dest: &Path, item: &dyn Pinned) -> Result<()> {
    let part = dest.with_extension(format!("part-{}", std::process::id()));
    let result = if source.starts_with("http://") || source.starts_with("https://") {
        download_with_retries(source, &part, item)
    } else {
        copy_local(Path::new(source), &part)
    };
    let digest = match result {
        Ok(digest) => digest,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    };
    if digest != item.sha256() {
        let _ = std::fs::remove_file(&part);
        bail!("{source} has SHA-256 {digest}, but the lock pins {}", item.sha256());
    }
    std::fs::rename(&part, dest).with_context(|| format!("moving download to {}", dest.display()))?;
    ui::status("Verified", format!("{} ({})", item.label(), ui::bytes(std::fs::metadata(dest)?.len())));
    Ok(())
}

fn copy_local(source: &Path, part: &Path) -> Result<String> {
    let mut input = File::open(source).with_context(|| format!("opening {}", source.display()))?;
    let mut out = File::create(part).with_context(|| format!("creating {}", part.display()))?;
    let (digest, _) = copy_hashing(&mut input, &mut out, None, MAX_DOWNLOAD_BYTES)?;
    out.sync_all()?;
    ui::status("Copied", source.display());
    Ok(digest)
}

fn agent() -> ureq::Agent {
    agent_with(STALL_TIMEOUT)
}

fn agent_with(stall: Duration) -> ureq::Agent {
    // ring lacks the post-quantum key exchange (hence the deprecation), but builds without
    // CMake or NASM; integrity rests on the pinned SHA-256 of every download, not on TLS.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(stall))
        .user_agent(concat!("lighter-xtask/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

fn download_with_retries(url: &str, part: &Path, item: &dyn Pinned) -> Result<String> {
    let agent = agent();
    let mut attempt = 1;
    loop {
        match download_once(&agent, url, part, item) {
            Ok(digest) => return Ok(digest),
            Err(e) if attempt < ATTEMPTS && !e.is::<Refused>() => {
                ui::clear_progress_line();
                ui::warn(format!("{url}: {e:#}; retrying ({attempt}/{})", ATTEMPTS - 1));
                std::thread::sleep(Duration::from_secs(2 * u64::from(attempt)));
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// A client error that retrying cannot fix (404 after a release was pruned, 403).
#[derive(Debug)]
struct Refused(u16);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the server answered HTTP {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// 4xx answers are final, except a request timeout (408) and rate limiting (429).
fn is_final(code: u16) -> bool {
    (400..500).contains(&code) && code != 408 && code != 429
}

fn get(
    agent: &ureq::Agent,
    url: &str,
    accept: Option<&str>,
    token: Option<&str>,
) -> Result<ureq::http::Response<ureq::Body>> {
    let mut request = agent.get(url);
    if let Some(accept) = accept {
        request = request.header("Accept", accept);
    }
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    Ok(request.config().http_status_as_error(false).build().call()?)
}

fn download_once(agent: &ureq::Agent, url: &str, part: &Path, item: &dyn Pinned) -> Result<String> {
    let mut response = get(agent, url, item.accept(), None)?;
    // Container registries hand out anonymous pull tokens (the distribution spec's token flow).
    if response.status().as_u16() == 401
        && let Some(challenge) = response.headers().get("www-authenticate").and_then(|v| v.to_str().ok())
        && let Some(token_url) = bearer_token_url(challenge)
    {
        let token = anonymous_token(agent, &token_url)?;
        response = get(agent, url, item.accept(), Some(&token))?;
    }
    let code = response.status().as_u16();
    if is_final(code) {
        return Err(Refused(code).into());
    }
    if !response.status().is_success() {
        bail!("the server answered HTTP {code}");
    }
    let total: Option<u64> =
        response.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
    if let Some(total) = total
        && total > MAX_DOWNLOAD_BYTES
    {
        bail!("the server announces {}, more than any pinned archive may be", ui::bytes(total));
    }
    let mut reader = response.into_body().into_reader();
    let mut out = File::create(part).with_context(|| format!("creating {}", part.display()))?;
    let label = item.label();
    let digest = copy_hashing(&mut reader, &mut out, Some((&label, total)), total.unwrap_or(MAX_DOWNLOAD_BYTES))?;
    ui::clear_progress_line();
    if let Some(total) = total
        && digest.1 < total
    {
        bail!("the connection closed after {} of {}", ui::bytes(digest.1), ui::bytes(total));
    }
    out.sync_all()?;
    Ok(digest.0)
}

/// `Bearer realm="https://auth/token",service="reg",scope="repository:x:pull"` → the token URL.
fn bearer_token_url(challenge: &str) -> Option<String> {
    let params = challenge.trim().strip_prefix("Bearer ")?;
    let mut realm = None;
    let mut query = Vec::new();
    let mut rest = params;
    while let Some((key, after)) = rest.split_once('=') {
        let key = key.trim().trim_start_matches(',').trim();
        let after = after.trim_start();
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => {
                let end = quoted.find('"')?;
                (&quoted[..end], &quoted[end + 1..])
            }
            None => after.split_once(',').map_or((after, ""), |(v, n)| (v, n)),
        };
        match key {
            "realm" => realm = Some(value.to_owned()),
            "service" | "scope" => query.push(format!("{key}={}", value.replace(' ', "%20"))),
            _ => {}
        }
        rest = next;
    }
    let realm = realm.filter(|r| r.starts_with("https://"))?;
    Some(if query.is_empty() { realm } else { format!("{realm}?{}", query.join("&")) })
}

fn anonymous_token(agent: &ureq::Agent, url: &str) -> Result<String> {
    let response = get(agent, url, Some("application/json"), None)?;
    let code = response.status().as_u16();
    if !response.status().is_success() {
        return Err(Refused(code)).context("the registry refused an anonymous pull token");
    }
    let body: serde_json::Value =
        serde_json::from_reader(response.into_body().into_with_config().limit(1_000_000).reader())
            .context("reading the registry token")?;
    body.get("token")
        .or_else(|| body.get("access_token"))
        .and_then(|t| t.as_str())
        .map(str::to_owned)
        .context("the registry answered without a token")
}

/// Copies `input` to `out`, returning the SHA-256 and the byte count; fails as soon as more than
/// `limit` bytes arrive.
fn copy_hashing(
    input: &mut dyn Read,
    out: &mut dyn Write,
    progress: Option<(&str, Option<u64>)>,
    limit: u64,
) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    let mut last = Instant::now();
    loop {
        let n = input.read(&mut buf).context("reading download")?;
        if n == 0 {
            break;
        }
        done += n as u64;
        if done > limit {
            bail!("received more than the expected {}", ui::bytes(limit));
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).context("writing download")?;
        if let Some((label, total)) = progress
            && last.elapsed() >= Duration::from_millis(200)
        {
            last = Instant::now();
            let amount = match total {
                Some(total) if total > 0 => format!("{} / {}", ui::bytes(done), ui::bytes(total)),
                _ => ui::bytes(done),
            };
            ui::progress_line("Downloading", format!("{label} {amount}"));
        }
    }
    Ok((hex(&hasher.finalize()), done))
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut input = BufReader::new(File::open(path).with_context(|| format!("opening {}", path.display()))?);
    let mut hasher = Sha256::new();
    std::io::copy(&mut input, &mut hasher).with_context(|| format!("reading {}", path.display()))?;
    Ok(hex(&hasher.finalize()))
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Item(String, String);
    impl Pinned for Item {
        fn url(&self) -> &str {
            &self.0
        }
        fn sha256(&self) -> &str {
            &self.1
        }
        fn label(&self) -> String {
            "test item".into()
        }
        fn fetch_command(&self) -> String {
            "cargo xtask fetch-deps --target test-triple".into()
        }
    }

    #[test]
    fn oversized_sources_are_cut_off() {
        let mut sink = Vec::new();
        let (digest, n) = copy_hashing(&mut std::io::repeat(7).take(1000), &mut sink, None, 1000).unwrap();
        assert_eq!((digest, n), (sha256_bytes(&[7; 1000]), 1000));
        let mut sink = Vec::new();
        let err = copy_hashing(&mut std::io::repeat(7).take(5_000_000), &mut sink, None, 1000).unwrap_err();
        assert!(err.to_string().contains("more than the expected"), "{err}");
        assert!(sink.len() <= 1000, "nothing past the limit is written");
    }

    /// A one-shot HTTP server on loopback that answers with `head` + `body`, then keeps the
    /// connection open for `hold` (a stalled server) before closing it.
    fn serve_once(head: String, body: Vec<u8>, hold: Duration) -> String {
        use std::io::{BufRead, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/tool.zip", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let mut stream = stream;
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
            std::thread::sleep(hold);
        });
        url
    }

    #[test]
    fn stalled_downloads_time_out_instead_of_hanging() {
        let dir = crate::testutil::dir("cache-stall");
        let url =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n".into(), vec![1; 10], Duration::from_secs(20));
        let item = Item(url.clone(), "0".repeat(64));
        let started = Instant::now();
        let err = download_once(&agent_with(Duration::from_millis(500)), &url, &dir.join("x.part"), &item).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10), "gave up after {:?}: {err:#}", started.elapsed());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn truncated_and_oversized_downloads_fail() {
        let dir = crate::testutil::dir("cache-truncated");
        let url = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n".into(), vec![1; 10], Duration::ZERO);
        let item = Item(url.clone(), sha256_bytes(&[1; 10]));
        assert!(download_once(&agent_with(STALL_TIMEOUT), &url, &dir.join("a.part"), &item).is_err());
        let url = serve_once(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", MAX_DOWNLOAD_BYTES + 1),
            vec![1; 10],
            Duration::ZERO,
        );
        let err = download_once(&agent_with(STALL_TIMEOUT), &url, &dir.join("b.part"), &item).unwrap_err();
        assert!(err.to_string().contains("more than any pinned archive"), "{err:#}");
        let url = serve_once("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into(), vec![], Duration::ZERO);
        let err = download_once(&agent_with(STALL_TIMEOUT), &url, &dir.join("c.part"), &item).unwrap_err();
        assert!(err.is::<Refused>(), "a pruned release is not retried: {err:#}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn registry_challenges_name_the_token_endpoint() {
        let challenge = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/ubuntu:pull""#;
        assert_eq!(
            bearer_token_url(challenge).unwrap(),
            "https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/ubuntu:pull"
        );
        assert_eq!(bearer_token_url(r#"Bearer realm="https://ghcr.io/token""#).unwrap(), "https://ghcr.io/token");
        assert!(bearer_token_url(r#"Basic realm="x""#).is_none());
        assert!(bearer_token_url(r#"Bearer realm="http://plain/token""#).is_none(), "tokens only over https");
    }

    #[test]
    fn mirror_only_never_contacts_upstream() {
        let root = crate::testutil::dir("cache-mirror-only");
        let mirror = root.join("mirror");
        std::fs::create_dir_all(&mirror).unwrap();
        // Upstream answers correctly, so a fallback to it would succeed and hide the gap.
        let data = b"upstream bytes".to_vec();
        let url = serve_once(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", data.len()),
            data.clone(),
            Duration::ZERO,
        );
        let item = Item(url, sha256_bytes(&data));
        let cache = Cache { dir: root.join("cache"), mirror: Some(mirror.display().to_string()), upstream: true };
        let err = format!("{:#}", cache.clone().mirror_only().unwrap().get(&item, true).unwrap_err());
        assert!(err.contains("downloading test item"), "{err}");
        assert!(!cache.path(&item).exists());
        assert!(Cache::with_dir(root.join("c")).mirror_only().is_err(), "mirror-only needs a mirror");
        // The same cache with upstream allowed falls back to it.
        cache.get(&item, true).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_final_client_errors_skip_retries() {
        assert!(is_final(404) && is_final(403) && is_final(410));
        assert!(!is_final(408) && !is_final(429) && !is_final(500) && !is_final(503));
    }

    #[test]
    fn offline_misses_name_the_exact_fetch_command() {
        let root = crate::testutil::dir("cache-offline");
        let item = Item("https://example.invalid/tool.zip".into(), sha256_bytes(b"x"));
        let cache = Cache::with_dir(root.join("cache"));
        let err = cache.get(&item, false).unwrap_err().to_string();
        assert!(err.contains("run `cargo xtask fetch-deps --target test-triple` first"), "{err}");
        std::fs::create_dir_all(&cache.dir).unwrap();
        std::fs::write(cache.path(&item), b"tampered").unwrap();
        let err = format!("{:#}", cache.get(&item, false).unwrap_err());
        assert!(err.contains("run `cargo xtask fetch-deps --target test-triple` to download it again"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn names_are_unique_per_pin() {
        let a = cache_name(&Item("https://h/download/macos/arm64/1_8.1.2/ffmpeg.zip".into(), "ab".repeat(32)));
        let b = cache_name(&Item("https://h/download/macos/amd64/2_8.1.2/ffmpeg.zip".into(), "cd".repeat(32)));
        assert_ne!(a, b);
        assert_eq!(a, format!("{}-ffmpeg.zip", "ab".repeat(8)));
        assert_eq!(url_file_name("https://x/a%20b.zip?x=1"), "a_b.zip");
        // Names GitHub would rename as release assets are made safe; the archive name keeps them.
        let dsc = "https://snapshot.debian.org/archive/debian/x/glibc_2.41-12%2Bdeb13u6.dsc";
        assert_eq!(url_file_name(dsc), "glibc_2.41-12_deb13u6.dsc");
        assert_eq!(url_file_name_raw(dsc), "glibc_2.41-12+deb13u6.dsc");
        assert_eq!(safe_file_name(".hidden"), "hidden");
        assert_eq!(url_file_name("https://x/"), "download");
    }

    #[test]
    fn mirror_directories_are_verified() {
        let root = crate::testutil::dir("cache-mirror");
        let mirror = root.join("mirror");
        std::fs::create_dir_all(&mirror).unwrap();
        let data = b"pinned bytes";
        let item = Item("https://example.invalid/tool.zip".into(), sha256_bytes(data));
        std::fs::write(mirror.join(cache_name(&item)), data).unwrap();
        let cache = Cache { dir: root.join("cache"), mirror: Some(mirror.display().to_string()), upstream: true };
        assert_eq!(cache.check(&item).unwrap(), Entry::Missing(cache.path(&item)));
        let path = cache.get(&item, true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert_eq!(cache.check(&item).unwrap(), Entry::Verified(path.clone()));
        // Offline use of a corrupt entry fails with the remedy; online use replaces it.
        std::fs::write(&path, b"tampered").unwrap();
        let err = cache.get(&item, false).unwrap_err().to_string();
        assert!(err.contains("fetch-deps"), "{err}");
        cache.get(&item, true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), data);
        // A source with the wrong content is rejected and never lands in the cache.
        let bad = Item("https://example.invalid/other.zip".into(), sha256_bytes(b"expected"));
        let source = mirror.join(cache_name(&bad));
        std::fs::write(&source, b"something else").unwrap();
        let cache = Cache::with_dir(root.join("cache2"));
        std::fs::create_dir_all(&cache.dir).unwrap();
        let err = fetch_to(&source.display().to_string(), &cache.path(&bad), &bad).unwrap_err().to_string();
        assert!(err.contains("but the lock pins"), "{err}");
        assert!(!cache.path(&bad).exists());
        assert_eq!(std::fs::read_dir(&cache.dir).unwrap().count(), 0, "no partial files left");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
