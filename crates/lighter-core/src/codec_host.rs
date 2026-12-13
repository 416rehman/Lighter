//! The installed CLI shares the SVG renderer and Wasmtime with the app. The child
//! uses anonymous pipes only and starts neither a window nor the single-instance server.
//! Native codecs are never accepted here. They still go through the OS sandbox.

use std::io::{Read, Write};

use anyhow::{Result, ensure};
use lighter_plugin_sdk::{InputSource, OutputData, ParamKind, Preview, ProgressSink};
use lighter_registry::{PluginOptions, Registry};
use serde::{Deserialize, Serialize};

use crate::paths::Paths;
use crate::worker_protocol::{self as wire, FrameKind, Request};

#[cfg(feature = "codec-client")]
mod client;
#[cfg(feature = "codec-client")]
pub use client::connect;

const LIMIT: u64 = 512 << 20;
const MAX_DESCRIPTION: usize = 8 << 20;

#[derive(Serialize, Deserialize, PartialEq)]
struct Catalog {
    version: String,
    plugins: Vec<Description>,
    errors: Vec<String>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Description {
    id: String,
    group: String,
    name: String,
    extensions: Vec<String>,
    params: Vec<(String, String, String, Kind)>,
}

#[derive(Serialize, Deserialize, PartialEq)]
enum Kind {
    Enum(Vec<String>, usize),
    Number(f64, f64, f64, f64, String),
    ByteSize(Option<u64>),
    Bool(bool),
}

#[derive(Serialize, Deserialize)]
enum Call {
    Sniff(String, usize),
    Compress(Request),
}

fn send(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= MAX_DESCRIPTION, "codec host message too long");
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(&bytes)?;
    Ok(())
}

fn receive<T: serde::de::DeserializeOwned>(input: &mut impl Read) -> Result<T> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    ensure!(len <= MAX_DESCRIPTION, "invalid codec host message length");
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}

impl From<ParamKind> for Kind {
    fn from(kind: ParamKind) -> Self {
        match kind {
            ParamKind::Enum { options, default_idx } => {
                Self::Enum(options.iter().map(|s| s.to_string()).collect(), default_idx)
            }
            ParamKind::Number { min, max, step, default, unit } => {
                Self::Number(min, max, step, default, unit.to_owned())
            }
            ParamKind::ByteSize { default } => Self::ByteSize(default),
            ParamKind::Bool { default } => Self::Bool(default),
        }
    }
}

fn discover(registry: &mut Registry, paths: &Paths) -> Catalog {
    let options = PluginOptions { cache_dir: Some(paths.plugin_cache_dir()), ..Default::default() };
    let errors =
        registry.load_plugins_with(&paths.plugins_dir(), &options).into_iter().map(|e| e.to_string()).collect();
    let plugins = registry
        .codecs()
        .iter()
        .filter(|c| c.external)
        .map(|c| {
            let p = &c.plugin;
            Description {
                id: p.id().to_owned(),
                group: p.group_id().to_owned(),
                name: p.display_name().to_owned(),
                extensions: p.extensions().iter().map(|s| s.to_string()).collect(),
                params: p
                    .config_schema()
                    .iter()
                    .map(|d| (d.key.to_owned(), d.label.to_owned(), d.help.to_owned(), d.kind.into()))
                    .collect(),
            }
        })
        .collect();
    Catalog { version: env!("CARGO_PKG_VERSION").to_owned(), plugins, errors }
}

struct Sink;
impl ProgressSink for Sink {
    fn progress(&self, percent: u8) {
        let _ = wire::write_progress(&mut std::io::stdout().lock(), percent.min(100));
    }
    fn preview(&self, preview: Preview<'_>) {
        if let Preview::Rgba { width, height, pixels } = preview
            && let (Ok(w), Ok(h)) = (width.try_into(), height.try_into())
        {
            let _ = wire::write_preview(&mut std::io::stdout().lock(), w, h, pixels);
        }
    }
    fn log(&self, message: &str) {
        let _ = wire::write_log(&mut std::io::stdout().lock(), message);
    }
}

/// Run before logging, graphics initialization and application startup.
pub fn serve() -> Result<()> {
    use std::io::BufRead;
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout();
    let mut registry = Registry::builtin();
    let catalog = discover(&mut registry, &Paths::system()?);
    send(&mut output, &catalog)?;
    output.flush()?;
    while !input.fill_buf()?.is_empty() {
        match receive(&mut input)? {
            Call::Sniff(id, len) => {
                ensure!(len <= lighter_plugin_sdk::SNIFF_LEN, "oversized sniff header");
                let codec = registry
                    .codec_by_id(&id)
                    .filter(|c| c.external)
                    .ok_or_else(|| anyhow::anyhow!("unknown plugin"))?;
                let mut data = [0; lighter_plugin_sdk::SNIFF_LEN];
                input.read_exact(&mut data[..len])?;
                output.write_all(&[codec.plugin.sniff(&data[..len])])?;
            }
            Call::Compress(request) => {
                ensure!(request.len <= LIMIT, "input exceeds codec host limit");
                let codec = registry
                    .codec_by_id(&request.codec)
                    .filter(|c| c.external || c.plugin.id() == "svg")
                    .ok_or_else(|| anyhow::anyhow!("unsupported host codec"))?;
                let config = request.resolved_config()?;
                let mut data = vec![0; request.len as usize];
                input.read_exact(&mut data)?;
                let source = InputSource::from_bytes(request.name, data, "");
                match codec.plugin.compress(&source, &config, &Sink) {
                    Ok(meta) => {
                        let OutputData::Bytes(bytes) = &meta.data else { anyhow::bail!("expected in-memory result") };
                        wire::write_output_meta(
                            &mut output,
                            &wire::OutputHeader::from_meta(&meta, bytes.len() as u64),
                        )?;
                        wire::write_chunks(&mut output, FrameKind::OutputChunk, bytes)?;
                        wire::write_frame(&mut output, FrameKind::OutputEnd, &[])?;
                    }
                    Err(error) => wire::write_error(&mut output, &error)?,
                }
            }
        }
        output.flush()?;
    }
    Ok(())
}
