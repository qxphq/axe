//! The exit a signal asks for. SIGINT, SIGTERM and SIGHUP run the cleanup a
//! normal end runs, so no MCP server, background task or scratch directory
//! outlives a session the user killed rather than left. The handler itself
//! only writes one byte to a pipe — the one thing a signal handler may do —
//! and a thread of its own does the work.

use std::sync::atomic::{AtomicI32, Ordering};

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

/// Install the handlers and the thread that calls `exit` with the signal's
/// number when one fires. A pipe that cannot be made leaves the default
/// disposition — the signal kills axe, as it did before.
pub fn install(exit: impl FnOnce(i32) + Send + 'static) {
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
        exit(i32::from(byte));
    });
}
