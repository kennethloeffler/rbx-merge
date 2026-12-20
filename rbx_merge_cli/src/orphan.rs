//! A watchdog that stops the process when the parent that launched it dies.
//!
//! Git drives `textconv` and `merge` as diff/merge drivers: it spawns us, reads
//! our stdout through a pipe, and reads our exit status. The expensive part of
//! those commands — decoding a Roblox file and, for a merge, computing the
//! three-way result — produces no output at all, so the pipe is never touched
//! until it finishes. If Git goes away during that window (the user cancels the
//! operation, quits the pager before output is read, or a GUI client kills the
//! `git` it spawned), nothing tells us: the OS reparents us to a subreaper or
//! `init` and we keep decoding to completion with no one left to read the
//! result. On a large place file that is seconds to minutes of wasted CPU in an
//! orphaned process.
//!
//! Rust additionally installs `SIG_IGN` for `SIGPIPE` at startup, so even once
//! we resume writing, a broken pipe surfaces as an ordinary `ErrorKind::
//! BrokenPipe` rather than killing us; `finish_stream` already handles that and
//! stops the streaming phase promptly. Only the no-output compute phase is
//! unguarded, which is exactly what this watchdog covers.
//!
//! The mechanism is deliberately simple and portable: learn who our parent is
//! at startup and, on a background thread, notice when it exits. On Unix that is
//! a cheap poll of `getppid()` — a changed parent means our original parent (and
//! the only reader of our output) is gone. On Windows we wait on a handle to the
//! parent process. Either way, when the parent dies we exit.

/// Exit status used when the watchdog tears down an orphaned process. The value
/// is largely academic — by definition no one is reading our status when it
/// fires — but a distinct, non-zero code keeps it from looking like success.
pub const ORPHANED_EXIT_CODE: i32 = 129;

/// Start watching for the death of the process that launched us, stopping this
/// process if it happens. Call once, early, for the long-running git-driver
/// commands. Best-effort: if the watchdog cannot be set up (no real parent, a
/// thread that will not spawn) it simply does nothing and real work proceeds.
pub fn guard_against_orphaning() {
    imp::guard_against_orphaning();
}

#[cfg(unix)]
mod imp {
    use std::{thread, time::Duration};

    use super::ORPHANED_EXIT_CODE;

    /// How often to check whether our parent is still alive. Short enough that an
    /// orphan dies within a fraction of a second, long enough that the poll costs
    /// nothing measurable.
    const POLL_INTERVAL: Duration = Duration::from_millis(200);

    pub fn guard_against_orphaning() {
        // SAFETY: `getppid` takes no arguments and cannot fail.
        let original_parent = unsafe { libc::getppid() };

        if !worth_guarding(original_parent) {
            return;
        }

        let _ = thread::Builder::new()
            .name("orphan-guard".to_owned())
            .spawn(move || {
                // SAFETY: `getppid` takes no arguments and cannot fail.
                watch_until_reparented(
                    original_parent,
                    || unsafe { libc::getppid() },
                    || thread::sleep(POLL_INTERVAL),
                );
                std::process::exit(ORPHANED_EXIT_CODE);
            });
    }

    /// Whether a parent is worth watching. We detect orphaning as a *change* of
    /// parent pid, so there must be a real starting parent to change away from.
    /// A parent of 1 (or 0) has no such transition: either we really were
    /// launched by init/launchd, or — in a container — by a PID-1 tool (even Git
    /// itself) that is perfectly alive. Exiting in that case would kill a
    /// legitimate run, so we leave it alone. The common case Git creates, where
    /// Git is a normal process that spawns us and only later dies, always has a
    /// parent > 1 and is covered.
    fn worth_guarding(original_parent: libc::pid_t) -> bool {
        original_parent > 1
    }

    /// Poll `current_parent` until it no longer equals `original_parent`, which
    /// means our original parent exited and we were reparented. `wait` paces the
    /// loop between polls. Returns once reparented; the caller then stops the
    /// process.
    fn watch_until_reparented(
        original_parent: libc::pid_t,
        mut current_parent: impl FnMut() -> libc::pid_t,
        mut wait: impl FnMut(),
    ) {
        loop {
            wait();
            if current_parent() != original_parent {
                return;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::Cell;

        #[test]
        fn only_a_real_parent_is_worth_guarding() {
            assert!(!worth_guarding(0));
            assert!(!worth_guarding(1));
            assert!(worth_guarding(2));
            assert!(worth_guarding(12345));
        }

        #[test]
        fn watch_returns_once_the_parent_changes() {
            // getppid reports the original parent for the first few polls, then a
            // new one (reparented to init). The watch must poll past the stable
            // reads and only return after the change is observed.
            let polls = Cell::new(0);
            let current = || {
                let n = polls.get();
                polls.set(n + 1);
                if n < 3 { 4242 } else { 1 }
            };
            let waits = Cell::new(0);
            watch_until_reparented(4242, current, || waits.set(waits.get() + 1));

            // Polled 4 times: three stable reads of 4242, then the changed 1.
            assert_eq!(polls.get(), 4);
            // And it waited before each poll, never busy-spinning.
            assert_eq!(waits.get(), 4);
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::thread;

    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32, Process32First, Process32Next, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    use super::ORPHANED_EXIT_CODE;

    /// `WaitForSingleObject` timeout meaning "never time out".
    const INFINITE: u32 = u32::MAX;

    /// Find the pid of the process that spawned us. Windows has no `getppid`, so
    /// we walk a process snapshot and read our own entry's parent field.
    fn parent_pid() -> Option<u32> {
        // SAFETY: `GetCurrentProcessId` takes no arguments and cannot fail.
        let me = unsafe { GetCurrentProcessId() };

        // SAFETY: standard snapshot call; the returned handle is checked and
        // closed below.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }

        // SAFETY: `PROCESSENTRY32` is a C struct that is valid fully zeroed; the
        // required `dwSize` field is set before use.
        let mut entry: PROCESSENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32>() as u32;

        let mut parent = None;
        // SAFETY: `snapshot` is valid and `entry` is a properly sized, writable
        // `PROCESSENTRY32` for the duration of the iteration.
        if unsafe { Process32First(snapshot, &mut entry) } != 0 {
            loop {
                if entry.th32ProcessID == me {
                    parent = Some(entry.th32ParentProcessID);
                    break;
                }
                // SAFETY: same invariants as `Process32First`.
                if unsafe { Process32Next(snapshot, &mut entry) } == 0 {
                    break;
                }
            }
        }

        // SAFETY: `snapshot` is a valid handle we own.
        unsafe { CloseHandle(snapshot) };
        parent
    }

    pub fn guard_against_orphaning() {
        let Some(parent) = parent_pid() else { return };
        if parent == 0 {
            return;
        }

        // SYNCHRONIZE is the only right we need to wait on the parent's exit.
        // SAFETY: plain FFI call; the returned handle is checked below.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent) };
        if handle.is_null() {
            return;
        }

        // Raw handles are not `Send`; carry it across the thread boundary as an
        // integer and cast it back inside.
        let handle = handle as usize;
        let _ = thread::Builder::new()
            .name("orphan-guard".to_owned())
            .spawn(move || {
                // Blocks until the parent (e.g. Git) exits; then so do we.
                // SAFETY: `handle` is the parent handle opened above, still
                // valid and owned by this thread for the lifetime of the wait.
                unsafe { WaitForSingleObject(handle as _, INFINITE) };
                std::process::exit(ORPHANED_EXIT_CODE);
            });
    }
}
