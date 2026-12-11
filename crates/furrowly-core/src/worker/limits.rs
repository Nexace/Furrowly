//! Per-OS limits for the worker child. All OS-specific worker code lives here;
//! every branch has a non-panicking fallback.
//!
//! - Linux: niceness +10, `RLIMIT_AS` = memory limit, no core dumps, RSS sampler.
//! - macOS: niceness +10, no core dumps, and a phys-footprint sampler for the
//!   parent-side watchdog (macOS does not enforce `RLIMIT_AS`/`RLIMIT_RSS`).
//! - Windows: `BELOW_NORMAL_PRIORITY_CLASS` and a Job Object with a per-process
//!   memory limit that kills the child when the job handle closes.

use std::io::{self, Write};

use tokio::process::{Child, Command};

/// Child environment variable holding the parent's pid, for [`exit_when_parent_dies`].
const PARENT_ENV: &str = "FURROWLY_WORKER_PARENT";

/// Prepare the child command: clean environment, lower priority, memory limit.
pub(crate) fn configure(cmd: &mut Command, memory_mb: u32) {
    // The child parses untrusted content: give it none of the parent's secrets.
    cmd.env_clear();
    cmd.env(PARENT_ENV, std::process::id().to_string());
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", root);
    }
    #[cfg(windows)]
    cmd.creation_flags(windows_sys::Win32::System::Threading::BELOW_NORMAL_PRIORITY_CLASS);
    // glibc reserves 64 MiB of address space per thread arena, which a 600 MiB `RLIMIT_AS`
    // cannot afford with an inference thread pool.
    #[cfg(target_os = "linux")]
    cmd.env("MALLOC_ARENA_MAX", "2");
    #[cfg(unix)]
    {
        let bytes = u64::from(memory_mb) * 1024 * 1024;
        // SAFETY: the closure runs in the forked child before exec and only makes
        // async-signal-safe syscalls (nice, setrlimit) and reads errno.
        unsafe {
            cmd.pre_exec(move || unix_child_limits(bytes));
        }
    }
    #[cfg(not(unix))]
    let _ = memory_mb;
}

#[cfg(unix)]
fn unix_child_limits(memory_bytes: u64) -> io::Result<()> {
    // SAFETY: plain syscalls with valid arguments.
    unsafe {
        // Best effort: failing to lower priority is not a reason to refuse work.
        libc::nice(10);
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        libc::setrlimit(libc::RLIMIT_CORE, &none);
    }
    #[cfg(target_os = "linux")]
    {
        let limit = libc::rlimit {
            rlim_cur: memory_bytes,
            rlim_max: memory_bytes,
        };
        // SAFETY: valid pointer to an initialized rlimit.
        if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // The parent's death kills the child at once (the pid watcher covers the race and the
        // other Unixes).
        // SAFETY: prctl with PR_SET_PDEATHSIG only reads its integer arguments.
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = memory_bytes;
    Ok(())
}

/// Child side: exit promptly when the parent dies, even in the middle of a job (stdin EOF is
/// only noticed between jobs). The parent passes its pid in [`PARENT_ENV`] (the child may start
/// after the parent is already gone, so its own `getppid` at start is not enough); a thread
/// polls `getppid`, which changes when the child is reparented; Linux also gets `PR_SET_PDEATHSIG` from [`unix_child_limits`]. Windows relies on
/// the Job Object.
pub(crate) fn exit_when_parent_dies() {
    #[cfg(unix)]
    {
        // SAFETY: getppid has no preconditions.
        let started_with = unsafe { libc::getppid() };
        let parent = std::env::var(PARENT_ENV)
            .ok()
            .and_then(|v| v.parse::<libc::pid_t>().ok())
            .unwrap_or(started_with);
        let _ = std::thread::Builder::new()
            .name("furrowly-parent-watch".into())
            .spawn(move || {
                loop {
                    // SAFETY: as above.
                    if unsafe { libc::getppid() } != parent {
                        // SAFETY: _exit ends the process at once, with no handlers that
                        // could wait on a thread that is mid-job.
                        unsafe { libc::_exit(1) };
                    }
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
            });
    }
}

/// OS resources tied to one child's lifetime (the Windows Job Object).
pub(crate) struct ChildGuard {
    #[cfg(windows)]
    job: isize,
}

#[cfg(windows)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        // SAFETY: `job` is a handle we created and close exactly once.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.job as _);
        }
    }
}

/// Apply limits that need the running child. Errors mean the limit could not be
/// applied; the caller must not use the child.
#[cfg(windows)]
pub(crate) fn attach(child: &Child, memory_mb: u32) -> io::Result<ChildGuard> {
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    let process = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("worker exited before limits were applied"))?;
    // SAFETY: null attributes and name are allowed; the handle is checked.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    let guard = ChildGuard { job: job as isize };
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    info.ProcessMemoryLimit = memory_mb as usize * 1024 * 1024;
    // SAFETY: `info` is a valid, correctly sized struct for this info class, and
    // `process` is the child's live handle.
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) != 0
            && AssignProcessToJobObject(job, process) != 0
    };
    if !ok {
        return Err(io::Error::last_os_error());
    }
    Ok(guard)
}

#[cfg(not(windows))]
pub(crate) fn attach(_child: &Child, _memory_mb: u32) -> io::Result<ChildGuard> {
    Ok(ChildGuard {})
}

/// Memory the child is using, for the parent-side watchdog; `None` when this OS
/// has no sampler (Windows: the Job Object enforces the limit) or it failed.
#[cfg(target_os = "macos")]
pub(crate) fn resident_bytes(pid: u32) -> Option<u64> {
    let pid = libc::c_int::try_from(pid).ok()?;
    // SAFETY: rusage_info_v2 is plain data; zeroed is a valid value.
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // SAFETY: the buffer is a valid rusage_info_v2 for flavor RUSAGE_INFO_V2.
    let rc = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, (&raw mut info).cast()) };
    // Physical footprint counts compressed pages too, unlike resident size.
    (rc == 0).then_some(info.ri_phys_footprint)
}

#[cfg(target_os = "linux")]
pub(crate) fn resident_bytes(pid: u32) -> Option<u64> {
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    Some(pages * page)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn resident_bytes(_pid: u32) -> Option<u64> {
    None
}

/// Child side: the stream that carries protocol frames. On Unix, fd 1 is moved
/// to a private fd and fd 1 is pointed at stderr, so stray prints from parser
/// crates cannot corrupt the protocol. Elsewhere it is plain stdout (stray
/// output then fails the job as a protocol error, which is safe).
#[cfg(unix)]
pub(crate) fn protocol_stdout() -> io::Result<Box<dyn Write + Send>> {
    use std::os::fd::FromRawFd;
    // SAFETY: dup/dup2 on the standard descriptors; the new fd is owned by File.
    unsafe {
        let fd = libc::dup(1);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = std::fs::File::from_raw_fd(fd);
        if libc::dup2(2, 1) < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Box::new(file))
    }
}

#[cfg(not(unix))]
pub(crate) fn protocol_stdout() -> io::Result<Box<dyn Write + Send>> {
    Ok(Box::new(io::stdout()))
}
