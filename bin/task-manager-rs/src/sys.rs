//! The few libc calls std does not expose: dirfd-relative file operations,
//! flock, pidfd signalling, setsid. Declared by hand (no libc crate: the
//! engine builds offline with zero dependencies).

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::raw::{c_char, c_int, c_long, c_uint, c_ulong, c_void};

extern "C" {
    fn openat(dirfd: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    fn mkdirat(dirfd: c_int, path: *const c_char, mode: c_uint) -> c_int;
    fn renameat(olddirfd: c_int, old: *const c_char, newdirfd: c_int, new: *const c_char) -> c_int;
    fn unlinkat(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int;
    fn flock(fd: c_int, op: c_int) -> c_int;
    fn getuid() -> c_uint;
    fn setsid() -> c_int;
    fn syscall(n: c_long, ...) -> c_long;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    fn getrandom(buf: *mut c_void, len: usize, flags: c_uint) -> isize;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn sysconf(name: c_int) -> c_long;
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

pub const O_RDONLY: c_int = 0;
pub const O_WRONLY: c_int = 1;
#[allow(dead_code)]
pub const O_RDWR: c_int = 2;
pub const O_CREAT: c_int = 0o100;
pub const O_EXCL: c_int = 0o200;
pub const O_NONBLOCK: c_int = 0o4000;
pub const O_CLOEXEC: c_int = 0o2000000;
#[cfg(target_arch = "aarch64")]
pub const O_DIRECTORY: c_int = 0o40000;
#[cfg(target_arch = "aarch64")]
pub const O_NOFOLLOW: c_int = 0o100000;
#[cfg(not(target_arch = "aarch64"))]
pub const O_DIRECTORY: c_int = 0o200000;
#[cfg(not(target_arch = "aarch64"))]
pub const O_NOFOLLOW: c_int = 0o400000;
pub const AT_FDCWD: c_int = -100;

const LOCK_EX: c_int = 2;
const LOCK_NB: c_int = 4;
const EWOULDBLOCK: i32 = 11;
const EEXIST: i32 = 17;

// Same numbers on x86_64 and aarch64 (asm-generic table).
const SYS_PIDFD_SEND_SIGNAL: c_long = 424;
const SYS_PIDFD_OPEN: c_long = 434;
#[cfg(target_arch = "aarch64")]
const SYS_SCHED_SETATTR: c_long = 274;
#[cfg(target_arch = "aarch64")]
const SYS_SCHED_GETATTR: c_long = 275;
#[cfg(target_arch = "x86_64")]
const SYS_SCHED_SETATTR: c_long = 314;
#[cfg(target_arch = "x86_64")]
const SYS_SCHED_GETATTR: c_long = 315;

// ioprio_set(2)/ioprio_get(2): NOT in the asm-generic numbering on x86_64.
#[cfg(target_arch = "x86_64")]
const SYS_IOPRIO_SET: c_long = 251;
#[cfg(target_arch = "x86_64")]
const SYS_IOPRIO_GET: c_long = 252;
#[cfg(target_arch = "aarch64")]
const SYS_IOPRIO_SET: c_long = 30;
#[cfg(target_arch = "aarch64")]
const SYS_IOPRIO_GET: c_long = 31;

/// `which` argument of ioprio_{get,set}: a single process or thread id.
pub const IOPRIO_WHO_PROCESS: i32 = 1;
pub const IOPRIO_CLASS_SHIFT: i32 = 13;
pub const IOPRIO_CLASS_NONE: i32 = 0;
pub const IOPRIO_CLASS_RT: i32 = 1;
pub const IOPRIO_CLASS_BE: i32 = 2;
pub const IOPRIO_CLASS_IDLE: i32 = 3;
/// The idle I/O class (level 0): only served when the disk is otherwise idle.
pub const IOPRIO_IDLE: i32 = ioprio_value(IOPRIO_CLASS_IDLE, 0);

/// `IOPRIO_PRIO_VALUE(class, level)`.
pub const fn ioprio_value(class: i32, level: i32) -> i32 {
    (class << IOPRIO_CLASS_SHIFT) | (level & ((1 << IOPRIO_CLASS_SHIFT) - 1))
}

/// `IOPRIO_PRIO_CLASS(v)`.
pub const fn ioprio_class(v: i32) -> i32 {
    (v >> IOPRIO_CLASS_SHIFT) & 0x7
}

/// A value the kernel accepts from an unprivileged caller for its own UID:
/// NONE (level 0), BE (levels 0..=7) or IDLE. RT needs CAP_SYS_NICE and is
/// never written by us (nor restored: we never take over an RT task).
pub fn ioprio_valid_unprivileged(v: i32) -> bool {
    if v < 0 {
        return false;
    }
    let level = v & ((1 << IOPRIO_CLASS_SHIFT) - 1);
    match ioprio_class(v) {
        IOPRIO_CLASS_NONE => level == 0 && v >> IOPRIO_CLASS_SHIFT == 0,
        IOPRIO_CLASS_BE => level <= 7 && v >> IOPRIO_CLASS_SHIFT == IOPRIO_CLASS_BE,
        IOPRIO_CLASS_IDLE => v >> IOPRIO_CLASS_SHIFT == IOPRIO_CLASS_IDLE,
        _ => false,
    }
}

/// I/O priority of one process/thread (`pid` 0 = the calling thread).
/// Rootless for any task of our own UID.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn ioprio_get(pid: u32) -> Option<i32> {
    let pid = i32::try_from(pid).ok()?;
    // SAFETY: plain integer arguments, no pointers.
    let rc = unsafe { syscall(SYS_IOPRIO_GET, IOPRIO_WHO_PROCESS as c_long, pid as c_long) };
    if rc < 0 {
        None
    } else {
        i32::try_from(rc).ok()
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn ioprio_get(_pid: u32) -> Option<i32> {
    None
}

/// Set the I/O priority of one process/thread (`pid` 0 = the calling
/// thread). Refuses anything an unprivileged caller could not undo (RT).
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn ioprio_set(pid: u32, ioprio: i32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if !ioprio_valid_unprivileged(ioprio) {
        return false;
    }
    // SAFETY: plain integer arguments, no pointers.
    let rc = unsafe {
        syscall(
            SYS_IOPRIO_SET,
            IOPRIO_WHO_PROCESS as c_long,
            pid as c_long,
            ioprio as c_long,
        )
    };
    rc == 0
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn ioprio_set(_pid: u32, _ioprio: i32) -> bool {
    false
}

const SCHED_FLAG_KEEP_POLICY: u64 = 0x08;
const SCHED_FLAG_KEEP_PARAMS: u64 = 0x10;
const SCHED_FLAG_UTIL_CLAMP_MIN: u64 = 0x20;

#[repr(C)]
#[derive(Default)]
struct SchedAttr {
    size: u32,
    sched_policy: u32,
    sched_flags: u64,
    sched_nice: i32,
    sched_priority: u32,
    sched_runtime: u64,
    sched_deadline: u64,
    sched_period: u64,
    sched_util_min: u32,
    sched_util_max: u32,
}

pub const SIGINT: i32 = 2;
pub const SIGKILL: i32 = 9;
pub const SIGTERM: i32 = 15;
pub const SIGCONT: i32 = 18;
pub const SIGSTOP: i32 = 19;

fn cstr(name: &str) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn check(rc: c_int) -> io::Result<c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

pub fn open_at(dir: RawFd, name: &str, flags: c_int, mode: c_uint) -> io::Result<OwnedFd> {
    let c = cstr(name)?;
    let fd = check(unsafe { openat(dir, c.as_ptr(), flags | O_CLOEXEC, mode) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// mkdirat; an existing entry is fine (the caller verifies what it opens).
pub fn mkdir_at(dir: RawFd, name: &str, mode: c_uint) -> io::Result<()> {
    let c = cstr(name)?;
    match check(unsafe { mkdirat(dir, c.as_ptr(), mode) }) {
        Ok(_) => Ok(()),
        Err(e) if e.raw_os_error() == Some(EEXIST) => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn rename_at(dir: RawFd, old: &str, new: &str) -> io::Result<()> {
    let (o, n) = (cstr(old)?, cstr(new)?);
    check(unsafe { renameat(dir, o.as_ptr(), dir, n.as_ptr()) }).map(|_| ())
}

pub fn unlink_at(dir: RawFd, name: &str) -> io::Result<()> {
    let c = cstr(name)?;
    check(unsafe { unlinkat(dir, c.as_ptr(), 0) }).map(|_| ())
}

/// Non-blocking exclusive flock: Ok(false) when another holder has it.
pub fn try_lock(fd: &OwnedFd) -> io::Result<bool> {
    match check(unsafe { flock(fd.as_raw_fd(), LOCK_EX | LOCK_NB) }) {
        Ok(_) => Ok(true),
        Err(e) if e.raw_os_error() == Some(EWOULDBLOCK) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Install `handler` for `sig` (glibc signal(): BSD semantics, SA_RESTART).
/// The handler must be async-signal-safe (an atomic store, nothing more).
pub fn set_handler(sig: i32, handler: extern "C" fn(c_int)) -> bool {
    const SIG_ERR: usize = usize::MAX;
    unsafe { signal(sig as c_int, handler as usize) != SIG_ERR }
}

/// The kernel page size in bytes (4 KiB on x86_64, 16 KiB on Apple Silicon).
pub fn page_size() -> u64 {
    const SC_PAGESIZE: c_int = 30;
    // SAFETY: sysconf takes no pointers and only reads process constants.
    let n = unsafe { sysconf(SC_PAGESIZE) };
    if n > 0 {
        n as u64
    } else {
        4096
    }
}

pub fn uid() -> u32 {
    unsafe { getuid() }
}

/// New session (for the detached shell reset). Call in the child only.
pub fn new_session() -> io::Result<()> {
    check(unsafe { setsid() }).map(|_| ())
}

pub fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    let n = unsafe { getrandom(b.as_mut_ptr() as *mut c_void, 8, 0) };
    if n != 8 {
        // getrandom cannot fail on a booted Linux; a unique fallback still
        // keeps O_EXCL temp names from colliding.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        return t ^ ((std::process::id() as u64) << 32);
    }
    u64::from_ne_bytes(b)
}

/// A process handle that cannot be confused with a later process reusing
/// the same pid: every signal goes through it.
pub struct Pidfd(OwnedFd);

impl Pidfd {
    pub fn open(pid: u64) -> io::Result<Pidfd> {
        let pid = i32::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        if pid <= 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let fd = unsafe { syscall(SYS_PIDFD_OPEN, pid as c_long, 0 as c_long) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Pidfd(unsafe { OwnedFd::from_raw_fd(fd as c_int) }))
    }

    pub fn signal(&self, sig: i32) -> bool {
        let rc = unsafe {
            syscall(
                SYS_PIDFD_SEND_SIGNAL,
                self.0.as_raw_fd() as c_long,
                sig as c_long,
                std::ptr::null::<c_void>(),
                0 as c_long,
            )
        };
        rc == 0
    }

    /// True once the process has exited (pidfd turns readable).
    pub fn exited(&self, timeout_ms: i32) -> bool {
        let mut p = PollFd {
            fd: self.0.as_raw_fd(),
            events: 1, // POLLIN
            revents: 0,
        };
        let rc = unsafe { poll(&mut p, 1, timeout_ms) };
        rc > 0 && p.revents != 0
    }
}

/// Read a thread's `sched_util_min` (0..1024) via `sched_getattr(2)`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn get_task_uclamp_min(tid: u32) -> Option<u32> {
    let mut attr = SchedAttr::default();
    let sz = std::mem::size_of::<SchedAttr>() as c_uint;
    let rc = unsafe {
        syscall(
            SYS_SCHED_GETATTR,
            tid as c_int,
            &mut attr as *mut SchedAttr,
            sz,
            0 as c_uint,
        )
    };
    if rc == 0 { Some(attr.sched_util_min) } else { None }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn get_task_uclamp_min(_tid: u32) -> Option<u32> {
    None
}

/// Set a thread's `sched_util_min` (0..1024) via `sched_setattr(2)` while
/// keeping its existing scheduling policy and parameters untouched.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn set_task_uclamp_min(tid: u32, util_min: u32) -> bool {
    let mut attr = SchedAttr {
        size: std::mem::size_of::<SchedAttr>() as u32,
        sched_flags: SCHED_FLAG_KEEP_POLICY | SCHED_FLAG_KEEP_PARAMS | SCHED_FLAG_UTIL_CLAMP_MIN,
        sched_util_min: util_min.min(1024),
        ..Default::default()
    };
    let rc = unsafe {
        syscall(
            SYS_SCHED_SETATTR,
            tid as c_int,
            &mut attr as *mut SchedAttr,
            0 as c_uint,
        )
    };
    rc == 0
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn set_task_uclamp_min(_tid: u32, _util_min: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioprio_constants_and_helpers() {
        assert_eq!(IOPRIO_WHO_PROCESS, 1);
        assert_eq!(IOPRIO_CLASS_IDLE, 3);
        assert_eq!(IOPRIO_IDLE, 3 << 13);
        assert_eq!(IOPRIO_IDLE, 24576);
        #[cfg(target_arch = "x86_64")]
        assert_eq!((SYS_IOPRIO_SET, SYS_IOPRIO_GET), (251, 252));
        #[cfg(target_arch = "aarch64")]
        assert_eq!((SYS_IOPRIO_SET, SYS_IOPRIO_GET), (30, 31));
        assert_eq!(ioprio_value(IOPRIO_CLASS_BE, 4), (2 << 13) | 4);
        assert_eq!(ioprio_class(ioprio_value(IOPRIO_CLASS_BE, 4)), IOPRIO_CLASS_BE);
        assert_eq!(ioprio_class(IOPRIO_IDLE), IOPRIO_CLASS_IDLE);
        assert_eq!(ioprio_class(0), IOPRIO_CLASS_NONE);
        assert!(ioprio_valid_unprivileged(0));
        assert!(ioprio_valid_unprivileged(IOPRIO_IDLE));
        assert!(ioprio_valid_unprivileged(ioprio_value(IOPRIO_CLASS_BE, 7)));
        assert!(!ioprio_valid_unprivileged(ioprio_value(IOPRIO_CLASS_RT, 0)));
        assert!(!ioprio_valid_unprivileged(ioprio_value(IOPRIO_CLASS_NONE, 3)));
        assert!(!ioprio_valid_unprivileged(-1));
        assert!(!ioprio_valid_unprivileged(7 << 13));
        // An RT value is refused before any syscall is made.
        assert!(!ioprio_set(0, ioprio_value(IOPRIO_CLASS_RT, 0)));
    }

    /// Round trip on the calling test thread only (pid 0): idle, then back.
    /// Skipped where a sandbox (seccomp) hides the syscall.
    #[test]
    fn ioprio_round_trip_on_own_thread() {
        let Some(orig) = ioprio_get(0) else {
            return;
        };
        if !ioprio_valid_unprivileged(orig) || !ioprio_set(0, IOPRIO_IDLE) {
            return;
        }
        assert_eq!(ioprio_get(0).map(ioprio_class), Some(IOPRIO_CLASS_IDLE));
        assert!(ioprio_set(0, orig));
        // Some kernels report a NONE task as BE/<nice level>: compare classes
        // loosely, but the idle class must be gone.
        let back = ioprio_get(0).expect("ioprio_get after restore");
        assert_ne!(ioprio_class(back), IOPRIO_CLASS_IDLE);
    }
}
