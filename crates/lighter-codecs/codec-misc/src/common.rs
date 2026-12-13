//! Plumbing shared by the misc codecs: spill-to-disk outputs, already-optimal answers, progress and
//! cancellation through `io::Read`, error mapping and content digests.

use std::borrow::Cow;
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::path::Path;
use std::sync::Arc;

use lighter_plugin_sdk::host::{host, with_host};
use lighter_plugin_sdk::{CodecError, InputSource, OutputMeta, ProgressSink, ResolvedConfig, bytesize};
use tempfile::NamedTempFile;

pub(crate) const KIB: u64 = 1 << 10;
pub(crate) const MIB: u64 = 1 << 20;
pub(crate) const GIB: u64 = 1 << 30;

/// Results up to this size are built in memory; larger ones are written to the job's scratch
/// directory so a multi-gigabyte archive never needs its size in RAM.
const MEMORY_OUTPUT_LIMIT: u64 = 256 * MIB;

/// How often streaming readers poll for cancellation and report progress.
const POLL_EVERY: u64 = 4 * MIB;

/// Fails with `Cancelled` once the user or scheduler cancelled the job.
pub(crate) fn check_cancelled(sink: &dyn ProgressSink) -> Result<(), CodecError> {
    if sink.is_cancelled() { Err(CodecError::Cancelled) } else { Ok(()) }
}

/// Carries a `CodecError` through `io::Read`/`io::Write` adapters.
pub(crate) fn to_io(error: CodecError) -> io::Error {
    io::Error::other(error)
}

/// Inverse of [`to_io`]; plain I/O errors map through the SDK's `From<io::Error>`.
pub(crate) fn from_io(error: io::Error) -> CodecError {
    if let Some(inner) = error.get_ref().and_then(|e| e.downcast_ref::<CodecError>()) {
        return inner.clone();
    }
    CodecError::from(error)
}

pub(crate) fn corrupt(message: impl Into<String>) -> CodecError {
    CodecError::Corrupt(message.into())
}

pub(crate) fn limit(message: impl Into<String>) -> CodecError {
    CodecError::LimitExceeded(message.into())
}

/// The whole input in memory, refusing inputs above `max` with an actionable message.
pub(crate) fn read_input<'a>(input: &'a InputSource, max: u64, what: &str) -> Result<Cow<'a, [u8]>, CodecError> {
    if input.len() > max {
        return Err(limit(format!(
            "{what} is {}; files above {} are not processed in memory",
            bytesize::format_si(input.len()),
            bytesize::format_si(max)
        )));
    }
    input.read_all(max).map_err(CodecError::from)
}

/// A buffered, seekable reader over the input.
pub(crate) fn open_input(input: &InputSource) -> Result<BufReader<impl Read + Seek + Send>, CodecError> {
    Ok(BufReader::with_capacity(256 * KIB as usize, input.open()?))
}

/// Runs `job` on a pool of the job's `__threads` threads. Zopfli's parallel
/// block parse and the ZIP codec's entry batches use whatever rayon pool they run on; without
/// this they would spread over the core's whole compute pool, well past this job's share. The
/// pool's threads see the caller's host, so embedded media sent from them reach the services of
/// the engine running this job.
pub(crate) fn within_thread_budget<R: Send>(
    config: &ResolvedConfig,
    job: impl FnOnce() -> Result<R, CodecError> + Send,
) -> Result<R, CodecError> {
    let caller = host();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(config.thread_budget().max(1))
        .thread_name(|i| format!("lighter-misc-{i}"))
        .spawn_handler(move |thread| {
            let host = Arc::clone(&caller);
            let mut builder = std::thread::Builder::new();
            if let Some(name) = thread.name() {
                builder = builder.name(name.to_owned());
            }
            if let Some(size) = thread.stack_size() {
                builder = builder.stack_size(size);
            }
            builder.spawn(move || with_host(host, || thread.run()))?;
            Ok(())
        })
        .build()
        .map_err(|e| CodecError::Other(format!("could not start the compression threads: {e}")))?;
    pool.install(job)
}

