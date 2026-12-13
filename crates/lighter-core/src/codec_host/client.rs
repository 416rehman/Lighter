//! One request per pipe at a time. Busy pipes leave the pool so the engine can
//! compress in parallel. A broken stream is retired instead of being reused.
use std::io::{BufReader, BufWriter};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

use lighter_plugin_sdk::{CodecError, CodecPlugin, OutputMeta, ParamDef, ResolvedConfig};
use wire::{FrameReader, WorkerMessage};

use super::*;

struct Pipe {
    child: Child,
    input: BufWriter<ChildStdin>,
    output: FrameReader<BufReader<ChildStdout>>,
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Pipe {
    fn start() -> Result<(Self, Catalog)> {
        let exe = std::env::current_exe()?.with_file_name(format!("lighter-app{}", std::env::consts::EXE_SUFFIX));
        let mut command = Command::new(&exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command
            .arg("--codec-host")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("starting {}: {e}", exe.display()))?;
        let mut pipe = Pipe {
            input: BufWriter::new(child.stdin.take().expect("piped stdin")),
            output: FrameReader::new(BufReader::new(child.stdout.take().expect("piped stdout"))),
            child,
        };
        let catalog: Catalog = receive(pipe.output.get_mut())?;
        ensure!(catalog.version == env!("CARGO_PKG_VERSION"), "the CLI and lighter-app have different versions");
        Ok((pipe, catalog))
    }

    fn request(&mut self, call: Call, bytes: &[u8]) -> Result<()> {
        send(&mut self.input, &call)?;
        self.input.write_all(bytes)?;
        self.input.flush()?;
        Ok(())
    }

    fn result(&mut self, sink: &dyn ProgressSink) -> Result<Result<OutputMeta, CodecError>> {
        let mut header = None;
        let mut bytes = Vec::new();
        while let Some(msg) = self.output.next_worker()? {
            if sink.is_cancelled() {
                anyhow::bail!("cancelled");
            }
            match msg {
                WorkerMessage::Progress(p) => sink.progress(p),
                WorkerMessage::Log(message) => sink.log(message),
                WorkerMessage::Preview { width, height, rgba } => {
                    sink.preview(Preview::Rgba { width: width.into(), height: height.into(), pixels: rgba })
                }
                WorkerMessage::Error(e) => return Ok(Err(e)),
                WorkerMessage::OutputMeta(h) if header.is_none() && h.len <= LIMIT => header = Some(h),
                WorkerMessage::OutputChunk(chunk)
                    if header.as_ref().is_some_and(|h| (bytes.len() + chunk.len()) as u64 <= h.len) =>
                {
                    bytes.extend_from_slice(chunk)
                }
                WorkerMessage::OutputEnd => {
                    let h = header
                        .filter(|h| h.len == bytes.len() as u64)
                        .ok_or_else(|| anyhow::anyhow!("incomplete codec output"))?;
                    return Ok(Ok(h.into_meta(OutputData::Bytes(bytes))));
                }
                _ => anyhow::bail!("invalid response from codec host"),
            }
        }
        anyhow::bail!("codec host exited unexpectedly")
    }
}

#[derive(Default)]
struct Pool {
    idle: Mutex<Vec<Pipe>>,
    catalog: Option<Catalog>,
}

impl Pool {
    fn with<T>(&self, run: impl FnOnce(&mut Pipe) -> Result<T>) -> Result<T> {
        let available = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let mut pipe = match available {
            Some(p) => p,
            None => {
                let (p, catalog) = Pipe::start()?;
                ensure!(
                    self.catalog.as_ref().is_none_or(|initial| initial == &catalog),
                    "plugin list changed, restart Lighter"
                );
                p
            }
        };
        let value = run(&mut pipe)?;
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < 8 {
            idle.push(pipe);
        }
        Ok(value)
    }
}

struct Remote {
    pool: Arc<Pool>,
    id: &'static str,
    group: &'static str,
    name: &'static str,
    extensions: &'static [&'static str],
    params: &'static [ParamDef],
    svg_sniff: Option<fn(&[u8]) -> u8>,
}

