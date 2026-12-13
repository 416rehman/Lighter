//! The registry (built-in codecs plus WebAssembly plugins) and the engine built on it.
//!
//! The registry comes first because the command line itself is generated from its schema; the
//! engine is started only for commands that compress, undo or serve.

use anyhow::{Context, Result};
use lighter_core::paths::Paths;
use lighter_core::session::{Engine, EngineOptions};
#[cfg(not(feature = "bundled-host"))]
use lighter_registry::PluginOptions;
use lighter_registry::{Registry, SchemaDoc};

use crate::console::Style;

/// Codecs and plugins, loaded before the command line is parsed.
pub struct Loaded {
    pub paths: Paths,
    pub registry: Registry,
    pub schema: SchemaDoc,
    pub plugin_errors: Vec<String>,
}

/// Loads every codec linked into `lighter` and the plugins in `<config>/plugins`.
pub fn load() -> Result<Loaded> {
    // Each codec crate's `link()` keeps its `inventory` registrations in the binary.
    codec_images::link();
    codec_video::link();
    codec_docs::link();
    codec_audio::link();
    codec_misc::link();
    let paths = Paths::system().context("cannot find Lighter's folders")?;
    let mut registry = Registry::builtin();
    #[cfg(feature = "bundled-host")]
    let plugin_errors = lighter_core::codec_host::connect(
        &mut registry,
        &paths,
        codec_images::svg::confidence,
        codec_images::svg::schema(),
    );
    #[cfg(not(feature = "bundled-host"))]
    let options = PluginOptions { cache_dir: Some(paths.plugin_cache_dir()), ..Default::default() };
    #[cfg(not(feature = "bundled-host"))]
    let plugin_errors = registry
        .load_plugins_with(&paths.plugins_dir(), &options)
        .into_iter()
        .map(|e| format!("plugin {}: {}", e.path.display(), e.message))
        .collect();
    let schema = registry.schema();
    Ok(Loaded { paths, registry, schema, plugin_errors })
}

impl Loaded {
    /// Starts the engine (pools, config.toml, codec host services).
    pub fn start(self) -> Result<Started> {
        let Loaded { paths, registry, schema: _, plugin_errors } = self;
        let engine = Engine::new(EngineOptions {
            paths: Some(paths),
            registry: Some(registry),
            load_plugins: false,
            ..Default::default()
        })
        .context("cannot start Lighter")?;
        Ok(Started { engine, plugin_errors })
    }
}

pub struct Started {
    pub engine: Engine,
    pub plugin_errors: Vec<String>,
}

impl Started {
    /// Problems with config.toml and plugins, one line each on stderr (they never stop a run).
    pub fn warn(&self, quiet: bool) {
        if quiet {
            return;
        }
        let style = Style::for_stream(crate::console::stderr_is_terminal(), crate::console::Stream::Stderr);
        for issue in self.engine.config_issues() {
            eprintln_lossy(&style.muted(&format!("lighter: {issue}")));
        }
        for e in &self.plugin_errors {
            eprintln_lossy(&style.muted(&format!("lighter: {e}")));
        }
    }
}

/// Writes a line to stderr, ignoring a closed or missing stream.
pub fn eprintln_lossy(line: &str) {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{line}");
}