/// The answer when the input is already as small as this codec can make it, or must stay as it
/// is (a signature or index covers its bytes). The core reports the file Optimal and keeps the
/// original; nothing is copied. `why` is logged.
pub(crate) fn already_optimal(why: impl Into<String>) -> CodecError {
    CodecError::AlreadyOptimal(why.into())
}

/// A result being written: in memory when small, in a scratch temp file otherwise.
pub(crate) struct Output {
    sink: OutputSink,
    len: u64,
}

enum OutputSink {
    Memory(Vec<u8>),
    File(BufWriter<NamedTempFile>),
}

impl Output {
    /// `size_hint` is the expected output size (usually the input size).
    pub(crate) fn new(scratch: &Path, size_hint: u64) -> Result<Self, CodecError> {
        if size_hint <= MEMORY_OUTPUT_LIMIT {
            return Ok(Self::memory(size_hint as usize));
        }
        let file = tempfile::Builder::new().prefix(".lighter-out-").tempfile_in(scratch)?;
        Ok(Self { sink: OutputSink::File(BufWriter::with_capacity(MIB as usize, file)), len: 0 })
    }

    pub(crate) fn memory(capacity: usize) -> Self {
        Self { sink: OutputSink::Memory(Vec::with_capacity(capacity)), len: 0 }
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    pub(crate) fn finish(self) -> Result<Finished, CodecError> {
        match self.sink {
            OutputSink::Memory(bytes) => Ok(Finished::Memory(bytes)),
            OutputSink::File(writer) => {
                let file = writer.into_inner().map_err(|e| CodecError::from(e.into_error()))?;
                file.as_file().sync_data().ok();
                Ok(Finished::File(file, self.len))
            }
        }
    }
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = match &mut self.sink {
            OutputSink::Memory(bytes) => {
                bytes.extend_from_slice(buf);
                buf.len()
            }
            OutputSink::File(writer) => writer.write(buf)?,
        };
        self.len += n as u64;
        Ok(n)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match &mut self.sink {
            OutputSink::Memory(bytes) => bytes.extend_from_slice(buf),
            OutputSink::File(writer) => writer.write_all(buf)?,
        }
        self.len += buf.len() as u64;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.sink {
            OutputSink::Memory(_) => Ok(()),
            OutputSink::File(writer) => writer.flush(),
        }
    }
}

/// A complete result, readable for verification before it is handed to the core.
pub(crate) enum Finished {
    Memory(Vec<u8>),
    File(NamedTempFile, u64),
}

impl Finished {
    pub(crate) fn len(&self) -> u64 {
        match self {
            Finished::Memory(bytes) => bytes.len() as u64,
            Finished::File(_, len) => *len,
        }
    }

    /// A fresh reader from the first byte.
    pub(crate) fn reader(&self) -> Result<Box<dyn Read + '_>, CodecError> {
        Ok(match self {
            Finished::Memory(bytes) => Box::new(bytes.as_slice()),
            Finished::File(file, _) => Box::new(BufReader::with_capacity(MIB as usize, file.reopen()?)),
        })
    }

    pub(crate) fn into_meta(self, extension: impl Into<String>) -> Result<OutputMeta, CodecError> {
        match self {
            Finished::Memory(bytes) => Ok(OutputMeta::bytes(bytes, extension)),
            Finished::File(file, _) => {
                let (_, path) = file.keep().map_err(|e| CodecError::from(e.error))?;
                Ok(OutputMeta::file(path, extension))
            }
        }
    }
}

/// Reports progress in `[lo, hi]` while bytes stream through and polls for cancellation.
pub(crate) struct Tracked<'a, R> {
    inner: R,
    sink: &'a dyn ProgressSink,
    done: u64,
    total: u64,
    next_poll: u64,
    lo: u8,
    hi: u8,
}

impl<'a, R> Tracked<'a, R> {
    pub(crate) fn new(inner: R, sink: &'a dyn ProgressSink, total: u64, lo: u8, hi: u8) -> Self {
        Self { inner, sink, done: 0, total: total.max(1), next_poll: POLL_EVERY, lo, hi }
    }

