//! One TMOP at a time.
//!
//! A normal window start takes over from a TMOP that is already running: the running copy is
//! asked to exit over the Task Manager hand-off pipe (every normal window listens on it, see
//! [`crate::taskmgr`]), and this start waits for it to let go. A named mutex in the Windows
//! session namespace then keeps starts that raced each other apart, and is held for as long as
//! this process runs.
//!
//! `--replacing` starts (the update restart, the elevated restart) are the intended way for a
//! new copy to take an old one's place, so they wait for the predecessor that is already
//! exiting instead of asking again.
//!
//! A screenshot run and the popout-only window are not part of this: they are tools that run
//! next to the user's TMOP (a screenshot even uses a private settings folder), and must not
//! end it.
//!
//! Windows only: elsewhere a second window is allowed as before.

/// The session-wide lock, held for the life of the process. Keeping this value alive is what
/// says "this process is the one TMOP"; dropping it frees the name.
pub struct Instance {
    #[cfg(windows)]
    _lock: crate::engine::winreg::NamedMutex,
}

/// Takes over from a running TMOP. Returns the held lock (when it could be taken) and whether
/// a running copy was asked to exit; a start that was asked claims the pipe, the tray icon and
/// the shortcut with retries, like a `--replacing` start.
pub fn take_over(replacing: bool) -> (Option<Instance>, bool) {
    imp::take_over(replacing)
}

#[cfg(windows)]
mod imp {
    use std::time::{Duration, Instant};

    /// How long a start waits for the running TMOP to exit before it goes on without the lock.
    const WAIT: Duration = Duration::from_secs(8);
    const STEP: Duration = Duration::from_millis(100);
    /// After the running copy heard the exit request: how long its hand-off pipe may stay up
    /// for the settings save and the Docker terminals to finish.
    const GRACE: Duration = Duration::from_secs(2);

    pub fn take_over(replacing: bool) -> (Option<super::Instance>, bool) {
        let name = lock_name();
        let attrs = lock_attributes();
        let deadline = Instant::now() + WAIT;
        let mut asked = false;
        loop {
            // The graceful way: ask the running copy to exit and give it time to let go.
            // `replacing` starts skip the ask; their predecessor is on its way out already.
            if !replacing {
                asked |= crate::taskmgr::ask_to_exit();
            }
            // The lock is free once the running copy has ended. An older TMOP does not have
            // this lock, so it can be taken while that copy is still finishing its exit; the
            // grace below covers it.
            if let Some(lock) = acquire(&name, attrs.as_ref()) {
                if asked {
                    let until = Instant::now() + GRACE;
                    while Instant::now() < until {
                        if !crate::taskmgr::ask_to_exit() {
                            std::thread::sleep(STEP);
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                return (Some(super::Instance { _lock: lock }), asked);
            }
            if Instant::now() >= deadline {
                return (None, asked);
            }
            std::thread::sleep(STEP);
        }
    }

    fn acquire(name: &str, attrs: Option<&crate::engine::winreg::SecurityAttributes>) -> Option<crate::engine::winreg::NamedMutex> {
        crate::engine::winreg::NamedMutex::try_acquire_with(name, attrs).ok().flatten()
    }

    /// The mutex name: one per Windows session, like the hand-off pipe. The test override
    /// `TMOP_INSTANCE_MUTEX` names another lock, so a test copy never takes over a TMOP the
    /// user is running (`TMOP_TASKMGR_PIPE` keeps its requests on a test pipe too).
    fn lock_name() -> String {
        use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
        use windows::Win32::System::Threading::GetCurrentProcessId;
        if let Some(name) = std::env::var_os("TMOP_INSTANCE_MUTEX").and_then(|n| n.into_string().ok()).filter(|n| !n.is_empty()) {
            return format!(r"Local\{name}");
        }
        let mut session = 0u32;
        // SAFETY: writes the session id of this process.
        unsafe {
            let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut session);
        }
        format!(r"Local\tmop-single-instance-{session}")
    }

    /// The lock's descriptor: this user and SYSTEM, with a medium label so an elevated copy
    /// and a start that is not elevated reach the same name.
    fn lock_attributes() -> Option<crate::engine::winreg::SecurityAttributes> {
        let sid = crate::engine::winreg::current_user_sid().ok()?;
        let sddl = format!("O:{sid}D:P(A;;GA;;;{sid})(A;;GA;;;SY)S:(ML;;NW;;;ME)");
        crate::engine::winreg::security_attributes_from_sddl(&sddl).ok()
    }
}

#[cfg(not(windows))]
mod imp {
    /// Nothing on this OS: a second window is allowed as before.
    pub fn take_over(_replacing: bool) -> (Option<super::Instance>, bool) {
        (None, false)
    }
}

// No test on Windows: the call would ask a developer's running TMOP to exit.
#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn takes_no_lock_where_there_is_none() {
        assert!(take_over(false).0.is_none());
        assert!(!take_over(true).1);
    }
}