impl CodecPlugin for Remote {
    fn id(&self) -> &'static str {
        self.id
    }
    fn group_id(&self) -> &'static str {
        self.group
    }
    fn display_name(&self) -> &'static str {
        self.name
    }
    fn extensions(&self) -> &'static [&'static str] {
        self.extensions
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        self.params
    }
    fn supports_quality_search(&self) -> bool {
        self.svg_sniff.is_some()
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        if let Some(sniff) = self.svg_sniff {
            return sniff(header);
        }
        self.pool
            .with(|pipe| {
                pipe.request(Call::Sniff(self.id.to_owned(), header.len()), header)?;
                let mut score = [0];
                pipe.output.get_mut().read_exact(&mut score)?;
                Ok(score[0])
            })
            .unwrap_or_else(|err| {
                tracing::warn!(plugin=self.id, %err, "plugin sniff failed");
                0
            })
    }
    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        if sink.is_cancelled() {
            return Err(CodecError::Cancelled);
        }
        if input.len() > LIMIT {
            return Err(CodecError::LimitExceeded("input exceeds codec host limit".into()));
        }
        let bytes = input.read_all(LIMIT)?;
        let request = Request::new(self.id, input.name(), bytes.len() as u64, config);
        self.pool
            .with(|pipe| {
                pipe.request(Call::Compress(request), &bytes)?;
                pipe.result(sink)
            })
            .map_err(|e| {
                if sink.is_cancelled() {
                    CodecError::Cancelled
                } else {
                    CodecError::EngineUnavailable(format!("codec host: {e}"))
                }
            })?
    }
}

// Registry schemas live for the lifetime of the CLI. Only the initial validated
// catalog is interned, never a per-file response or a replacement process's catalog.
fn intern(s: &str) -> &'static str {
    Box::leak(s.to_owned().into_boxed_str())
}
fn strings(items: &[String]) -> &'static [&'static str] {
    Box::leak(items.iter().map(|s| intern(s)).collect::<Vec<_>>().into_boxed_slice())
}
fn param((key, label, help, kind): &(String, String, String, Kind)) -> ParamDef {
    let kind = match kind {
        Kind::Enum(items, idx) => ParamKind::Enum { options: strings(items), default_idx: *idx },
        Kind::Number(min, max, step, default, unit) => {
            ParamKind::Number { min: *min, max: *max, step: *step, default: *default, unit: intern(unit) }
        }
        Kind::ByteSize(default) => ParamKind::ByteSize { default: *default },
        Kind::Bool(default) => ParamKind::Bool { default: *default },
    };
    ParamDef::new(intern(key), intern(label), kind).with_help(intern(help))
}

/// No child process is started for ordinary files on systems without plugins.
pub fn connect(
    registry: &mut Registry,
    paths: &Paths,
    sniff: fn(&[u8]) -> u8,
    schema: &'static [ParamDef],
) -> Vec<String> {
    let mut pool = Pool::default();
    let mut errors = Vec::new();
    match std::fs::read_dir(paths.plugins_dir()) {
        Ok(mut entries) => {
            if entries.any(|e| e.is_ok_and(|e| e.path().extension().is_some_and(|s| s.eq_ignore_ascii_case("wasm")))) {
                match Pipe::start() {
                    Ok((pipe, catalog)) => {
                        errors.extend(catalog.errors.iter().cloned());
                        pool.catalog = Some(catalog);
                        pool.idle.get_mut().expect("new pool").push(pipe);
                    }
                    Err(e) => errors.push(format!("cannot load plugins: {e}")),
                }
            }
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => errors.push(format!("plugin directory: {e}")),
        _ => {}
    }
    let pool = Arc::new(pool);
    if registry.codec_by_id("svg").is_none() {
        registry.push_codec(
            Arc::new(Remote {
                pool: pool.clone(),
                id: "svg",
                group: "images",
                name: "SVG",
                extensions: &["svg", "svgz"],
                params: schema,
                svg_sniff: Some(sniff),
            }),
            false,
        );
    }
    if let Some(catalog) = &pool.catalog {
        for p in &catalog.plugins {
            let remote = Remote {
                pool: pool.clone(),
                id: intern(&p.id),
                group: intern(&p.group),
                name: intern(&p.name),
                extensions: strings(&p.extensions),
                params: Box::leak(p.params.iter().map(param).collect::<Vec<_>>().into_boxed_slice()),
                svg_sniff: None,
            };
            if registry.push_codec(Arc::new(remote), true).is_none() {
                errors.push(format!("cannot register plugin {}", p.id));
            }
        }
    }
    errors
}
