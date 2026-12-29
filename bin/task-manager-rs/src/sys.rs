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
    fn setpriority(which: c_int, who: c_uint, prio: c_int) -> c_int;
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

/// Wait up to `timeout_ms` for `fd` to become readable (`POLLIN`).
pub fn poll_readable(fd: RawFd, timeout_ms: i32) -> i32 {
    let mut pfd = PollFd { fd, events: 0x0001 /* POLLIN */, revents: 0 };
    unsafe { poll(&mut pfd, 1, timeout_ms) }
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
const SCHED_FLAG_UTIL_CLAMP_MAX: u64 = 0x40;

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

/// Set process nice value (`0..=19`, strictly non-negative so unprivileged
/// callers never attempt elevated priority). Used to deepen Chromium's own
/// background renderer `nice +5` to `+10` inside a single browser scope.
pub fn set_process_nice(pid: u32, nice: i32) -> bool {
    if pid == 0 || !(0..=19).contains(&nice) {
        return false;
    }
    const PRIO_PROCESS: c_int = 0;
    // SAFETY: plain integer arguments, no pointers.
    unsafe { setpriority(PRIO_PROCESS, pid as c_uint, nice as c_int) == 0 }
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

/// Kernel clock ticks per second (`_SC_CLK_TCK`, typically 100 on Linux).
pub fn clk_tck() -> u64 {
    const SC_CLK_TCK: c_int = 2;
    // SAFETY: sysconf takes no pointers and only reads process constants.
    let n = unsafe { sysconf(SC_CLK_TCK) };
    if n > 0 {
        n as u64
    } else {
        100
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

/// Read a thread's `sched_util_max` (0..1024) via `sched_getattr(2)`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn get_task_uclamp_max(tid: u32) -> Option<u32> {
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
    if rc == 0 { Some(attr.sched_util_max) } else { None }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn get_task_uclamp_max(_tid: u32) -> Option<u32> {
    None
}

/// Set a thread's `sched_util_max` (`0..=1024`, or `u32::MAX` to reset to the
/// kernel default and clear `user_defined` on Linux ≥ 5.11) via `sched_setattr(2)`
/// while keeping its existing scheduling policy and parameters untouched.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn set_task_uclamp_max(tid: u32, util_max: u32) -> bool {
    let want = if util_max == u32::MAX { u32::MAX } else { util_max.min(1024) };
    let mut attr = SchedAttr {
        size: std::mem::size_of::<SchedAttr>() as u32,
        sched_flags: SCHED_FLAG_KEEP_POLICY | SCHED_FLAG_KEEP_PARAMS | SCHED_FLAG_UTIL_CLAMP_MAX,
        sched_util_max: want,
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
    if rc == 0 {
        return true;
    }
    if want == u32::MAX {
        // Fallback for older kernels without -1 reset semantics.
        attr.sched_util_max = 1024;
        return unsafe {
            syscall(
                SYS_SCHED_SETATTR,
                tid as c_int,
                &mut attr as *mut SchedAttr,
                0 as c_uint,
            )
        } == 0;
    }
    false
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn set_task_uclamp_max(_tid: u32, _util_max: u32) -> bool {
    false
}

/// Unprivileged kernel PSI trigger on `/proc/pressure/memory` (`POLLPRI` wakes
/// immediately when memory stalls exceed `stall_us` within `window_us`, where
/// `window_us` is a multiple of 2 s for unprivileged callers).
pub struct PsiTrigger(OwnedFd);

impl PsiTrigger {
    pub fn open_memory(stall_us: u64, window_us: u64) -> Option<Self> {
        use std::io::Write;
        let fd = open_at(AT_FDCWD, "/proc/pressure/memory", O_RDWR | O_NONBLOCK, 0).ok()?;
        let mut f = std::fs::File::from(fd);
        let cmd = format!("some {stall_us} {window_us}\0");
        if f.write_all(cmd.as_bytes()).is_err() {
            return None;
        }
        Some(PsiTrigger(f.into()))
    }

    /// Wait up to `timeout_ms` for a PSI event (`POLLPRI`). Returns true if triggered.
    pub fn poll_wait(&self, timeout_ms: i32) -> bool {
        const POLLPRI: i16 = 0x0002;
        let mut p = PollFd {
            fd: self.0.as_raw_fd(),
            events: POLLPRI,
            revents: 0,
        };
        let rc = unsafe { poll(&mut p, 1, timeout_ms) };
        rc > 0 && (p.revents & POLLPRI) != 0
    }
}

const SCHED_OTHER: u32 = 0;

/// Read a `SCHED_OTHER` thread's EEVDF custom time slice (`sched_runtime` in ns)
/// via `sched_getattr(2)`. Returns `None` for non-`SCHED_OTHER` (RT/DL/idle)
/// threads so we never touch realtime/audio policies.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn get_task_sched_slice(tid: u32) -> Option<u64> {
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
    if rc == 0 && attr.sched_policy == SCHED_OTHER {
        Some(attr.sched_runtime)
    } else {
        None
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn get_task_sched_slice(_tid: u32) -> Option<u64> {
    None
}

/// Set a `SCHED_OTHER` thread's EEVDF custom time slice (`sched_runtime` in ns;
/// `0` restores the kernel default). Refuses non-`SCHED_OTHER` threads and
/// preserves the thread's existing `sched_nice` and uclamp settings.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn set_task_sched_slice(tid: u32, runtime_ns: u64) -> bool {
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
    if rc != 0 || attr.sched_policy != SCHED_OTHER {
        return false;
    }
    attr.size = sz;
    // Keep existing policy, nice, uclamp, and SCHED_FLAG_RESET_ON_FORK intact
    // (zeroing sched_flags would try to clear RESET_ON_FORK -> EPERM rootless).
    attr.sched_flags = SCHED_FLAG_KEEP_POLICY;
    attr.sched_runtime = runtime_ns;
    let rc2 = unsafe {
        syscall(
            SYS_SCHED_SETATTR,
            tid as c_int,
            &mut attr as *mut SchedAttr,
            0 as c_uint,
        )
    };
    rc2 == 0
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn set_task_sched_slice(_tid: u32, _runtime_ns: u64) -> bool {
    false
}

// ---------- root block device, its I/O scheduler, sched_ext ----------
//
// Read-only sysfs/procfs lookups for rootless I/O QoS: which physical disk
// backs `/` (through partitions, dm-crypt/LUKS and LVM), and which blk-mq
// scheduler it runs (only `bfq` and `mq-deadline` honor `ioprio_set`).

/// Maximum dm/md/partition hops followed from `/` down to a physical disk.
pub const BLOCK_RESOLVE_DEPTH: u32 = 4;

/// `major:minor` exactly as the kernel prints it (`259:0`).
pub fn valid_maj_min(s: &str) -> bool {
    let Some((a, b)) = s.split_once(':') else {
        return false;
    };
    let num = |x: &str| !x.is_empty() && x.len() <= 7 && x.bytes().all(|c| c.is_ascii_digit()) && x.parse::<u32>().is_ok();
    num(a) && num(b)
}

/// `gnu_dev_major` / `gnu_dev_minor` of a `st_rdev`.
pub fn dev_major_minor(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major, minor)
}

/// The `major:minor` and the mount source of `/` in a `/proc/self/mountinfo`
/// text (the last mount on `/` wins, like the kernel).
pub fn root_mount_from_mountinfo(text: &str) -> Option<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let (pre, post) = l.split_once(" - ")?;
            let f: Vec<&str> = pre.split_whitespace().collect();
            if f.len() < 5 || f[4] != "/" || !valid_maj_min(f[2]) {
                return None;
            }
            let source = post.split_whitespace().nth(1).unwrap_or("").to_string();
            Some((f[2].to_string(), source))
        })
        .last()
}

/// The active scheduler of a `/sys/block/<disk>/queue/scheduler` text:
/// `none [mq-deadline] kyber bfq` -> `mq-deadline`. A queue without an
/// elevator prints a bare `none`. Anything else -> `""`.
pub fn parse_queue_scheduler(text: &str) -> String {
    let ok = |s: &str| {
        !s.is_empty() && s.len() <= 32 && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    };
    for tok in text.split_whitespace() {
        if let Some(name) = tok.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            return if ok(name) { name.to_string() } else { String::new() };
        }
    }
    let toks: Vec<&str> = text.split_whitespace().collect();
    match toks.as_slice() {
        [only] if ok(only) => only.to_string(),
        _ => String::new(),
    }
}

/// One block device as sysfs describes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockNode {
    /// Kernel name (`nvme0n1`, `nvme0n1p2`, `dm-0`).
    pub name: String,
    /// `major:minor` of the whole disk when this node is a partition.
    pub parent: Option<String>,
    /// `major:minor` of each device under a dm/md node (`slaves/*/dev`).
    pub slaves: Vec<String>,
}

