//! Lets the host save its sessions when it is asked to stop with SIGTERM or
//! SIGINT, rather than dying with them half written.
//!
//! A signal handler may only do async-signal-safe work, so the handler here
//! writes the signal's number to a pipe and nothing else (the classic
//! self-pipe). A thread reads the pipe and does the real work.
//!
//! Only the first signal is caught: the handler is reset when it runs
//! (`SA_RESETHAND`), and [`restore_defaults`] resets the other one, so a
//! second SIGTERM or SIGINT ends a host that is stuck on its way out.

use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, Ordering};

/// The pipe end the handler writes to; -1 until [`watch`] sets it.
static PIPE: AtomicI32 = AtomicI32::new(-1);

/// The signals that ask the host to stop.
const SIGNALS: [libc::c_int; 2] = [libc::SIGTERM, libc::SIGINT];

extern "C" fn on_signal(signal: libc::c_int) {
    let errno = errno_location();
    // SAFETY: `errno_location` points at this thread's errno, which the
    // handler restores so the code it interrupted sees its own value.
    let saved = unsafe { *errno };
    let byte = signal as u8;
    // SAFETY: write is async-signal-safe, and the pipe end is non-blocking,
    // so a full pipe drops the byte instead of blocking the handler.
    unsafe {
        libc::write(PIPE.load(Ordering::Acquire), (&raw const byte).cast(), 1);
        *errno = saved;
    }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__error() }
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__errno_location() }
}

/// Delivers the stop signals the process receives.
pub struct Signals(File);

impl Signals {
    /// Blocks until SIGTERM or SIGINT arrives and returns it, or `None` if
    /// the pipe cannot be read.
    pub fn wait(mut self) -> Option<libc::c_int> {
        let mut byte = [0u8];
        loop {
            match self.0.read(&mut byte) {
                Ok(1) => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                _ => return None,
            }
        }
        Some(if libc::c_int::from(byte[0]) == libc::SIGINT {
            libc::SIGINT
        } else {
            libc::SIGTERM
        })
    }
}

/// The name of a signal [`Signals::wait`] returns.
pub fn name(signal: libc::c_int) -> &'static str {
    if signal == libc::SIGINT {
        "SIGINT"
    } else {
        "SIGTERM"
    }
}

/// Starts catching SIGTERM and SIGINT. Call it once, from the host only.
pub fn watch() -> io::Result<Signals> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` has room for the two descriptors pipe writes.
    check(unsafe { libc::pipe(fds.as_mut_ptr()) })?;
    // SAFETY: pipe just made both descriptors and nothing else owns them;
    // they are closed if anything below fails.
    let (reader, writer) = unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // SAFETY: plain fcntl calls on descriptors this function owns.
    unsafe {
        check(libc::fcntl(reader.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC))?;
        check(libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC))?;
        check(libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK))?;
    }
    // The write end stays open for the life of the process: the handler uses it.
    PIPE.store(writer.into_raw_fd(), Ordering::Release);
    for signal in SIGNALS {
        // SAFETY: a zeroed sigaction is a valid starting value; the handler
        // only does async-signal-safe work. SA_RESTART keeps the reads it
        // interrupts (stdin, the control socket) from failing with EINTR;
        // SA_RESETHAND gives the next such signal its default action.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
            libc::sigemptyset(&mut action.sa_mask);
            check(libc::sigaction(signal, &action, std::ptr::null_mut()))?;
        }
    }
    Ok(Signals(reader))
}

/// Gives SIGTERM and SIGINT their default action again: they end the process.
pub fn restore_defaults() {
    for signal in SIGNALS {
        // SAFETY: SIG_DFL is always a valid disposition for these signals.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
        }
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
