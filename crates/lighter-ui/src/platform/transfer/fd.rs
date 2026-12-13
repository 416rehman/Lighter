//! File-descriptor plumbing shared by the X11 and Wayland transfer threads: a wake-up pipe,
//! `poll`, and bounded reads and writes of the pipes Wayland data moves through.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use super::{MAX_CLIPBOARD_BYTES, TransferError};

/// A non-blocking close-on-exec pipe: (read end, write end).
pub fn pipe() -> Result<(OwnedFd, OwnedFd), TransferError> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: pipe2 fills both descriptors on success; each is then owned exactly once.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) != 0 {
            return Err(TransferError::Os(format!("cannot create a pipe: {}", std::io::Error::last_os_error())));
        }
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

/// Waits until one of `fds` is readable (or closed) or `timeout` passes; says which are.
pub fn wait(fds: &[RawFd], timeout: Option<Duration>) -> Vec<bool> {
    poll(fds, libc::POLLIN, timeout)
}

fn poll(fds: &[RawFd], events: libc::c_short, timeout: Option<Duration>) -> Vec<bool> {
    let mut polls: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events, revents: 0 }).collect();
    // Rounded up, so a deadline a fraction of a millisecond away does not spin.
    let ms = timeout.map_or(-1, |t| t.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32);
    // SAFETY: `polls` is a live array of `polls.len()` entries.
    let n = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, ms) };
    polls.iter().map(|p| n > 0 && p.revents != 0).collect()
}

/// Wakes a thread waiting on the read end of `pipe`.
pub fn notify(pipe: &OwnedFd) {
    // SAFETY: a one-byte write from a live buffer; a full pipe already wakes the reader.
    unsafe { libc::write(pipe.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
}

/// Empties a non-blocking wake-up pipe.
pub fn drain(pipe: &OwnedFd) {
    let mut buf = [0u8; 64];
    // SAFETY: reads into a live buffer until the non-blocking pipe is empty.
    while unsafe { libc::read(pipe.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

fn set_nonblocking(fd: &OwnedFd) {
    // SAFETY: fcntl on a descriptor this function borrows.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// Everything written to `fd` until the writer closes it. Fails when the writer goes quiet
/// for `idle` or sends more than [`MAX_CLIPBOARD_BYTES`].
pub fn read_all(fd: &OwnedFd, idle: Duration) -> Result<Vec<u8>, TransferError> {
    set_nonblocking(fd);
    let mut data = Vec::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut deadline = Instant::now() + idle;
    loop {
        // SAFETY: reads into a live buffer of `buf.len()` bytes.
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            if data.len() + n as usize > MAX_CLIPBOARD_BYTES {
                return Err(TransferError::TooLarge);
            }
            data.extend_from_slice(&buf[..n as usize]);
            deadline = Instant::now() + idle;
            continue;
        }
        if n == 0 {
            return Ok(data);
        }
        let err = std::io::Error::last_os_error();
        match err.kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock => {}
            _ => return Err(TransferError::Os(format!("reading the clipboard failed: {err}"))),
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(TransferError::Timeout);
        }
        wait(&[fd.as_raw_fd()], Some(deadline - now));
    }
}

/// Writes `data` to `fd` and closes it. Gives up when the reader stops reading for `idle` or
/// closes its end (the Rust runtime ignores SIGPIPE, so that is an `EPIPE` error).
pub fn write_all(fd: OwnedFd, data: &[u8], idle: Duration) -> std::io::Result<()> {
    set_nonblocking(&fd);
    let mut rest = data;
    let mut deadline = Instant::now() + idle;
    while !rest.is_empty() {
        // SAFETY: writes from a live slice of `rest.len()` bytes.
        let n = unsafe { libc::write(fd.as_raw_fd(), rest.as_ptr().cast(), rest.len()) };
        if n > 0 {
            rest = &rest[n as usize..];
            deadline = Instant::now() + idle;
            continue;
        }
        let err = std::io::Error::last_os_error();
        match err.kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock => {}
            _ => return Err(err),
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        poll(&[fd.as_raw_fd()], libc::POLLOUT, Some(deadline - now));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_data_through_a_pipe() {
        let (r, w) = pipe().unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let sent = data.clone();
        let writer = std::thread::spawn(move || write_all(w, &sent, Duration::from_secs(5)));
        assert_eq!(read_all(&r, Duration::from_secs(5)).unwrap(), data);
        writer.join().unwrap().unwrap();
    }

    #[test]
    fn a_silent_writer_times_out() {
        let (r, w) = pipe().unwrap();
        let started = Instant::now();
        assert!(matches!(read_all(&r, Duration::from_millis(50)), Err(TransferError::Timeout)));
        assert!(started.elapsed() >= Duration::from_millis(50));
        drop(w);
    }

    #[test]
    fn wakes_a_waiter() {
        let (r, w) = pipe().unwrap();
        assert_eq!(wait(&[r.as_raw_fd()], Some(Duration::ZERO)), [false]);
        notify(&w);
        assert_eq!(wait(&[r.as_raw_fd()], Some(Duration::from_secs(1))), [true]);
        drain(&r);
        assert_eq!(wait(&[r.as_raw_fd()], Some(Duration::ZERO)), [false]);
    }
}