/// Where the resolver looks devices up; faked in tests.
pub trait BlockSys {
    fn node(&self, maj_min: &str) -> Option<BlockNode>;
    fn scheduler(&self, disk: &str) -> Option<String>;
}

/// Kernel names that never are a physical disk of their own.
fn virtual_block(name: &str) -> bool {
    ["dm-", "md", "loop", "zram", "ram", "nbd"].iter().any(|p| name.starts_with(p))
}

fn valid_block_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'!'))
        && name != "."
        && name != ".."
}

fn resolve_walk<S: BlockSys>(sys: &S, mm: &str, depth: u32) -> Option<(String, String)> {
    if depth > BLOCK_RESOLVE_DEPTH || !valid_maj_min(mm) {
        return None;
    }
    let n = sys.node(mm)?;
    if !valid_block_name(&n.name) {
        return None;
    }
    if let Some(p) = n.parent.as_deref() {
        return resolve_walk(sys, p, depth + 1);
    }
    if !n.slaves.is_empty() {
        // dm-crypt / LVM / md: every leg must end on the same physical disk
        // (a RAID across two disks has no single device to cap).
        let mut found: Option<(String, String)> = None;
        for s in n.slaves.iter().take(16) {
            let r = resolve_walk(sys, s, depth + 1)?;
            match &found {
                Some(f) if *f != r => return None,
                _ => found = Some(r),
            }
        }
        return found;
    }
    if virtual_block(&n.name) {
        return None;
    }
    Some((n.name, mm.to_string()))
}

