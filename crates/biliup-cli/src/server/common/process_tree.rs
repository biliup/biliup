//! 跨平台子进程树守护：超时、取消或 Drop 时终止整个派生进程树。
//!
//! - Windows：创建 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object，并把子进程附加进去。
//! - Unix：用 `process_group(0)` 把子进程放进独立进程组，终止时向 `-pgid` 发送 `SIGKILL`。

#[cfg(windows)]
pub(crate) struct ProcessTreeGuard {
    job: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: Windows Job Object HANDLEs are process-wide kernel handles safe to send/share across threads.
#[cfg(windows)]
unsafe impl Send for ProcessTreeGuard {}
#[cfg(windows)]
unsafe impl Sync for ProcessTreeGuard {}

#[cfg(windows)]
impl ProcessTreeGuard {
    pub(crate) fn configure_command(_command: &mut tokio::process::Command) {}

    pub(crate) fn new() -> Self {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
        };

        // SAFETY: null security attributes and unnamed job object are valid Win32 inputs.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "创建 Job Object 失败，退回单进程清理"
            );
            return Self {
                job: std::ptr::null_mut(),
            };
        }

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` matches `JobObjectExtendedLimitInformation` layout and size.
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "配置 Job Object KILL_ON_JOB_CLOSE 失败，退回单进程清理"
            );
            // SAFETY: `job` is a valid newly-created handle.
            unsafe {
                let _ = CloseHandle(job);
            }
            return Self {
                job: std::ptr::null_mut(),
            };
        }

        Self { job }
    }

    pub(crate) fn attach(&mut self, child: &tokio::process::Child) {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        if self.job.is_null() {
            return;
        }
        if let Some(raw) = child.raw_handle() {
            // SAFETY: both `self.job` and `raw` (live `Child` process handle) are valid handles.
            let ok = unsafe { AssignProcessToJobObject(self.job, raw.cast()) };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                tracing::debug!(error = %err, "附加子进程至 Job Object 未生效");
            }
        }
    }

    pub(crate) fn terminate(&mut self) {
        use windows_sys::Win32::{
            Foundation::CloseHandle, System::JobObjects::TerminateJobObject,
        };
        if !self.job.is_null() {
            let job = std::mem::replace(&mut self.job, std::ptr::null_mut());
            // SAFETY: `job` is owned exclusively by `self`.
            unsafe {
                let _ = TerminateJobObject(job, 1);
                let _ = CloseHandle(job);
            }
        }
    }

    pub(crate) fn disarm(&mut self) {}
}

#[cfg(windows)]
impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.job.is_null() {
            let job = std::mem::replace(&mut self.job, std::ptr::null_mut());
            // SAFETY: `job` is owned exclusively by `self`; closing the last handle with
            // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` terminates all remaining processes in the job.
            unsafe {
                let _ = CloseHandle(job);
            }
        }
    }
}

#[cfg(unix)]
pub(crate) struct ProcessTreeGuard {
    pgid: Option<libc::pid_t>,
}

#[cfg(unix)]
impl ProcessTreeGuard {
    pub(crate) fn configure_command(command: &mut tokio::process::Command) {
        command.process_group(0);
    }

    pub(crate) fn new() -> Self {
        Self { pgid: None }
    }

    pub(crate) fn attach(&mut self, child: &tokio::process::Child) {
        self.pgid = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|&pgid| pgid > 0);
    }

    pub(crate) fn terminate(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            // SAFETY: `-pgid` signals the dedicated process group created via `process_group(0)`.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.pgid = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) struct ProcessTreeGuard;

#[cfg(not(any(unix, windows)))]
impl ProcessTreeGuard {
    pub(crate) fn configure_command(_command: &mut tokio::process::Command) {}
    pub(crate) fn new() -> Self {
        Self
    }
    pub(crate) fn attach(&mut self, _child: &tokio::process::Child) {}
    pub(crate) fn terminate(&mut self) {}
    pub(crate) fn disarm(&mut self) {}
}