    fn advance(&mut self, n: usize) -> io::Result<()> {
        self.done += n as u64;
        if self.done >= self.next_poll {
            self.next_poll = self.done + POLL_EVERY;
            if self.sink.is_cancelled() {
                return Err(to_io(CodecError::Cancelled));
            }
            let span = u64::from(self.hi.saturating_sub(self.lo));
            let pct = u64::from(self.lo) + span * self.done.min(self.total) / self.total;
            self.sink.progress(pct as u8);
        }
        Ok(())
    }
}

impl<R: Read> Read for Tracked<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.advance(n)?;
        Ok(n)
    }
}

impl<W: Write> Write for Tracked<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.advance(n)?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Content digest used to prove a recompressed stream decodes to the original bytes.
#[derive(Clone)]
pub(crate) struct Digest {
    hasher: twox_hash::XxHash3_128,
    len: u64,
}

impl Default for Digest {
    fn default() -> Self {
        Self { hasher: twox_hash::XxHash3_128::new(), len: 0 }
    }
}

impl Digest {
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.hasher.write(bytes);
        self.len += bytes.len() as u64;
    }

    pub(crate) fn finish(&self) -> (u128, u64) {
        (self.hasher.finish_128(), self.len)
    }
}

/// Hashes everything written through it and forwards it.
pub(crate) struct DigestWrite<W> {
    pub(crate) inner: W,
    pub(crate) digest: Digest,
}

impl<W: Write> Write for DigestWrite<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.digest.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Digest of everything `reader` yields.
pub(crate) fn digest_reader(mut reader: impl Read) -> Result<(u128, u64), CodecError> {
    let mut digest = Digest::default();
    let mut buf = vec![0u8; 256 * KIB as usize];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(from_io(e)),
        };
        digest.update(&buf[..n]);
    }
    Ok(digest.finish())
}

/// Adds a note when the user asked for a size a lossless codec cannot reach.
pub(crate) fn note_target(meta: OutputMeta, config: &ResolvedConfig, out_len: u64) -> OutputMeta {
    match config.max_size() {
        Some(target) if out_len > target => meta.with_note("target not reachable: this format is optimized losslessly"),
        _ => meta,
    }
}

/// Lowercase ASCII extension of a file name (`a.TAR.gz` → `gz`).
pub(crate) fn extension_of(name: &str) -> String {
    Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// `skip_bom_and_ws` for sniffers: index of the first byte after a UTF-8 BOM and ASCII whitespace.
pub(crate) fn skip_bom_ws(header: &[u8]) -> usize {
    let mut i = if header.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
    while i < header.len() && matches!(header[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

#[cfg(test)]
pub(crate) mod testing {
    use std::collections::HashSet;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::thread::ThreadId;

    use lighter_plugin_sdk::ProgressSink;

    /// Records progress and cancels on request.
    #[derive(Default)]
    pub(crate) struct TestSink {
        pub(crate) cancel: AtomicBool,
        pub(crate) last: AtomicU8,
    }

    impl ProgressSink for TestSink {
        fn progress(&self, percent: u8) {
            self.last.store(percent, Ordering::Relaxed);
        }

        fn is_cancelled(&self) -> bool {
            self.cancel.load(Ordering::Relaxed)
        }
    }

    pub(crate) fn cancelled_sink() -> TestSink {
        TestSink { cancel: AtomicBool::new(true), last: AtomicU8::new(0) }
    }

    /// Records every thread that polls for cancellation, as each ZIP entry and each Zopfli
    /// block parse does.
    #[derive(Default)]
    pub(crate) struct ThreadSink(Mutex<HashSet<ThreadId>>);

    impl ThreadSink {
        /// At least one and at most `threads` threads did the work, none of them the caller.
        pub(crate) fn assert_within(&self, threads: usize) {
            let seen = self.0.lock().unwrap();
            assert!(
                !seen.is_empty() && seen.len() <= threads,
                "{threads} thread budget, {} threads worked",
                seen.len()
            );
            assert!(!seen.contains(&std::thread::current().id()), "the work runs on the job's own pool");
        }
    }

    impl ProgressSink for ThreadSink {
        fn progress(&self, _: u8) {}

        fn is_cancelled(&self) -> bool {
            self.0.lock().unwrap().insert(std::thread::current().id());
            false
        }
    }
}
