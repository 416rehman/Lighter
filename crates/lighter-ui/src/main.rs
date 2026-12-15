//! Desktop app, with a CPU presenter available throughout GPU startup and recovery.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use lighter_core::config::ShellMode;
use lighter_ipc::Mode;
use lighter_ui::app::{AppEvent, Hooks};
use lighter_ui::engine::{Config, EngineBackend};
use lighter_ui::instance::{self, Claimed, Endpoints, Launch};
use winit::event_loop::EventLoopProxy;

#[cfg(windows)]
mod notification;

fn main() -> anyhow::Result<()> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--codec-host")) {
        return lighter_core::codec_host::serve();
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--pdf-action")) {
        return run_pdf_action();
    }
    if let Some(arg) = std::env::args_os().nth(1) {
        if arg == "--help" || arg == "-h" {
            println!(
                "Lighter desktop {}\n\nUsage: lighter-app [FILE OR DIRECTORY]...\n       lighter-app --from-list FILE\n       lighter-app --self-test [--json]\n\n  -h, --help       Show this help\n  -V, --version    Show the installed version\n      --self-test  Check rendering and report diagnostics without opening a window",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        if arg == "--version" || arg == "-V" {
            println!("lighter-app {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        if arg == "--gpu-probe" {
            return lighter_ui::renderer_state::gpu_probe();
        }
        if arg == "--self-test" {
            return lighter_ui::renderer_state::self_test();
        }
    }
    #[cfg(windows)]
    if notification::forward(std::env::args_os().skip(1))? {
        return Ok(());
    }
    lighter_ui::app::mark("main");
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("LIGHTER_LOG").unwrap_or_else(|_| "warn".into()))
        .with_writer(std::io::stderr)
        .init();
    let launch = launch(std::env::args_os().skip(1));

    // The engine starts when first needed (files to open, the compartment, another process).
    let backend = EngineBackend::new(Config::default());
    let engine = backend.handle();

    // One app per user: a second launch hands its files to the first and exits.
    let mode_engine = engine.clone();
    let default_mode: instance::DefaultMode = Arc::new(move || {
        mode_engine.shell_mode().map(|m| match m {
            ShellMode::App => Mode::Slab,
            ShellMode::Background => Mode::Instant,
        })
    });
    let instance = match Endpoints::from_env() {
        Ok(endpoints) => match instance::claim(&launch, endpoints, default_mode) {
            Claimed::Forwarded => return Ok(()),
            Claimed::Instance(instance) => Some(instance),
        },
        Err(e) => {
            tracing::warn!(%e, "running without single-instance handling");
            None
        }
    };

    let paths = match launch {
        Launch::Open(paths) => paths,
        Launch::List(list) => instance::read_list(&list).unwrap_or_else(|e| {
            tracing::warn!(%e, "cannot read the list file");
            Vec::new()
        }),
        Launch::Focus => Vec::new(),
    };
    if !paths.is_empty() {
        engine.prepare();
    }

    let work_area = engine.clone();
    let connector = instance.as_ref().map(instance::Instance::connector);
    let hooks = Hooks {
        work_area: Some(Box::new(move |w, h| work_area.set_work_area(w, h))),
        proxy: connector.map(|c| -> Box<dyn FnOnce(EventLoopProxy<AppEvent>)> {
            Box::new(move |proxy| c.connect(move |r| proxy.send_event(AppEvent::Remote(r)).is_ok()))
        }),
    };
    let result = lighter_ui::app::run_with(Box::new(backend), paths, hooks);
    if let Some(instance) = instance {
        instance.shutdown();
    }
    if let Err(error) = result {
        let message =
            format!("Lighter could not open a window. {error}\n\nThe lighter command works without a window.");
        eprintln!("{message}");
        #[cfg(any(windows, target_os = "macos"))]
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("Lighter")
            .set_description(&message)
            .show();
        std::process::exit(2);
    }
    Ok(())
}

/// What the command line asks for: files and folders ("Open with", a drop onto the
/// executable, `lighter app`), `--from-list <file>`, or nothing.
fn launch(args: impl Iterator<Item = OsString>) -> Launch {
    let mut paths = Vec::new();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        if arg == "--from-list" {
            if let Some(list) = args.next() {
                return Launch::List(absolute(PathBuf::from(list)));
            }
            continue;
        }
        let path = PathBuf::from(arg);
        if path.exists() {
            paths.push(absolute(path));
        }
    }
    if paths.is_empty() { Launch::Focus } else { Launch::Open(paths) }
}

/// Another process resolves the paths, from its own working directory.
fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

fn run_pdf_action() -> anyhow::Result<()> {
    use lighter_ipc::pdf_action::{Reply as PdfActionResult, Request as PdfAction};
    use std::io::Write as _;

    struct Reporter(bool);
    impl lighter_plugin_sdk::ProgressSink for Reporter {
        fn progress(&self, percent: u8) {
            if self.0 {
                let mut out = std::io::stdout().lock();
                let _ = serde_json::to_writer(&mut out, &PdfActionResult::Progress { progress: percent });
                let _ = out.flush();
            }
        }
        fn is_cancelled(&self) -> bool {
            false
        }
    }

    let request: PdfAction = serde_json::from_reader(std::io::stdin().lock())?;
    let outcome = match request {
        PdfAction::CombinePdf { images, output } => {
            codec_docs::pdf::pages::write_images_pdf(&images, &output, &lighter_plugin_sdk::NullSink).map(|p| vec![p])
        }
        PdfAction::PdfToImages { pdf, out_dir, jpeg, dpi, progress, preview_page } => {
            let engine = lighter_core::session::Engine::new(lighter_core::session::EngineOptions {
                load_plugins: false,
                ..Default::default()
            })?;
            let host = engine.host_services();
            use codec_docs::pdf::render::{self, ImageFormat};
            let sink = Reporter(progress);
            if let Some(page) = preview_page {
                render::preview_page(host.as_ref(), &sink, &pdf, &out_dir, page)
            } else {
                let format = if jpeg { ImageFormat::Jpeg } else { ImageFormat::Png };
                render::pdf_to_images(host.as_ref(), &sink, &pdf, &out_dir, format, dpi)
            }
        }
    };
    let reply = match outcome {
        Ok(ok) => PdfActionResult::Ok { ok },
        Err(e) => PdfActionResult::Err { err: e.to_string() },
    };
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, &reply)?;
    out.flush()?;
    Ok(())
}
