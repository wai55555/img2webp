//! Cooperative interruption.
//!
//! A console control handler / signal sets a flag; workers and the dispatcher
//! poll it at job boundaries, frame boundaries and 1 MiB decompression units
//! (design spec §3.6, decision D-SIG). The second request skips the final
//! commit.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

#[derive(Clone, Default)]
pub struct Interrupt {
    state: Arc<AtomicU8>,
}

pub const NONE: u8 = 0;
pub const REQUESTED: u8 = 1;
pub const SECOND: u8 = 2;

impl Interrupt {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a request; returns true when this was the second request.
    pub fn request(&self) -> bool {
        // The update closure always returns `Some`, so only `Ok` is possible;
        // the first request reports false, every later one true.
        !matches!(
            self.state
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                    Some(match current {
                        NONE => REQUESTED,
                        _ => SECOND,
                    })
                }),
            Ok(NONE)
        )
    }

    pub fn requested(&self) -> bool {
        self.state.load(Ordering::SeqCst) != NONE
    }

    pub fn is_second(&self) -> bool {
        self.state.load(Ordering::SeqCst) == SECOND
    }

    pub fn state(&self) -> u8 {
        self.state.load(Ordering::SeqCst)
    }

    pub fn check(&self) -> Result<(), Interrupted> {
        if self.requested() {
            Err(Interrupted)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted;

#[cfg(windows)]
pub fn install_handler(interrupt: &Interrupt) -> bool {
    use std::sync::OnceLock;
    static FLAG: OnceLock<Interrupt> = OnceLock::new();
    let installed = FLAG.set(interrupt.clone()).is_ok();
    unsafe extern "system" fn handler(_ctrl_type: u32) -> i32 {
        if let Some(flag) = FLAG.get() {
            // Only set the flag; never allocate or lock inside the handler.
            // The second request is handed back to the default handler so a
            // second Ctrl+C terminates the process immediately.
            if flag.request() {
                return 0;
            }
            return 1;
        }
        0
    }
    installed
        && unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(handler), 1) != 0
        }
}

#[cfg(unix)]
pub fn install_handler(interrupt: &Interrupt) -> bool {
    use std::sync::OnceLock;
    static FLAG: OnceLock<Interrupt> = OnceLock::new();
    let installed = FLAG.set(interrupt.clone()).is_ok();
    unsafe extern "C" fn handler(_signal: libc::c_int) {
        if let Some(flag) = FLAG.get() {
            // The second request restores the default action, so a further
            // Ctrl+C terminates the process.
            if flag.request() {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
            }
        }
    }
    installed && unsafe { libc::signal(libc::SIGINT, handler as libc::sighandler_t) != libc::SIG_ERR }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_request_is_recorded_as_such() {
        let interrupt = Interrupt::new();
        assert!(!interrupt.request());
        assert!(interrupt.request());
        assert!(interrupt.is_second());
        assert_eq!(interrupt.state(), SECOND);
    }

    #[test]
    fn installing_the_handler_twice_reports_the_second_installation() {
        // The first installation registers the handler; a second one cannot
        // redirect it and must report the failure instead of claiming success.
        let first = Interrupt::new();
        assert!(install_handler(&first), "the first installation must succeed");
        let second = Interrupt::new();
        assert!(
            !install_handler(&second),
            "an installed handler cannot be replaced"
        );
    }
}
