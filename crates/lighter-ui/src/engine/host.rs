//! The engine, created on its own thread the first time something needs it (a submission, the
//! compartment, a request from another process), so the window's first pixels never wait for
//! the registry, plugins, `config.toml` and the worker pools.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use lighter_core::paths::Paths;
use lighter_core::session::{Engine, EngineOptions};

/// How the engine starts.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// Config, data and cache folders; `None` = the platform's (`Paths::system`, honouring
    /// `LIGHTER_CONFIG_DIR`, `LIGHTER_DATA_DIR`, `LIGHTER_CACHE_DIR`).
    pub paths: Option<Paths>,
    /// Skip WebAssembly plugins in `<config>/plugins` (tests).
    pub no_plugins: bool,
}

enum State {
    Idle(Config),
    Starting,
    Ready(Engine),
    Failed(String),
}

/// Creates the engine once, on demand, off the calling thread.
pub(crate) struct Host {
    state: Mutex<State>,
    changed: Condvar,
}

impl Host {
    pub(crate) fn new(config: Config) -> Host {
        Host { state: Mutex::new(State::Idle(config)), changed: Condvar::new() }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The engine if it is ready; otherwise starts creating it (once) and returns `None`.
    /// `ready` runs on the creating thread when it finishes, successfully or not.
    pub(crate) fn get_or_start(self: &Arc<Self>, ready: impl FnOnce() + Send + 'static) -> Option<Engine> {
        let mut state = self.lock();
        let config = match &mut *state {
            State::Ready(engine) => return Some(engine.clone()),
            State::Starting | State::Failed(_) => return None,
            State::Idle(config) => std::mem::take(config),
        };
        *state = State::Starting;
        drop(state);
        let host = Arc::clone(self);
        let spawned = std::thread::Builder::new().name("lighter-engine-init".into()).spawn(move || {
            host.create(config);
            ready();
        });
        if let Err(e) = spawned {
            *self.lock() = State::Failed(format!("cannot start Lighter's engine thread: {e}"));
            self.changed.notify_all();
        }
        None
    }

    /// The engine, waiting for it (and starting it) if needed.
    pub(crate) fn wait(self: &Arc<Self>, ready: impl FnOnce() + Send + 'static) -> Result<Engine, String> {
        if let Some(engine) = self.get_or_start(ready) {
            return Ok(engine);
        }
        let mut state = self.lock();
        loop {
            match &*state {
                State::Ready(engine) => return Ok(engine.clone()),
                State::Failed(e) => return Err(e.clone()),
                State::Idle(_) | State::Starting => {
                    state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }

    /// The engine if it is ready, without starting it.
    pub(crate) fn ready(&self) -> Option<Engine> {
        match &*self.lock() {
            State::Ready(engine) => Some(engine.clone()),
            _ => None,
        }
    }

    /// Why the engine could not start, once that is known.
    pub(crate) fn failure(&self) -> Option<String> {
        match &*self.lock() {
            State::Failed(e) => Some(e.clone()),
            _ => None,
        }
    }

    fn create(&self, config: Config) {
        // Each codec crate's `link()` keeps its `inventory` registrations in the executable.
        codec_images::link();
        codec_video::link();
        codec_docs::link();
        codec_audio::link();
        codec_misc::link();
        let started = std::time::Instant::now();
        let result = Engine::new(EngineOptions {
            paths: config.paths,
            load_plugins: !config.no_plugins,
            ..EngineOptions::default()
        });
        let state = match result {
            Ok(engine) => {
                for issue in engine.config_issues() {
                    tracing::warn!("{issue}");
                }
                for e in engine.plugin_errors() {
                    tracing::warn!("plugin {e}");
                }
                tracing::info!(ms = started.elapsed().as_secs_f64() * 1e3, "engine ready");
                State::Ready(engine)
            }
            Err(e) => {
                tracing::error!(%e, "cannot start the engine");
                State::Failed(e.to_string())
            }
        };
        *self.lock() = state;
        self.changed.notify_all();
    }

    /// Stops the pools of an engine that was created.
    pub(crate) fn shutdown(&self) {
        if let State::Ready(engine) = &*self.lock() {
            engine.shutdown();
        }
    }
}