/// The physical whole disk behind a block device: (kernel name, `major:minor`).
/// None when it is virtual, ambiguous, or deeper than BLOCK_RESOLVE_DEPTH.
pub fn resolve_physical_disk<S: BlockSys>(sys: &S, maj_min: &str) -> Option<(String, String)> {
    resolve_walk(sys, maj_min, 0)
}

/// (physical disk `major:minor`, its active scheduler or `""`) from a
/// mountinfo text, the `major:minor` of the root mount source when the
/// mount itself is anonymous (btrfs reports `0:NN`), and a sysfs view.
pub fn root_block_io_with<S: BlockSys>(
    sys: &S,
    mountinfo: &str,
    source_dev: impl Fn(&str) -> Option<String>,
) -> (Option<String>, String) {
    let Some((mm, source)) = root_mount_from_mountinfo(mountinfo) else {
        return (None, String::new());
    };
    let mm = if mm.starts_with("0:") {
        match source_dev(&source) {
            Some(d) if valid_maj_min(&d) && !d.starts_with("0:") => d,
            _ => return (None, String::new()),
        }
    } else {
        mm
    };
    match resolve_physical_disk(sys, &mm) {
        Some((disk, disk_mm)) => {
            let sched = sys.scheduler(&disk).map(|t| parse_queue_scheduler(&t)).unwrap_or_default();
            (Some(disk_mm), sched)
        }
        None => (None, String::new()),
    }
}

/// The live sysfs (`/sys/dev/block/<maj:min>`), read-only.
pub struct SysfsBlock;

impl BlockSys for SysfsBlock {
    fn node(&self, maj_min: &str) -> Option<BlockNode> {
        if !valid_maj_min(maj_min) {
            return None;
        }
        let base = format!("/sys/dev/block/{maj_min}");
        let uevent = crate::read_capped(&format!("{base}/uevent"), 4096)?;
        let field = |k: &str| uevent.lines().find_map(|l| l.strip_prefix(k)).map(str::to_string);
        let name = field("DEVNAME=")?;
        let parent = if field("DEVTYPE=").as_deref() == Some("partition") {
            crate::read_capped(&format!("{base}/../dev"), 64).filter(|d| valid_maj_min(d))
        } else {
            None
        };
        let mut slaves: Vec<String> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(format!("{base}/slaves")) {
            let mut names: Vec<String> = rd
                .flatten()
                .take(16)
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter(|n| valid_block_name(n))
                .collect();
            names.sort();
            for n in names {
                if let Some(d) = crate::read_capped(&format!("{base}/slaves/{n}/dev"), 64).filter(|d| valid_maj_min(d)) {
                    slaves.push(d);
                }
            }
        }
        Some(BlockNode { name, parent, slaves })
    }

