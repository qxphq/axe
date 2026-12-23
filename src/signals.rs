//! The exit a signal asks for. SIGINT, SIGTERM and SIGHUP run the cleanup a
//! normal end runs, so no MCP server, background task or scratch directory
//! outlives a session the user killed rather than left. The handler itself
//! only writes one byte to a pipe — the one thing a signal handler may do —
//! and a thread of its own records the signal. The work itself runs on the
//! main thread, which owns the terminal; a main loop that cannot reach its
//! check within a moment is left by a hard exit.

use std::sync::atomic::{AtomicI32, Ordering};

/// The signal that asked the process to end, or 0: the loop checks it on
/// every tick, so the terminal is given back on the thread that owns it.
static PENDING: AtomicI32 = AtomicI32::new(0);

/// The pipe's write end, and the only thing the handler touches.
static WAKE: AtomicI32 = AtomicI32::new(-1);

/// Runs on the signal: a one-byte write, nothing that allocates or locks.
extern "C" fn caught(sig: libc::c_int) {
    let fd = WAKE.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let byte = sig as u8;
    // SAFETY: a one-byte write into a pipe axe owns; async-signal-safe.
    unsafe {
        libc::write(fd, (&byte as *const u8).cast(), 1);
    }
}

/// The signal that asked the process to end, or 0 when none did.
pub fn pending() -> i32 {
    PENDING.load(Ordering::SeqCst)
}

/// Install the handlers and the thread that records the signal. A pipe that
/// cannot be made leaves the default disposition — the signal kills axe, as it
/// did before.
pub fn install() {
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `fds` is the two-element array `pipe` fills.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    for fd in fds {
        // The write end must not ride into a child: a server or a command that
        // held it could not be the one to end the session, but a closed pipe
        // means nothing to keep either.
        // SAFETY: `fcntl` on an fd axe just made.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    WAKE.store(fds[1], Ordering::SeqCst);
    // SAFETY: `caught` is a plain C function that does nothing but write.
    unsafe {
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(sig, caught as *const () as libc::sighandler_t);
        }
    }
    let read = fds[0];
    std::thread::spawn(move || {
        let mut byte = 0u8;
        loop {
            // SAFETY: one byte from the pipe's read end into a local.
            let n = unsafe { libc::read(read, (&mut byte as *mut u8).cast(), 1) };
            if n == 1 {
                break;
            }
            if n == 0 {
                return; // the write end is closed: nothing more can arrive
            }
        }
        let sig = i32::from(byte);
        PENDING.store(sig, Ordering::SeqCst);
        // The main loop checks on its next tick; a main thread stuck behind a
        // lock the exit chain wants does not get to hold the process here.
        std::thread::sleep(std::time::Duration::from_secs(2));
        // SAFETY: ends the process at once; the exit chain had its moment.
        unsafe {
            libc::_exit(128 + sig);
        }
    });
}

/// Act on a signal the main thread's loop noticed: the terminal goes back and
/// the exit chain runs here, on the thread that owns both.
pub fn exit_if_requested() {
    let sig = pending();
    if sig == 0 {
        return;
    }
    crate::ui::restore_terminal();
    crate::reap();
    std::process::exit(128 + sig);
}
