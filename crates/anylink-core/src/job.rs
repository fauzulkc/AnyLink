//! Cross-platform process-tree containment so nothing outlives AnyLink.
//!
//! - **Windows:** nested Job Objects with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK`.
//!   When the parent exits (normally, crash, or Task Manager kill), Windows closes the job and ends every
//!   descendant process.
//! - **Unix (macOS / Linux):** POSIX process groups via `setpgid` / `killpg`.

/// Process-creation flag for a program that must intentionally outlive the parent (Windows: `CREATE_BREAKAWAY_FROM_JOB`).
pub const BREAKAWAY_FLAG: u32 = 0x0100_0000;

#[cfg(windows)]
mod imp {
    use std::io;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// A Windows Job Object whose assigned processes terminate when dropped.
    pub struct Job(HANDLE);

    // SAFETY: Windows job handles are kernel objects safe to send/share across threads.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// Creates a new job configured with `KILL_ON_JOB_CLOSE | BREAKAWAY_OK`.
        pub fn kill_on_close() -> io::Result<Self> {
            // SAFETY: Win32 handle creation and limit assignment with zero-initialized struct.
            unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if h.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags =
                    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
                let ok = SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    let err = io::Error::last_os_error();
                    CloseHandle(h);
                    return Err(err);
                }
                Ok(Self(h))
            }
        }

        /// Assigns an existing process ID to this job.
        pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
            // SAFETY: Opened process handle is always closed before returning.
            unsafe {
                let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if proc_handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let ok = AssignProcessToJobObject(self.0, proc_handle);
                let err = io::Error::last_os_error();
                CloseHandle(proc_handle);
                if ok == 0 { Err(err) } else { Ok(()) }
            }
        }

        /// Assigns the current process to this job.
        pub fn assign_current(&self) -> io::Result<()> {
            // SAFETY: GetCurrentProcess returns a pseudo-handle that must not be closed.
            unsafe {
                if AssignProcessToJobObject(self.0, GetCurrentProcess()) == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        }

        /// No-op on Windows: processes automatically inherit their parent's job object.
        pub fn configure_command(&self, _cmd: &mut std::process::Command) {}

        /// Immediately terminates all processes in this job.
        pub fn terminate(&self) {
            // SAFETY: `self.0` is a valid owned job handle.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: `self.0` is owned exclusively by `Job`.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::sync::Mutex;

    /// A POSIX process-group tracker that sends `SIGTERM` to assigned groups on drop/terminate.
    pub struct Job {
        pgids: Mutex<Vec<i32>>,
    }

    impl Job {
        pub fn kill_on_close() -> io::Result<Self> {
            Ok(Self {
                pgids: Mutex::new(Vec::new()),
            })
        }

        /// Configures a `std::process::Command` to spawn as leader of its own process group.
        pub fn configure_command(&self, cmd: &mut std::process::Command) {
            cmd.process_group(0);
        }

        /// Places `pid` into its own process group (when allowed) and tracks it for cleanup.
        pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
            let pgid = pid as i32;
            // SAFETY: plain POSIX setpgid syscall.
            let rc = unsafe { libc::setpgid(pgid, pgid) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                // EACCES happens if child already called exec(); track its pgid anyway.
                if err.raw_os_error() != Some(libc::EACCES)
                    && err.raw_os_error() != Some(libc::ESRCH)
                {
                    return Err(err);
                }
            }
            if let Ok(mut list) = self.pgids.lock() {
                if !list.contains(&pgid) {
                    list.push(pgid);
                }
            }
            Ok(())
        }

        /// Places the current process in its own process group.
        pub fn assign_current(&self) -> io::Result<()> {
            // SAFETY: plain POSIX setpgid syscall for current process.
            let rc = unsafe { libc::setpgid(0, 0) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EPERM) {
                    return Err(err);
                }
            }
            Ok(())
        }

        /// Sends `SIGTERM` to every tracked process group.
        pub fn terminate(&self) {
            self.signal_all(libc::SIGTERM);
        }

        /// Sends `SIGKILL` to every tracked process group.
        pub fn force_kill(&self) {
            self.signal_all(libc::SIGKILL);
        }

        fn signal_all(&self, sig: i32) {
            let pgids = match self.pgids.lock() {
                Ok(mut guard) => std::mem::take(&mut *guard),
                Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
            };
            for pgid in pgids {
                if pgid > 0 {
                    // SAFETY: `pgid` is strictly positive, so killpg targets only that group.
                    unsafe {
                        libc::killpg(pgid, sig);
                    }
                }
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            self.terminate();
        }
    }
}

pub use imp::Job;

/// Adopts the current process into a kill-on-close Job Object (Windows) or its own
/// process group (Unix). Call early in `main`. On Windows the job is intentionally
/// leaked so it lives for the lifetime of the process.
pub fn adopt_current_process() -> std::io::Result<()> {
    let job = Job::kill_on_close()?;
    job.assign_current()?;
    #[cfg(windows)]
    std::mem::forget(job);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_creation_succeeds_and_terminate_is_safe() {
        let job = Job::kill_on_close().expect("create job");
        job.terminate();
        drop(job);
    }

    #[cfg(windows)]
    #[test]
    fn windows_nested_job_can_assign_and_terminate_child() {
        let job = Job::kill_on_close().expect("create nested job");
        let mut child = crate::spawn::command("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .spawn()
            .expect("spawn child");
        job.assign_pid(child.id()).expect("assign child pid");
        job.terminate();
        let status = child.wait().expect("wait terminated child");
        assert!(!status.success());
    }
}
