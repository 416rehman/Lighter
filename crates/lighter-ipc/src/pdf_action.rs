//! A single PDF operation in the bundled desktop executable, without a window.
//! The CLI uses the bundled codecs here. Windows also keeps the native PDF
//! renderer's D3D11 device out of the desktop's D3D12 process.

use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "action")]
pub enum Request {
    #[serde(rename = "combine_pdf")]
    CombinePdf { images: Vec<PathBuf>, output: PathBuf },
    #[serde(rename = "pdf_to_images")]
    PdfToImages {
        pdf: PathBuf,
        out_dir: PathBuf,
        jpeg: bool,
        dpi: u32,
        #[serde(default)]
        progress: bool,
        /// One-based page number for a bounded UI preview, independent of export DPI.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview_page: Option<u32>,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum Reply {
    Ok { ok: Vec<PathBuf> },
    Err { err: String },
    Progress { progress: u8 },
}

impl Request {
    pub fn invoke(
        &self,
        exe: &Path,
        progress: impl Fn(u8) + Send,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<PathBuf>, String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        let mut command = Command::new(exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let mut child = command
            .arg("--pdf-action")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("starting {}: {e}", exe.display()))?;
        let mut stdin = child.stdin.take().expect("piped input");
        if let Err(e) = stdin.write_all(&bytes) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.to_string());
        }
        drop(stdin);
        // Drain the reply while watching for cancellation. A long list of
        // rendered pages can be larger than the capacity of a pipe.
        let stdout = child.stdout.take().expect("piped output");
        std::thread::scope(|scope| {
            let read = scope.spawn(move || {
                let messages = serde_json::Deserializer::from_reader(BufReader::new(stdout)).into_iter::<Reply>();
                for reply in messages {
                    match reply.map_err(|e| format!("Invalid PDF reply: {e}"))? {
                        Reply::Progress { progress: percent } => progress(percent),
                        Reply::Ok { ok } => return Ok(ok),
                        Reply::Err { err } => return Err(err),
                    }
                }
                Err("PDF renderer returned no output".into())
            });
            let stderr = child.stderr.take().expect("piped diagnostics");
            let diagnostics = scope.spawn(move || std::io::read_to_string(stderr).unwrap_or_default());
            while !read.is_finished() {
                if cancelled() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("Cancelled".into());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let status = child.wait().map_err(|e| e.to_string())?;
            if !status.success() {
                let err = diagnostics.join().unwrap_or_default();
                return Err(if err.trim().is_empty() {
                    format!("{} exited with {status}", exe.display())
                } else {
                    err
                });
            }
            read.join().map_err(|_| "Cannot read PDF reply".to_owned())?
        })
    }
}
