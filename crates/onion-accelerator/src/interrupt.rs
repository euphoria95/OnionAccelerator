//! Ctrl-C and SIGTERM for the whole program: one handler, and one place that decides what
//! they mean.
//!
//! The reference has no such thing. Its crawl installs asyncio handlers for the length of a
//! run, the farm's supervisor notes them, and everything else dies on Ctrl-C with a traceback.
//! Here the binary installs one handler at start-up, and whoever wants to stop cleanly
//! [`hold`]s a stopper for as long as it runs. With none held, Ctrl-C prints `interrupted`
//! and exits 130, as the binary always has, and SIGTERM ends the process as it would with no
//! handler at all.
//!
//! The C handler only writes the signal number into a pipe, which is all a signal handler may
//! safely do. A thread reads the pipe and runs the stopper there, where locks and logging are
//! allowed. Stoppers are called one signal at a time, and each run decides for itself what a
//! second signal means: a crawl ignores it, as the reference's does.

use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once};

/// What a held run does on a signal. Gets the signal number.
pub type Stopper = Arc<dyn Fn(i32) + Send + Sync>;

static HOLDS: Mutex<Vec<(u64, Stopper)>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static INSTALL: Once = Once::new();

/// Keeps a stopper registered. Dropping it unregisters the stopper.
pub struct Hold(u64);

impl Drop for Hold {
    fn drop(&mut self) {
        holds().retain(|(id, _)| *id != self.0);
    }
}

fn holds() -> MutexGuard<'static, Vec<(u64, Stopper)>> {
    // A stopper that panicked leaves the list as it was; carry on rather than lose Ctrl-C.
    HOLDS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Register `stop` for signals until the returned guard is dropped. The most recent hold
/// gets the signal; an older one takes over again when the newer one is dropped.
pub fn hold(stop: impl Fn(i32) + Send + Sync + 'static) -> Hold {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    holds().push((id, Arc::new(stop)));
    Hold(id)
}

/// The reference's name for a signal, as it appears in stop reasons and logs.
pub fn name(sig: i32) -> &'static str {
    match sig {
        libc::SIGINT => "SIGINT",
        libc::SIGTERM => "SIGTERM",
        _ => "signal",
    }
}

/// What a signal means right now: the newest hold's stopper, or the binary's own default.
pub fn dispatch(sig: i32) {
    // Cloned out, so the stopper runs without the list locked: it may take a while, and a
    // second signal must still be able to arrive.
    let top = holds().last().map(|(_, stop)| Arc::clone(stop));
    match top {
        Some(stop) => stop(sig),
        None if sig == libc::SIGINT => {
            eprintln!("\ninterrupted");
            std::process::exit(130);
        }
        None => {
            // Nothing of ours wants it: do what the kernel would have done without a handler.
            // SAFETY: restoring the default disposition and re-raising is the standard way to
            // die by a signal.
            unsafe {
                libc::signal(sig, libc::SIG_DFL);
                libc::raise(sig);
            }
        }
    }
}

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = WRITE_FD.load(Ordering::Relaxed);
    let byte = sig as u8;
    // SAFETY: write(2) is async-signal-safe. A full pipe drops the signal, which is the most a
    // handler can do about it.
    unsafe {
        libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
    }
}

/// Install the SIGINT and SIGTERM handler and the thread that runs them. Once per process;
/// later calls do nothing. Without it the signals keep their default meaning.
pub fn install() {
    INSTALL.call_once(|| {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: pipe2 writes two descriptors into the array it is given.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return;
        }
        let read_fd = fds[0];
        WRITE_FD.store(fds[1], Ordering::Relaxed);
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        for sig in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: installing a handler that only writes to a pipe.
            unsafe { libc::signal(sig, handler) };
        }
        let _ = std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || loop {
                let mut byte = 0u8;
                // SAFETY: reads one byte into a local.
                let n =
                    unsafe { libc::read(read_fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
                if n == 1 {
                    dispatch(i32::from(byte));
                } else if n < 0
                    && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                {
                    continue;
                } else {
                    return;
                }
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test, not several: the holds are process-wide and the tests of one binary share them.
    #[test]
    fn the_newest_hold_gets_the_signal_and_an_older_one_takes_over_when_it_goes() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = |tag: &'static str| {
            let seen = Arc::clone(&seen);
            move |sig: i32| seen.lock().unwrap().push((tag, sig))
        };
        let outer = hold(record("outer"));
        {
            let _inner = hold(record("inner"));
            dispatch(libc::SIGINT);
        }
        dispatch(libc::SIGTERM);
        drop(outer);
        assert_eq!(
            *seen.lock().unwrap(),
            [("inner", libc::SIGINT), ("outer", libc::SIGTERM)]
        );
        assert_eq!(name(libc::SIGINT), "SIGINT");
        assert_eq!(name(libc::SIGTERM), "SIGTERM");
    }
}