    fn scheduler(&self, disk: &str) -> Option<String> {
        if !valid_block_name(disk) {
            return None;
        }
        crate::read_capped(&format!("/sys/block/{disk}/queue/scheduler"), 1024)
    }
}

/// `major:minor` of a `/dev/...` block device node (follows the
/// `/dev/mapper/*` symlink, read-only `stat`).
fn source_block_dev(source: &str) -> Option<String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    if !source.starts_with("/dev/") || source.contains("/../") || source.len() > 255 {
        return None;
    }
    let md = std::fs::metadata(source).ok()?;
    if !md.file_type().is_block_device() {
        return None;
    }
    let (ma, mi) = dev_major_minor(md.rdev());
    Some(format!("{ma}:{mi}"))
}

/// (root filesystem's physical disk `major:minor`, its active scheduler):
/// e.g. `(Some("259:0"), "none")` on Apple Silicon, `(None, "")` when the
/// root sits on something virtual or unknown.
pub fn read_root_block_io() -> (Option<String>, String) {
    // /proc/mounts style files are symlinks; read the per-process file.
    let Some(mi) = crate::read_capped("/proc/self/mountinfo", 512 * 1024) else {
        return (None, String::new());
    };
    root_block_io_with(&SysfsBlock, &mi, source_block_dev)
}

/// The running `sched_ext` scheduler (`lavd`, `bpfland`, `rusty`...) from
/// `/sys/kernel/sched_ext/state` and `/sys/kernel/sched_ext/root/ops`;
/// None when sched_ext is disabled, absent, or the name is malformed.
pub fn parse_sched_ext_ops(state: Option<&str>, ops: Option<&str>) -> Option<String> {
    if state.map(str::trim) != Some("enabled") {
        return None;
    }
    let ops = ops?.trim();
    let ok = !ops.is_empty()
        && ops.len() <= 64
        && ops.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'));
    ok.then(|| ops.to_string())
}

pub fn read_sched_ext_ops() -> Option<String> {
    let state = crate::read_capped("/sys/kernel/sched_ext/state", 64)?;
    if state != "enabled" {
        return None;
    }
    let ops = crate::read_capped("/sys/kernel/sched_ext/root/ops", 256);
    parse_sched_ext_ops(Some(&state), ops.as_deref())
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
        if ioprio_class(orig) == IOPRIO_CLASS_IDLE {
            // Live governor already demoted this test runner's background shell.
            return;
        }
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
    /// In-memory sysfs: `major:minor` -> node, disk -> scheduler text.
    #[derive(Default)]
    struct FakeBlock {
        nodes: std::collections::BTreeMap<String, BlockNode>,
        sched: std::collections::BTreeMap<String, String>,
    }

    impl FakeBlock {
        fn add(&mut self, mm: &str, name: &str, parent: Option<&str>, slaves: &[&str]) {
            self.nodes.insert(
                mm.into(),
                BlockNode {
                    name: name.into(),
                    parent: parent.map(str::to_string),
                    slaves: slaves.iter().map(|s| s.to_string()).collect(),
                },
            );
        }
    }

    impl BlockSys for FakeBlock {
        fn node(&self, mm: &str) -> Option<BlockNode> {
            self.nodes.get(mm).cloned()
        }
        fn scheduler(&self, disk: &str) -> Option<String> {
            self.sched.get(disk).cloned()
        }
    }

    #[test]
    fn queue_scheduler_parsing() {
        assert_eq!(parse_queue_scheduler("[none] mq-deadline kyber bfq"), "none");
        assert_eq!(parse_queue_scheduler("none [mq-deadline] kyber bfq"), "mq-deadline");
        assert_eq!(parse_queue_scheduler("none mq-deadline [kyber] bfq\n"), "kyber");
        assert_eq!(parse_queue_scheduler("mq-deadline kyber [bfq] none"), "bfq");
        // Queues without an elevator (Apple ANS NVMe, many NVMe) print `none`.
        assert_eq!(parse_queue_scheduler("none"), "none");
        assert_eq!(parse_queue_scheduler(""), "");
        assert_eq!(parse_queue_scheduler("none kyber"), "", "no active marker");
        assert_eq!(parse_queue_scheduler("[bad/name] none"), "");
    }

    #[test]
    fn maj_min_and_rdev_helpers() {
        assert!(valid_maj_min("259:0"));
        assert!(valid_maj_min("8:16"));
        assert!(!valid_maj_min("259"));
        assert!(!valid_maj_min("259:"));
        assert!(!valid_maj_min(":0"));
        assert!(!valid_maj_min("a:b"));
        assert!(!valid_maj_min("259:0 wbps=max"));
        // makedev(259, 2) and a large minor.
        assert_eq!(dev_major_minor((259 << 8) | 2), (259, 2));
        let big = ((300u64 & 0xfff) << 8) | ((300u64 & !0xfff) << 32) | (70000 & 0xff) | ((70000 & !0xff) << 12);
        assert_eq!(dev_major_minor(big), (300, 70000));
    }

    #[test]
    fn root_mount_parsing() {
        let mi = "22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n\
                  30 22 0:25 / /proc rw - proc proc rw\n";
        assert_eq!(root_mount_from_mountinfo(mi), Some(("259:2".into(), "/dev/nvme0n1p2".into())));
        let btrfs = "42 1 0:36 /@ / rw,noatime shared:1 - btrfs /dev/mapper/root rw,ssd\n";
        assert_eq!(root_mount_from_mountinfo(btrfs), Some(("0:36".into(), "/dev/mapper/root".into())));
        assert_eq!(root_mount_from_mountinfo("30 22 0:25 / /proc rw - proc proc rw\n"), None);
        assert_eq!(root_mount_from_mountinfo(""), None);
    }

    #[test]
    fn root_disk_resolution_through_partitions_luks_and_lvm() {
        let mut fb = FakeBlock::default();
        // nvme0n1 (259:0) <- nvme0n1p2 (259:2) <- dm-0 LUKS (253:0) <- dm-1 LVM (253:1)
        fb.add("259:0", "nvme0n1", None, &[]);
        fb.add("259:2", "nvme0n1p2", Some("259:0"), &[]);
        fb.add("253:0", "dm-0", None, &["259:2"]);
        fb.add("253:1", "dm-1", None, &["253:0"]);
        fb.sched.insert("nvme0n1".into(), "[none] mq-deadline kyber".into());
        assert_eq!(resolve_physical_disk(&fb, "259:2"), Some(("nvme0n1".into(), "259:0".into())));
        assert_eq!(resolve_physical_disk(&fb, "253:1"), Some(("nvme0n1".into(), "259:0".into())));

        // Plain ext4 on a partition.
        let mi = "22 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n";
        assert_eq!(root_block_io_with(&fb, mi, |_| None), (Some("259:0".into()), "none".into()));
        // btrfs on LUKS+LVM: the anonymous 0:NN resolves through the source node.
        let mi = "42 1 0:36 /@ / rw - btrfs /dev/mapper/root rw\n";
        let src = |s: &str| (s == "/dev/mapper/root").then(|| "253:1".to_string());
        assert_eq!(root_block_io_with(&fb, mi, src), (Some("259:0".into()), "none".into()));
        // Unresolvable source on an anonymous mount: nothing.
        assert_eq!(root_block_io_with(&fb, mi, |_| None), (None, String::new()));
        // Scheduler unreadable: the device is still known.
        fb.sched.clear();
        assert_eq!(root_block_io_with(&fb, "1 1 259:2 / / rw - ext4 /dev/x rw\n", |_| None), (Some("259:0".into()), String::new()));
    }

    #[test]
    fn root_disk_resolution_falls_back_to_none() {
        let mut fb = FakeBlock::default();
        // zram, loop and a dm device without slaves are virtual.
        fb.add("252:0", "zram0", None, &[]);
        fb.add("7:0", "loop0", None, &[]);
        fb.add("253:9", "dm-9", None, &[]);
        assert_eq!(resolve_physical_disk(&fb, "252:0"), None);
        assert_eq!(resolve_physical_disk(&fb, "7:0"), None);
        assert_eq!(resolve_physical_disk(&fb, "253:9"), None);
        // Unknown device.
        assert_eq!(resolve_physical_disk(&fb, "8:0"), None);
        // RAID1 across two disks: ambiguous.
        fb.add("8:0", "sda", None, &[]);
        fb.add("8:16", "sdb", None, &[]);
        fb.add("9:0", "md0", None, &["8:0", "8:16"]);
        assert_eq!(resolve_physical_disk(&fb, "9:0"), None);
        // LVM over two partitions of ONE disk: fine.
        fb.add("8:1", "sda1", Some("8:0"), &[]);
        fb.add("8:2", "sda2", Some("8:0"), &[]);
        fb.add("253:5", "dm-5", None, &["8:1", "8:2"]);
        assert_eq!(resolve_physical_disk(&fb, "253:5"), Some(("sda".into(), "8:0".into())));
        // Deeper than BLOCK_RESOLVE_DEPTH (a dm chain of 6): refused.
        fb.add("253:10", "dm-10", None, &["8:1"]);
        for i in 11..=15 {
            let prev = format!("253:{}", i - 1);
            fb.add(&format!("253:{i}"), &format!("dm-{i}"), None, &[prev.as_str()]);
        }
        assert_eq!(resolve_physical_disk(&fb, "253:11"), Some(("sda".into(), "8:0".into())));
        assert_eq!(resolve_physical_disk(&fb, "253:15"), None);
        // A cycle never loops forever.
        fb.add("253:20", "dm-20", None, &["253:21"]);
        fb.add("253:21", "dm-21", None, &["253:20"]);
        assert_eq!(resolve_physical_disk(&fb, "253:20"), None);
        // A malformed kernel name is refused.
        fb.add("8:32", "../etc", None, &[]);
        assert_eq!(resolve_physical_disk(&fb, "8:32"), None);
    }

    #[test]
    fn sched_ext_ops_parsing() {
        assert_eq!(parse_sched_ext_ops(Some("enabled"), Some("lavd\n")), Some("lavd".into()));
        assert_eq!(parse_sched_ext_ops(Some("enabled\n"), Some("  bpfland ")), Some("bpfland".into()));
        assert_eq!(parse_sched_ext_ops(Some("disabled"), Some("lavd")), None);
        assert_eq!(parse_sched_ext_ops(None, Some("lavd")), None);
        assert_eq!(parse_sched_ext_ops(Some("enabled"), None), None);
        assert_eq!(parse_sched_ext_ops(Some("enabled"), Some("")), None);
        assert_eq!(parse_sched_ext_ops(Some("enabled"), Some("bad name")), None);
        assert_eq!(parse_sched_ext_ops(Some("enabled"), Some(&"x".repeat(65))), None);
    }

    /// Live read on this machine: whatever it finds must be well-formed.
    #[test]
    fn live_root_block_io_is_well_formed() {
        let (dev, sched) = read_root_block_io();
        if let Some(d) = dev {
            assert!(valid_maj_min(&d));
        }
        assert!(sched.len() <= 32);
        if let Some(o) = read_sched_ext_ops() {
            assert!(!o.is_empty() && o.len() <= 64);
        }
    }

    #[test]
    fn sched_slice_round_trip_on_own_thread() {
        if let Some(orig) = get_task_sched_slice(0) {
            if set_task_sched_slice(0, 1_000_000) {
                assert_eq!(get_task_sched_slice(0), Some(1_000_000));
                assert!(set_task_sched_slice(0, orig));
                assert_eq!(get_task_sched_slice(0), Some(orig));
            }
        }
    }

    #[test]
    fn uclamp_max_round_trip_on_own_thread() {
        if let Some(orig) = get_task_uclamp_max(0) {
            if set_task_uclamp_max(0, 512) {
                assert_eq!(get_task_uclamp_max(0), Some(512));
                assert!(set_task_uclamp_max(0, orig));
                assert_eq!(get_task_uclamp_max(0), Some(orig));
            }
        }
    }
}
