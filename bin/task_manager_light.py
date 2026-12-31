"""omarchy-task-manager light engine: the same commands and JSON as the Rust
engine (bin/task-manager-rs), on the stock Python runtime, nothing to build.

Run by bin/task-manager-light.sh (python3 -I -S: isolated, no user site,
stdlib only), imported as a module so its bytecode is cached in the user's
cache directory instead of being recompiled on every call.

`watch` runs the same pressure safety net and memory governor as the Rust
engine. To stay light it skips work nobody needs: while memory is calm and
nothing is limited the governor only notes which app has the focus (no
cgroup walk), and the per-app CPU series is sampled only while the card is
open.

Same safety rules as the Rust engine: every signal goes through a pidfd,
targets are `PID` or `PID:START` (START = /proc/PID/stat starttime) and a
reused pid is refused; only cgroups inside the user's own delegated subtree
are ever written; private files live in 0700 directories opened once and
used through their descriptor (no symlinks, size caps, atomic replace).
"""

import errno
import fcntl
import json
import os
import select
import signal
import stat as st
import sys
import threading
import time

CGROOT = "/sys/fs/cgroup"
DIR_NAME = "omarchy-task-manager"
MIN_BG_RSS_KB = 30 * 1024
MIN_FREEZE_MB = 100
# Drain of a freshly frozen app: memory.reclaim chunks, how many, deadline.
FREEZE_DRAIN_CHUNK = 256 * 1024 * 1024
FREEZE_DRAIN_CHUNKS = 4
FREEZE_DRAIN_DEADLINE = 1.5
FIELD_CAP = 256
MAX_APPS = 256
MAX_CLIENTS = 1024
CAP_DEFAULT = 1024 * 1024
CAP_STATUS = 64 * 1024
CAP_CMDLINE = 256 * 1024
CAP_FDINFO = 4 * 1024
READ_CAP = 1024 * 1024
HYPR_TIMEOUT = 2.0
REPLY_CAP = 4 * 1024 * 1024
EVENT_LINE_CAP = 4096
HIST_LEN = 120
MARKER = "frozen.json"
HISTORY = "history.json"
PREFS = "prefs.json"
GOV_STATE = "governor.json"
ANR_STATE = "anr.json"
VEIL_STATE = "veil-sync.json"
EMPTY_HISTORY = '{"ts":[],"cpu":[],"mem":[],"gpu":null,"cores":[],"apps":{}}'
UID = os.getuid()
SELF = os.getpid()

# Never touch the compositor, shell, audio stack, or terminals.
EXCLUDE_COMMS = {
    "Hyprland", "quickshell", "qs", "pipewire", "wireplumber", "waybar", "hyprpaper",
    "hypridle", "hyprlock", "uwsm", "dbus-broker", "systemd", "foot",
    "alacritty", "kitty", "ghostty", "wezterm", "bash", "zsh", "fish",
    "task-manager",
    # Hyprland's own dialogs (ANR, permissions): freezing one leaks its EGL
    # memory and can cascade.
    "hyprland-dialog",
}

PREF_KEYS = {
    "barStats": "bool", "showGraphs": "bool", "graphDetail": "bool",
    "sparklines": "bool", "veils": "bool", "watchdog": "bool",
    # Open the full card on a memory emergency (off by default).
    "autoOpenOnPressure": "bool",
    "barMode": "mode", "cardW": "px", "cardH": "px", "sortBy": "sort",
    "watchMaxRam": "ram", "watchMaxCpu": "cpu", "engine": "engine",
    "governorProfile": "gov_profile", "govReclaim": "bool",
    "govAppNap": "bool", "govSessionBoost": "session_boost",
    "govIoQos": "bool", "govTimerslack": "bool",
    "govFrameGuard": "bool", "govFocusBoost": "bool",
    "disableOptimizations": "bool",
    "smoothGraphs": "bool", "graphStyle": "graph_style", "anrMode": "anr_mode",
    "parkRelaunchMode": "park_relaunch",
    "monitorSurface": "surface", "monitorLabels": "bool",
    "checkUpdates": "bool",
    "memRules": "rules_map",
}


def warn(msg):
    sys.stderr.write("task-manager: %s\n" % msg)


def out(v):
    sys.stdout.write(json.dumps(v, separators=(",", ":")) + "\n")


def cap_str(s):
    return s[:FIELD_CAP]


# ---------- kernel files ----------

def read_kernel(path, cap=CAP_DEFAULT):
    """Bounded read, no symlink on the last component, never blocks."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    except OSError:
        return None
    try:
        chunks, left = [], cap
        while left > 0:
            b = os.read(fd, min(left, 65536))
            if not b:
                break
            chunks.append(b)
            left -= len(b)
        return b"".join(chunks)
    except OSError:
        return None
    finally:
        os.close(fd)


def read_kernel_exact(path, cap=CAP_DEFAULT):
    """Like read_kernel, but returns None when the file exceeds `cap` bytes
    (never silently truncates security-sensitive reads like /proc/PID/cmdline)."""
    b = read_kernel(path, cap + 1)
    return None if b is None or len(b) > cap else b


def read_trim(path, cap=CAP_DEFAULT):
    b = read_kernel(path, cap)
    return None if b is None else b.decode("utf-8", "replace").strip()


def write_kernel(path, value):
    try:
        write_kernel_io(path, value)
        return True
    except OSError:
        return False


def write_kernel_io(path, value):
    """Same, raising the kernel's OSError (memory.reclaim: EINVAL =
    unsupported argument, EAGAIN = partial reclaim)."""
    fd = os.open(path, os.O_WRONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        os.write(fd, value.encode())
    finally:
        os.close(fd)


# ---------- private directories ----------

def _valid_name(name):
    return name not in ("", ".", "..") and "/" not in name and "\0" not in name


class Dir:
    def __init__(self, fd):
        self.fd = fd

    def read_capped(self, name, cap=READ_CAP):
        if not _valid_name(name):
            return None
        try:
            fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC,
                         dir_fd=self.fd)
        except OSError:
            return None
        try:
            s = os.fstat(fd)
            if not st.S_ISREG(s.st_mode) or s.st_uid != UID or s.st_size > cap:
                return None
            b = os.read(fd, cap + 1)
            return None if len(b) > cap else b
        except OSError:
            return None
        finally:
            os.close(fd)

    def read_string(self, name):
        b = self.read_capped(name)
        if b is None:
            return None
        try:
            return b.decode("utf-8")
        except UnicodeDecodeError:
            return None

    def write_atomic(self, name, data):
        if not _valid_name(name):
            return False
        tmp = ".%s.%s" % (name, os.urandom(8).hex())
        try:
            fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
                         0o600, dir_fd=self.fd)
        except OSError:
            return False
        try:
            view = memoryview(data)
            while view:
                view = view[os.write(fd, view):]
            os.fsync(fd)
            os.close(fd)
            fd = -1
            os.rename(tmp, name, src_dir_fd=self.fd, dst_dir_fd=self.fd)
            return True
        except OSError:
            if fd >= 0:
                os.close(fd)
            try:
                os.unlink(tmp, dir_fd=self.fd)
            except OSError:
                pass
            return False

    def missing(self, name):
        """True only when `name` positively does not exist."""
        try:
            os.stat(name, dir_fd=self.fd, follow_symlinks=False)
        except FileNotFoundError:
            return True
        except OSError:
            return False
        return False

    def remove(self, name):
        if not _valid_name(name):
            return False
        try:
            os.unlink(name, dir_fd=self.fd)
        except FileNotFoundError:
            pass
        except OSError:
            return False
        return True

    def try_lock(self, name):
        """Lock fd, None when busy; raises OSError when unusable."""
        if not _valid_name(name):
            raise OSError("bad file name")
        fd = os.open(name, os.O_RDONLY | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC,
                     0o600, dir_fd=self.fd)
        s = os.fstat(fd)
        if not st.S_ISREG(s.st_mode) or s.st_uid != UID:
            os.close(fd)
            raise OSError("lock is not a regular file we own")
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(fd)
            return None
        return fd


def _open_base(path, private):
    if not path.startswith("/"):
        raise OSError("base directory must be absolute")
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    s = os.fstat(fd)
    if not st.S_ISDIR(s.st_mode) or s.st_uid != UID or (private and s.st_mode & 0o077):
        os.close(fd)
        raise OSError("base directory is not ours (or not 0700)")
    return fd


def _open_child(base):
    try:
        try:
            os.mkdir(DIR_NAME, 0o700, dir_fd=base)
        except FileExistsError:
            pass
        fd = os.open(DIR_NAME, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
                     dir_fd=base)
    finally:
        os.close(base)
    s = os.fstat(fd)
    if not st.S_ISDIR(s.st_mode) or s.st_uid != UID:
        os.close(fd)
        raise OSError("state directory is not ours")
    if s.st_mode & 0o077:
        os.fchmod(fd, 0o700)
    return Dir(fd)


def xdg_runtime():
    rt = os.environ.get("XDG_RUNTIME_DIR", "")
    os.close(_open_base(rt, True))
    return rt


_dirs = {}


def runtime():
    if "rt" not in _dirs:
        try:
            _dirs["rt"] = _open_child(_open_base(os.environ.get("XDG_RUNTIME_DIR", ""), True))
        except OSError as e:
            warn("runtime dir unavailable: %s" % e)
            _dirs["rt"] = None
    return _dirs["rt"]


def state_dir():
    if "st" not in _dirs:
        try:
            base = os.environ.get("XDG_STATE_HOME", "")
            if not base.startswith("/"):
                home = os.environ.get("HOME", "")
                if not home.startswith("/"):
                    raise OSError("HOME must be absolute")
                base = home + "/.local/state"
            os.makedirs(base, 0o700, exist_ok=True)
            _dirs["st"] = _open_child(_open_base(base, False))
        except OSError as e:
            warn("state dir unavailable: %s" % e)
            _dirs["st"] = None
    return _dirs["st"]


def read_json(d, name):
    text = d.read_string(name) if d else None
    try:
        return json.loads(text) if text else None
    except ValueError:
        return None


# ---------- processes ----------

class Pidfd:
    """A process handle a reused pid cannot be confused with."""

    def __init__(self, pid):
        if not 0 < pid <= 0x7FFFFFFF:
            raise OSError(errno.EINVAL, "bad pid")
        self.fd = os.pidfd_open(pid)

    def signal(self, sig):
        try:
            signal.pidfd_send_signal(self.fd, sig)
            return True
        except OSError:
            return False

    def exited(self):
        try:
            return bool(select.select([self.fd], [], [], 0)[0])
        except OSError:
            return True

    def close(self):
        if self.fd >= 0:
            os.close(self.fd)
            self.fd = -1

    def __del__(self):
        self.close()


def pin(pid):
    try:
        return Pidfd(pid)
    except OSError:
        return None


# Per-pid memo: one /proc read per pid per command (per tick in `watch`).
_memo = {}


def memo_reset():
    _memo.clear()


_MISSING = object()


def _memo_get(kind, pid, fn):
    # Local value: the watch loop may clear the memo while the sweep worker
    # thread is reading it.
    key = (kind, pid)
    v = _memo.get(key, _MISSING)
    if v is _MISSING:
        v = fn(pid)
        _memo[key] = v
    return v


def comm(pid):
    return _memo_get("comm", pid, lambda p: read_trim("/proc/%d/comm" % p) or "?")


def parse_status_kb(text):
    """Parse (VmRSS, VmSwap, RssShmem) in kB from /proc/PID/status."""
    rss = swap = shmem = 0
    if text:
        for line in text.splitlines():
            if line.startswith("VmRSS:"):
                rss = _first_int(line[6:])
            elif line.startswith("VmSwap:"):
                swap = _first_int(line[7:])
            elif line.startswith("RssShmem:"):
                shmem = _first_int(line[9:])
    return rss, swap, shmem


def _status(pid):
    return parse_status_kb(read_trim("/proc/%d/status" % pid, CAP_STATUS))


def parse_smaps_rollup_pss_kb(text):
    """Parse `Pss:` (in kB) from /proc/PID/smaps_rollup, or None.

    PSS deduplicates shared binaries/libraries across multi-process families
    (Chromium, Electron, Firefox, Steam) and skips VM_PFNMAP /dev/dri/* GEM
    mappings that /proc/PID/status VmRSS/RssShmem counts on unified-memory
    drivers (e.g. Apple Silicon aurora), preventing double-counting when
    gpu_mb is added.
    """
    if not text:
        return None
    for line in text.splitlines():
        if line.startswith("Pss:"):
            parts = line[4:].split()
            if parts:
                try:
                    v = int(parts[0])
                    if v >= 0:
                        return v
                except ValueError:
                    return None
            return None
    return None


def _pss(pid):
    return parse_smaps_rollup_pss_kb(read_trim("/proc/%d/smaps_rollup" % pid, CAP_STATUS))


def pss_kb(pid):
    return _memo_get("pss", pid, _pss)


def family_mem_kb_from(samples, drm_kb):
    """Combine per-process (pss_kb_or_None, vmrss_kb, rss_shmem_kb) for a
    family whose resident DRM memory is drm_kb. Prefers smaps_rollup PSS; for
    any process falling back to VmRSS, subtracts RssShmem overlap capped at
    drm_kb so unified GPU memory is never counted twice."""
    total = 0
    fallback_shmem = 0
    for pss, vmrss, shmem in samples:
        if pss is not None:
            total += pss
        else:
            total += vmrss
            fallback_shmem += shmem
    return max(0, total - min(fallback_shmem, drm_kb))


def family_mem_kb(pids, drm_kb=0):
    samples = []
    for p in pids:
        pss = pss_kb(p)
        if pss is not None:
            samples.append((pss, 0, 0))
        else:
            samples.append((None, rss_kb(p), shmem_kb(p)))
    return family_mem_kb_from(samples, drm_kb)


def _first_int(s):
    try:
        return int(s.split()[0])
    except (IndexError, ValueError):
        return 0


def parse_drm_fdinfo(text):
    """Parse `/proc/PID/fdinfo/FD` for DRM/GEM unified GPU resident memory
    (Documentation/gpu/drm-usage-stats.rst). Returns (client_key, resident_kb) or None."""
    driver = ""
    client_id = ""
    resident_kb = 0
    found = False
    for line in text.splitlines():
        if line.startswith("drm-driver:"):
            driver = line[11:].strip()
        elif line.startswith("drm-client-id:"):
            client_id = line[14:].strip()
        elif line.startswith("drm-resident-"):
            _, sep, rest = line.partition(":")
            if not sep:
                continue
            parts = rest.split()
            if not parts:
                continue
            try:
                val = int(parts[0])
            except ValueError:
                continue
            if val < 0:
                continue
            unit = parts[1] if len(parts) > 1 else ""
            if unit in ("KiB", "kB"):
                kb = val
            elif unit in ("MiB", "MB"):
                kb = val * 1024
            elif unit in ("GiB", "GB"):
                kb = val * 1024 * 1024
            else:
                kb = val // 1024
            resident_kb += kb
            found = True
    if not found or not client_id:
        return None
    return ("%s:%s" % (driver, client_id), resident_kb)


def drm_clients_to_per_pid(entries):
    """Attribute each deduplicated (driver, client-id) DRM resident total to a
    single owning pid (first pid seen; sorted pid lists assign inherited FDs to
    the parent). Sum of values equals the family DRM total."""
    by_client = {}
    for pid, key, kb in entries:
        prev = by_client.get(key)
        if prev is None:
            by_client[key] = (pid, kb)
        elif kb > prev[1]:
            by_client[key] = (prev[0], kb)
    per_pid = {}
    for owner, kb in by_client.values():
        per_pid[owner] = per_pid.get(owner, 0) + kb
    return per_pid


def _pid_ppid_starttime(pid):
    txt = read_trim("/proc/%d/stat" % pid, 2048)
    if not txt:
        return None
    rp = txt.rfind(")")
    if rp < 0:
        return None
    fields = txt[rp + 2:].split()
    if len(fields) < 20:
        return None
    try:
        return int(fields[1]), int(fields[19])
    except ValueError:
        return None


def _collect_proc_ancestry_meta(pids):
    meta = {}
    for sp in pids:
        cur = sp
        for _ in range(64):
            if cur <= 1 or cur in meta:
                break
            ps = _pid_ppid_starttime(cur)
            if ps is None:
                break
            meta[cur] = ps
            if ps[0] == cur:
                break
            cur = ps[0]
    return meta


def resolve_drm_client_owner(holders, meta):
    """Pick the single owning PID for a shared DRM client: climbs past
    non-holder ancestors to find topmost holder root(s), breaking ties by
    earliest starttime then lowest PID."""
    hset = set(holders)
    roots = []
    for h in hset:
        has_anc = False
        cur = h
        visited = set()
        for _ in range(64):
            visited.add(cur)
            info = meta.get(cur)
            if not info:
                break
            ppid = info[0]
            if ppid <= 1 or ppid == cur or ppid in visited:
                break
            if ppid in hset:
                has_anc = True
                break
            cur = ppid
        if not has_anc:
            roots.append(h)
    if not roots:
        roots = list(hset)
    return min(roots, key=lambda p: (meta[p][1] if p in meta else (1 << 63), p)) if roots else 0


def dedup_drm_clients(entries, meta):
    """Globally deduplicate (pid, info_dict) by (driver, pdev, client_id) for
    both resident_bytes and engines_ns, attributing each client to its root owner."""
    by_c = {}
    for pid, info in entries:
        ck = (info.get("driver", ""), info.get("pdev", ""), info.get("client_id", ""))
        acc = by_c.get(ck)
        if acc is None:
            by_c[ck] = ([pid], {
                "driver": info.get("driver", ""),
                "pdev": info.get("pdev", ""),
                "client_id": info.get("client_id", ""),
                "resident_bytes": info.get("resident_bytes", 0),
                "engines_ns": dict(info.get("engines_ns") or {}),
            })
        else:
            acc[0].append(pid)
            if info.get("resident_bytes", 0) > acc[1]["resident_bytes"]:
                acc[1]["resident_bytes"] = info["resident_bytes"]
            for en, ns in (info.get("engines_ns") or {}).items():
                if ns > acc[1]["engines_ns"].get(en, 0):
                    acc[1]["engines_ns"][en] = ns
    return [(resolve_drm_client_owner(holders, meta), inf) for holders, inf in by_c.values()]


_GLOBAL_DRM_CACHE = {"ts": 0.0, "result": {}}


def global_drm_per_pid_kb():
    """Single-pass global DRM resident memory map (owning_pid -> KiB) across
    all same-UID processes, globally deduplicated by (driver, pdev, client_id).
    Cached for 1.5 s to avoid repeated full `/proc/*/fd` scans within a tick."""
    now = time.monotonic()
    if now - _GLOBAL_DRM_CACHE["ts"] < 1.5:
        return dict(_GLOBAL_DRM_CACHE["result"])
    raw = []
    my_uid = os.getuid()
    try:
        it = os.scandir("/proc")
    except OSError:
        return {}
    with it:
        for ent in it:
            if not ent.name.isdigit():
                continue
            pid = int(ent.name)
            try:
                if my_uid != 0 and ent.stat().st_uid != my_uid:
                    continue
            except OSError:
                continue
            if _is_kthread_statm(pid):
                continue
            fd_dir = "/proc/%d/fd" % pid
            try:
                fdit = os.scandir(fd_dir)
            except OSError:
                continue
            seen_c = set()
            seen = 0
            with fdit:
                for e in fdit:
                    seen += 1
                    if seen > 1024:
                        break
                    if not (e.name.isdigit() and e.name.isascii()):
                        continue
                    try:
                        target = os.readlink(e.path)
                    except OSError:
                        continue
                    if not target.startswith("/dev/dri/"):
                        continue
                    info_txt = read_trim("/proc/%d/fdinfo/%s" % (pid, e.name), CAP_FDINFO)
                    if not info_txt:
                        continue
                    parsed = parse_drm_fdinfo_full(info_txt)
                    if parsed is None:
                        continue
                    ck = (parsed["driver"], parsed["pdev"], parsed["client_id"])
                    if ck not in seen_c:
                        seen_c.add(ck)
                        raw.append((pid, parsed))
    if not raw:
        _GLOBAL_DRM_CACHE["ts"] = now
        _GLOBAL_DRM_CACHE["result"] = {}
        return {}
    meta = _collect_proc_ancestry_meta([p for p, _ in raw])
    per_pid = {}
    for owner, inf in dedup_drm_clients(raw, meta):
        kb = inf["resident_bytes"] // 1024
        if kb > 0:
            per_pid[owner] = per_pid.get(owner, 0) + kb
    _GLOBAL_DRM_CACHE["ts"] = now
    _GLOBAL_DRM_CACHE["result"] = per_pid
    return dict(per_pid)


def drm_per_pid_kb(pids, global_map=None):
    """Resident DRM/GEM unified GPU memory (KiB) per owning pid across a family,
    globally deduplicated across all processes of the current user."""
    gmap = global_drm_per_pid_kb() if global_map is None else global_map
    return {p: gmap[p] for p in set(pids) if p in gmap}


def drm_family_kb(pids, global_map=None):
    """Resident DRM/GEM unified GPU memory (KiB) across an app's family."""
    return sum(drm_per_pid_kb(pids, global_map).values())


def rss_kb(pid):
    return _memo_get("status", pid, _status)[0]


def swap_kb(pid):
    return _memo_get("status", pid, _status)[1]


def shmem_kb(pid):
    return _memo_get("status", pid, _status)[2]


def _stat_fields(pid):
    s = read_trim("/proc/%d/stat" % pid, CAP_STATUS)
    if not s:
        return None
    i = s.rfind(")")
    return s[i + 1:].split() if i >= 0 else None


def stat_fields(pid):
    return _memo_get("stat", pid, _stat_fields)


def parse_starttime(stat):
    i = stat.rfind(")")
    if i < 0:
        return None
    f = stat[i + 1:].split()
    if not f or f[0] in ("Z", "X"):
        return None
    try:
        return int(f[19])
    except (IndexError, ValueError):
        return None


def start_time(pid):
    """Uncached: identity checks must see the kernel's current answer."""
    s = read_trim("/proc/%d/stat" % pid, CAP_STATUS)
    return parse_starttime(s) if s else None


def pid_state(pid):
    f = stat_fields(pid)
    return f[0][:1] if f and f[0][:1].isalpha() else "?"


def pid_stopped(pid):
    f = _stat_fields(pid)
    return bool(f) and f[0] == "T"


def proc_jiffies(pid):
    f = stat_fields(pid)
    try:
        return int(f[11]) + int(f[12])
    except (TypeError, IndexError, ValueError):
        return 0


def pid_uid(pid):
    try:
        return os.stat("/proc/%d" % pid).st_uid
    except OSError:
        return -1


def owned_by_us(pid):
    return pid_uid(pid) == UID


def all_pids():
    """[(pid, uid)] for every process but us, one /proc pass per memo."""
    rows = _memo.get("all")
    if rows is None:
        rows = []
        for name in os.listdir("/proc"):
            if name.isdigit():
                pid = int(name)
                if pid != SELF:
                    u = pid_uid(pid)
                    if u >= 0:
                        rows.append((pid, u))
        _memo["all"] = rows
    return rows


def user_comms():
    m = _memo.get("families")
    if m is None:
        m = {}
        for pid, u in all_pids():
            if u == UID:
                m.setdefault(comm(pid), []).append(pid)
        _memo["families"] = m
    return m


def comm_family(pid):
    return list(user_comms().get(comm(pid), [])) or [pid]


def proc_cgroup(pid):
    raw = read_trim("/proc/%d/cgroup" % pid)
    if not raw or "::" not in raw:
        return None
    path = raw.split("::", 1)[1].splitlines()[0]
    return path, unit_of(path)


def unit_of(cgpath):
    return cgpath.rstrip("/").rsplit("/", 1)[-1]


def scope_safe_pure(cgpath, unit, comms):
    """A delegated leaf the freezer may stop as a whole: a .scope or .service
    of ours, outside the session, not our own daemon, and holding no process
    that must never stop (a shared terminal scope with `ghostty` in it stays
    safe; `app-*.scope` and agent scopes like `t3code-acp-*.scope` qualify)."""
    return (cg_path_ok(cgpath) and (unit.endswith(".scope") or unit.endswith(".service"))
            and "/session.slice/" not in cgpath and not cgpath.endswith("/init.scope")
            and "omarchy-task-manager" not in cgpath
            and not any(c in PROTECT_COMMS or c in EXCLUDE_COMMS for c in comms))


def scope_safe_fresh(cgpath, unit):
    """scope_safe_pure on the live cgroup, fresh (no memo): every process of
    the scope AND of every sub-cgroup below it, plus the shell by executable.
    Any unreadable membership is unsafe."""
    procs = scope_all_procs(cgpath)
    return (procs is not None and scope_safe_pure(cgpath, unit, [fresh_comm(p) for p in procs])
            and not any(is_shell_process(p) for p in procs))


def scope_safe_to_freeze(cgpath, unit):
    if not cg_path_ok(cgpath):
        return False

    def check(cg):
        procs = scope_all_procs(cg)
        # Membership unknown anywhere in the subtree = never safe to freeze.
        return (procs is not None and scope_safe_pure(cg, unit, [comm(p) for p in procs])
                and not any(is_shell_process(p) for p in procs))
    return _memo_get("safe", cgpath, check)


def unit_procs(cgpath):
    return unit_procs_opt(cgpath) or []


def unit_procs_opt(cgpath):
    """Members of a cgroup; None when cgroup.procs cannot be read (as opposed
    to [] for a cgroup that is really empty)."""
    raw = read_trim("%s%s/cgroup.procs" % (CGROOT, cgpath))
    if raw is None:
        return None
    return [int(x) for x in raw.split() if x.isdigit()]


TREE_MAX_CGROUPS = 1024
TREE_MAX_DEPTH = 16


def tree_procs(root, children, procs):
    """Every process of `root` and all its descendant cgroups, through
    children(cg) (sub-cgroup names) and procs(cg) (cgroup.procs). None on ANY
    read error or past the bounds: failed membership reads are unsafe."""
    out, stack, seen = set(), [(root, 0)], 0
    while stack:
        cg, depth = stack.pop()
        seen += 1
        if seen > TREE_MAX_CGROUPS or depth > TREE_MAX_DEPTH:
            return None
        p = procs(cg)
        kids = children(cg) if p is not None else None
        if p is None or kids is None:
            return None
        out.update(p)
        stack.extend(("%s/%s" % (cg, k), depth + 1) for k in kids)
    return sorted(out)


def cg_children(cg):
    """Sub-cgroup names of `cg` (directories only); None on any error."""
    try:
        out = []
        with os.scandir(CGROOT + cg) as it:
            for e in it:
                if e.is_dir(follow_symlinks=False):
                    if e.name in ("", ".", "..") or "/" in e.name:
                        return None
                    out.append(e.name)
        return out
    except OSError:
        return None


def scope_all_procs(cgpath):
    """Every process a freeze of `cgpath` stops (its whole subtree); None
    when any membership is unreadable."""
    if not cg_path_ok(cgpath):
        return None
    return tree_procs(cgpath, cg_children, unit_procs_opt)


def is_shell_name(n):
    return n in ("quickshell", "qs")


def is_shell_process(pid):
    """The Omarchy shell by comm OR executable (a renamed comm cannot hide
    it); an upgraded binary reads back as "<path> (deleted)"."""
    if is_shell_name(read_trim("/proc/%d/comm" % pid) or ""):
        return True
    try:
        exe = os.readlink("/proc/%d/exe" % pid)
    except OSError:
        return False
    if exe.endswith(" (deleted)"):
        exe = exe[:-len(" (deleted)")]
    return is_shell_name(os.path.basename(exe))


def family_scopes(family):
    seen = []
    for p in family:
        cg = proc_cgroup(p)
        if cg and all(u != cg[1] for _, u in seen) and scope_safe_to_freeze(*cg):
            seen.append(cg)
    if any(u.endswith(".scope") for _, u in seen):
        seen = [(cg, u) for cg, u in seen if u.endswith(".scope")]
    return seen


def filter_family_for_scopes(family, scopes):
    if not any(u.endswith(".scope") for _, u in scopes):
        return family
    out = []
    for p in family:
        cg = proc_cgroup(p)
        if cg and cg[1].endswith(".service"):
            continue
        out.append(p)
    return out


def scope_has_fuse(pids):
    for p in list(pids)[:64]:
        fd_dir = "/proc/%d/fd" % p
        try:
            names = os.listdir(fd_dir)[:128]
        except OSError:
            continue
        for name in names:
            try:
                if os.readlink(os.path.join(fd_dir, name)) == "/dev/fuse":
                    return True
            except OSError:
                continue
    return False


def scope_frozen(cgpath):
    return read_trim("%s%s/cgroup.freeze" % (CGROOT, cgpath)) == "1"


def mem_current(cgpath):
    try:
        return int(read_trim("%s%s/memory.current" % (CGROOT, cgpath)) or 0)
    except ValueError:
        return 0


def user_root():
    return "/user.slice/user-%d.slice/user@%d.service" % (UID, UID)


def cg_path_ok(cgpath):
    return (isinstance(cgpath, str) and cgpath.startswith(user_root() + "/")
            and not any(c in (".", "..") for c in cgpath.split("/")) and "\0" not in cgpath)


def cg_write(cgpath, name, value):
    return cg_path_ok(cgpath) and write_kernel("%s%s/%s" % (CGROOT, cgpath, name), value)


# memory.reclaim's `swappiness=` argument: a number since Linux 6.8, `max`
# (anonymous pages only) since 6.16. Each form is cleared the first time the
# kernel rejects it (EINVAL); never re-tried in this process.
_SWAPPINESS = [True]
_SWAPPINESS_MAX = [True]

# Requested swappiness meaning "anonymous pages only", sent as
# `swappiness=max`. With the multi-gen LRU (on by default on Omarchy) any
# number below 200 evicts an idle cgroup's file pages first: measured on
# 7.3.6, `swappiness=180` took 289 MiB of mapped file and 0 MiB anonymous
# from an idle process, so "compress cold memory" has to ask for this.
SWAPPINESS_ANON_ONLY = 201

# What one memory.reclaim request carries (see reclaim_arg): nothing to
# write, no argument, `swappiness=max`, or a number.
RECLAIM_SKIP, RECLAIM_PLAIN, RECLAIM_MAX = "skip", "plain", "max"


def swappiness_supported():
    return _SWAPPINESS[0]


def swappiness_max_supported():
    return _SWAPPINESS_MAX[0]


def reclaim_arg(requested, swap_free_mb, num_ok, max_ok):
    """The argument for a request of `requested` swappiness. An
    anonymous-only request needs free swap/zram and a kernel that can aim at
    anonymous pages; otherwise it is skipped, because a plain reclaim would
    drop the file cache it means to spare. Any other request degrades to
    plain."""
    room = swap_free_mb > 64
    if requested >= SWAPPINESS_ANON_ONLY:
        if not room or not (max_ok or num_ok):
            return RECLAIM_SKIP
        return RECLAIM_MAX if max_ok else 200
    if requested > 0 and room and num_ok:
        return min(requested, 200)
    return RECLAIM_PLAIN


def reclaim_payload(nbytes, arg):
    if arg == RECLAIM_MAX:
        return "%d swappiness=max" % nbytes
    if arg in (RECLAIM_PLAIN, RECLAIM_SKIP):
        return str(nbytes)
    return "%d swappiness=%d" % (nbytes, arg)


def reclaim_with(write, nbytes, arg, num_ok, max_ok):
    """One memory.reclaim request through `write`. EINVAL means the kernel
    does not know the argument: that form is marked unsupported and the
    request retried at once, `max` as 200 (anonymous first) and a number as
    plain. An anonymous-only request is never retried plain. EAGAIN (partial
    reclaim) is normal and not a reason to retry."""
    def attempt(a):
        # True = written, False = failed, None = argument rejected (EINVAL).
        try:
            write(reclaim_payload(nbytes, a))
            return True
        except OSError as e:
            return None if e.errno == errno.EINVAL else False

    if arg == RECLAIM_SKIP:
        return False
    if arg == RECLAIM_PLAIN:
        return attempt(RECLAIM_PLAIN) is True
    if arg == RECLAIM_MAX:
        r = attempt(RECLAIM_MAX)
        if r is not None:
            return r
        max_ok[0] = False
        r = attempt(200)
        if r is None:
            num_ok[0] = False
            return False
        return r
    r = attempt(arg)
    if r is not None:
        return r
    num_ok[0] = False
    return attempt(RECLAIM_PLAIN) is True


def swap_free_mb():
    m = mem_info()
    return max(m[4] - m[5], 0)


def swap_current(cgpath):
    try:
        return int(read_trim("%s%s/memory.swap.current" % (CGROOT, cgpath)) or 0)
    except ValueError:
        return 0


def reclaim_possible(swappiness, free_swap_mb):
    """Whether a request of `swappiness` can do anything right now (an
    anonymous-only one needs swap room and kernel support)."""
    return reclaim_arg(swappiness, free_swap_mb, _SWAPPINESS[0], _SWAPPINESS_MAX[0]) != RECLAIM_SKIP


def cg_reclaim_stats(cgpath, nbytes, swappiness):
    """Ask the kernel to reclaim `nbytes` from one of our cgroups. Returns
    (freed, swapped): the drop of memory.current, never credited above the
    request and including dropped file cache, and the growth of
    memory.swap.current, which is what really went to swap/zram."""
    if nbytes <= 0 or not cg_path_ok(cgpath):
        return 0, 0
    arg = reclaim_arg(swappiness, swap_free_mb(), _SWAPPINESS[0], _SWAPPINESS_MAX[0])
    if arg == RECLAIM_SKIP:
        return 0, 0
    before = mem_current(cgpath)
    swap_before = swap_current(cgpath)
    path = "%s%s/memory.reclaim" % (CGROOT, cgpath)
    reclaim_with(lambda v: write_kernel_io(path, v), nbytes, arg, _SWAPPINESS, _SWAPPINESS_MAX)
    return (credited_drop(before, mem_current(cgpath), nbytes),
            swapped_growth(swap_before, swap_current(cgpath), before))


def cg_reclaim(cgpath, nbytes, swappiness):
    """Bytes freed by one reclaim request (see cg_reclaim_stats)."""
    return cg_reclaim_stats(cgpath, nbytes, swappiness)[0]


def cg_reclaim_file_only(cgpath, nbytes):
    """File-cache-only reclaim (`swappiness=0`): used when zram is full so cold
    file pages can still be reclaimed with zero disk-swap spill."""
    if nbytes <= 0 or not cg_path_ok(cgpath) or not swappiness_supported():
        return 0
    before = mem_current(cgpath)
    path = "%s%s/memory.reclaim" % (CGROOT, cgpath)
    try:
        write_kernel_io(path, "%d swappiness=0" % nbytes)
    except OSError as e:
        if e.errno == errno.EINVAL:
            _SWAPPINESS[0] = False
            return 0
    return credited_drop(before, mem_current(cgpath), nbytes)


def swapped_growth(before, after, held):
    """Swap growth credited to a reclaim: never more than the cgroup held."""
    return min(max(after - before, 0), held)


def credited_drop(before, after, requested):
    """Freed bytes, never credited above the request (processes exiting
    meanwhile also shrink memory.current)."""
    return min(max(before - after, 0), requested)


def vm_swappiness():
    try:
        return int(read_trim("/proc/sys/vm/swappiness") or "")
    except ValueError:
        return -1


def signal_member(pid, family_comm, sig):
    """Pin first, then re-check comm and owner, then signal."""
    fd = pin(pid)
    if not fd:
        return False
    if read_trim("/proc/%d/comm" % pid) != family_comm or not owned_by_us(pid):
        return False
    return fd.signal(sig)


def signal_pid(pid, start, sig):
    fd = pin(pid)
    if not fd:
        return False
    now = start_time(pid)
    if now is None or (start is not None and start != now):
        return False
    return fd.signal(sig)


# ---------- marker: what WE froze ----------
# frozen.json: {"pids": [[pid, start]], "scopes": [cgpath], "high": {cgpath:
# {"orig": "max"|digits, "wrote": n}}}: per frozen scope, the memory.high our
# freeze squeeze replaced and the value it wrote (same format as the Rust
# engine). Every transition runs under the runtime state.lock, shared with
# the Rust engine.

STATE_LOCK = "state.lock"
LOCK_WAIT = 2.0
_lock_tls = threading.local()


def lock_wait(d, name, wait):
    """flock `name` in `d`, retrying for at most `wait` s; fd or None."""
    deadline = time.monotonic() + wait
    while True:
        try:
            fd = d.try_lock(name)
        except OSError:
            return None
        if fd is not None:
            return fd
        if time.monotonic() >= deadline:
            return None
        time.sleep(.01)


class LockUnavailable(Exception):
    """state.lock could not be taken within LOCK_WAIT: the transition is
    aborted, never run unlocked."""


class state_lock:
    """Hold state.lock (re-entrant per thread, like the Rust StateGuard).
    Raises LockUnavailable from __enter__ when it cannot be taken."""

    def __enter__(self):
        depth = getattr(_lock_tls, "depth", 0)
        if depth == 0:
            d = runtime()
            fd = lock_wait(d, STATE_LOCK, LOCK_WAIT) if d else None
            if fd is None:
                warn("state lock unavailable; nothing done")
                raise LockUnavailable()
            _lock_tls.fd = fd
        _lock_tls.depth = depth + 1
        return self

    def __exit__(self, *exc):
        _lock_tls.depth -= 1
        if _lock_tls.depth == 0 and getattr(_lock_tls, "fd", None) is not None:
            os.close(_lock_tls.fd)
            _lock_tls.fd = None
        return False


def valid_high(o):
    """A memory.high value we may write back: "max" or a byte count."""
    return isinstance(o, str) and (o == "max" or (o.isdigit() and o.isascii() and 0 < len(o) <= 20))


MARKER_CAP = 4096


def marker_tidy(m):
    """Records only for scopes still marked."""
    scopes = set(m["scopes"])
    m["high"] = {k: r for k, r in m["high"].items() if k in scopes}
    m["legacy"] = [cg for cg in m.get("legacy", []) if cg in scopes and cg not in m["high"]]
    m["scope_gen"] = {k: g for k, g in m.get("scope_gen", {}).items() if k in scopes}
    pids = {p for p, _ in m["pids"]}
    m["pid_gen"] = {p: g for p, g in m.get("pid_gen", {}).items() if p in pids}
    return m


U64_MAX = (1 << 64) - 1


def _is_u64(v):
    return isinstance(v, int) and not isinstance(v, bool) and 0 <= v <= U64_MAX


def _parse_u64_str(s):
    """Parse an ASCII decimal u64 without hitting Python's int-to-str digit
    limit (4300 digits raises ValueError if unchecked before int())."""
    if not (isinstance(s, str) and s and s.isascii() and s.isdigit()):
        return None
    stripped = s.lstrip("0") or "0"
    if len(stripped) > 20:
        return None
    n = int(stripped)
    return n if n <= U64_MAX else None


def marker_parse(v):
    """frozen.json. v2 (a "high" key): a scope without a record was never
    squeezed and its memory.high is never written back. v1 (no "high" key at
    all): ownership of memory.high is ambiguous and preserved on thaw."""
    m = {"pids": [], "scopes": [], "high": {}, "legacy": [], "gen": 0, "scope_gen": {}, "pid_gen": {}}
    if not isinstance(v, dict):
        return m
    for x in (v.get("pids") if isinstance(v.get("pids"), list) else [])[:MARKER_CAP]:
        if isinstance(x, list) and len(x) == 2 and _is_u64(x[0]) and _is_u64(x[1]):
            m["pids"].append((x[0], x[1]))
    m["scopes"] = [s for s in (v.get("scopes") if isinstance(v.get("scopes"), list) else [])[:MARKER_CAP]
                   if cg_path_ok(s)]
    g0 = v.get("gen")
    if _is_u64(g0):
        m["gen"] = g0
    sg = v.get("scope_gen")
    if isinstance(sg, dict):
        for cg, g in list(sg.items())[:MARKER_CAP]:
            if cg in m["scopes"] and _is_u64(g):
                m["scope_gen"][cg] = g
                m["gen"] = max(m["gen"], g)
    pg = v.get("pid_gen")
    if isinstance(pg, dict):
        pid_set = {p for p, _ in m["pids"]}
        for ps, g in list(pg.items())[:MARKER_CAP]:
            pid = ps if _is_u64(ps) else _parse_u64_str(ps)
            if pid is not None and pid in pid_set and _is_u64(g):
                m["pid_gen"][pid] = g
                m["gen"] = max(m["gen"], g)
    if "high" in v:
        high = v.get("high")
        for cg, rec in (list(high.items())[:MARKER_CAP] if isinstance(high, dict) else []):
            if cg in m["scopes"] and isinstance(rec, dict) and valid_high(rec.get("orig")):
                w = rec.get("wrote")
                if _is_u64(w):
                    m["high"][cg] = (rec["orig"], w)
        leg = v.get("legacy")
        m["legacy"] = [x for x in (leg if isinstance(leg, list) else [])[:MARKER_CAP] if isinstance(x, str)]
    else:
        m["legacy"] = list(m["scopes"])
    return marker_tidy(m)


def marker_json(m):
    scopes = set(m["scopes"])
    pids = {p for p, _ in m["pids"]}
    return {"pids": [list(p) for p in m["pids"]], "scopes": list(m["scopes"]),
            "high": {cg: {"orig": o, "wrote": w} for cg, (o, w) in m["high"].items() if cg in scopes},
            "legacy": [cg for cg in m.get("legacy", []) if cg in scopes],
            "gen": m.get("gen", 0),
            "scope_gen": {cg: g for cg, g in m.get("scope_gen", {}).items() if cg in scopes},
            "pid_gen": {str(p): g for p, g in m.get("pid_gen", {}).items() if p in pids}}


def marker_parse_strict(v):
    """Strict schema check for persisted frozen.json: requires both `pids`
    and `scopes` arrays, validates every container/element type, cap, and u64
    bound, and enforces referential integrity so dangling `high`/`scope_gen`/
    `legacy`/`pid_gen` records can never be silently dropped as empty."""
    if not isinstance(v, dict):
        return None
    if "pids" not in v or "scopes" not in v:
        return None
    pv = v["pids"]
    if not isinstance(pv, list) or len(pv) > MARKER_CAP:
        return None
    pid_set = set()
    for x in pv:
        if not (isinstance(x, list) and len(x) == 2 and _is_u64(x[0]) and _is_u64(x[1])):
            return None
        pid_set.add(x[0])
    sv = v["scopes"]
    if not isinstance(sv, list) or len(sv) > MARKER_CAP:
        return None
    scope_set = set()
    for x in sv:
        if not isinstance(x, str) or not cg_path_ok(x):
            return None
        scope_set.add(x)
    if "gen" in v and not _is_u64(v["gen"]):
        return None
    if "scope_gen" in v:
        sg = v["scope_gen"]
        if not isinstance(sg, dict) or len(sg) > MARKER_CAP:
            return None
        for cg, g in sg.items():
            if not isinstance(cg, str) or not cg_path_ok(cg) or cg not in scope_set or not _is_u64(g):
                return None
    if "pid_gen" in v:
        pg = v["pid_gen"]
        if not isinstance(pg, dict) or len(pg) > MARKER_CAP:
            return None
        for ps, g in pg.items():
            pid = _parse_u64_str(ps)
            if pid is None or pid not in pid_set or not _is_u64(g):
                return None
    if "high" in v:
        hv = v["high"]
        if not isinstance(hv, dict) or len(hv) > MARKER_CAP:
            return None
        for cg, rec in hv.items():
            if (not isinstance(cg, str) or not cg_path_ok(cg) or cg not in scope_set
                    or not isinstance(rec, dict) or not valid_high(rec.get("orig"))
                    or not _is_u64(rec.get("wrote"))):
                return None
    if "legacy" in v:
        lv = v["legacy"]
        if not isinstance(lv, list) or len(lv) > MARKER_CAP:
            return None
        for x in lv:
            if not isinstance(x, str) or not cg_path_ok(x) or x not in scope_set:
                return None
    return marker_parse(v)


def marker_load_opt():
    """frozen.json, telling "no file" (empty marker) from "could not read or
    parse it" (None)."""
    d = runtime()
    if not d:
        return None
    text = d.read_string(MARKER)
    if text is None:
        return marker_parse({}) if d.missing(MARKER) else None
    try:
        v = json.loads(text)
    except ValueError:
        return None
    return marker_parse_strict(v)


def marker_load():
    m = marker_load_opt()
    return m if m is not None else marker_parse({})


def marker_store(m):
    """Persist frozen.json; False when oversized (> READ_CAP) or write fails."""
    d = runtime()
    if not d:
        return False
    data = json.dumps(marker_json(m), separators=(",", ":")).encode()
    if len(data) > READ_CAP:
        return False
    return bool(d.write_atomic(MARKER, data))


def marker_read():
    m = marker_load()
    return m["pids"], m["scopes"]


def marker_try_update(fn):
    """Read-modify-write of frozen.json under the shared state lock. None when
    the lock could not be taken, frozen.json could not be read, `fn` returned
    False (e.g. capacity reached), or the write failed."""
    try:
        with state_lock():
            m = marker_load_opt()
            if m is None:
                return None
            before = marker_json(m)
            if fn(m) is False:
                return None
            marker_tidy(m)
            if marker_json(m) != before and not marker_store(m):
                return None
            return m
    except LockUnavailable:
        return None


def marker_update(fn):
    def wrap(m):
        fn(m)
        return True
    return marker_try_update(wrap)


def marker_pids():
    return [p for p, s in marker_read()[0] if start_time(p) == s]


def marker_units():
    return [unit_of(s) for s in marker_read()[1]]


def marker_add(pid):
    s = start_time(pid)
    if s is not None:
        marker_add_pid(pid, s)


def marker_add_pid_gen(pid, start):
    """Record a stopped pid (enforcing MARKER_CAP) and bump its generation."""
    out = [None]

    def f(m):
        already = any(p == pid for p, _ in m["pids"])
        if not already and len(m["pids"]) >= MARKER_CAP:
            return False
        m["pids"] = [p for p in m["pids"] if p[0] != pid] + [(pid, start)]
        m["gen"] = min(m.get("gen", 0) + 1, U64_MAX)
        m["pid_gen"][pid] = m["gen"]
        out[0] = m["gen"]
        return True
    return out[0] if marker_try_update(f) is not None else None


def marker_add_pid(pid, start):
    """Record a stopped pid; False when frozen.json could not be updated."""
    return marker_add_pid_gen(pid, start) is not None


def marker_remove(pid):
    def f(m):
        m["pids"] = [p for p in m["pids"] if p[0] != pid]
    return marker_update(f) is not None


def marker_add_scope_gen(cgpath):
    """Record a frozen scope (enforcing MARKER_CAP) and bump its generation."""
    out = [None]

    def f(m):
        already = cgpath in m["scopes"]
        if not already and len(m["scopes"]) >= MARKER_CAP:
            return False
        if not already:
            m["scopes"].append(cgpath)
        m["gen"] = min(m.get("gen", 0) + 1, U64_MAX)
        m["scope_gen"][cgpath] = m["gen"]
        out[0] = m["gen"]
        return True
    return out[0] if marker_try_update(f) is not None else None


def marker_add_scope(cgpath):
    """Record a frozen scope; False when frozen.json could not be updated."""
    return marker_add_scope_gen(cgpath) is not None


# What the kernel says about a marked scope or pid.
SEEN_GONE, SEEN_RUNNING, SEEN_STOPPED, SEEN_UNKNOWN = "gone", "running", "stopped", "unknown"


def scope_seen(cg):
    try:
        os.stat(CGROOT + cg)
    except FileNotFoundError:
        return SEEN_GONE
    except OSError:
        return SEEN_UNKNOWN
    freeze = read_trim("%s%s/cgroup.freeze" % (CGROOT, cg))
    events = read_trim("%s%s/cgroup.events" % (CGROOT, cg))
    if freeze is None or events is None:
        return SEEN_UNKNOWN
    if freeze == "0" and "frozen 1" not in events.splitlines():
        return SEEN_RUNNING
    return SEEN_STOPPED


def parse_state_start(stat):
    i = stat.rfind(")")
    if i < 0:
        return None
    f = stat[i + 1:].split()
    if not f:
        return None
    try:
        start = int(f[19])
    except (IndexError, ValueError):
        start = None
    return f[0][:1], start


SIGSTOP_BIT = 1 << (19 - 1)


def sigstop_pending(status):
    """SIGSTOP pending in /proc/PID/status SigPnd:/ShdPnd: (delivered, not
    acted on yet); None when neither mask can be read."""
    seen = False
    for line in (status or "").splitlines():
        key, _, val = line.partition(":")
        if key in ("SigPnd", "ShdPnd"):
            try:
                mask = int(val.strip(), 16)
            except ValueError:
                return None
            seen = True
            if mask & SIGSTOP_BIT:
                return True
    return False if seen else None


def status_stopped(status):
    for line in (status or "").splitlines():
        if line.startswith("State:"):
            v = line[6:].strip()
            return bool(v) and v[0] in ("T", "t")
    return False


def classify_pid_pair(stat1, gone, status, stat2, start):
    """What the kernel says about a marked pid, from stat1 before status,
    whether /proc/PID is gone, status text, and stat2 re-read AFTER status
    so a SIGSTOP landing between stat1 and status is never dropped."""
    if stat1 is None:
        return SEEN_GONE if gone else SEEN_UNKNOWN
    r = parse_state_start(stat1)
    if r is None:
        return SEEN_UNKNOWN
    state, st_ = r
    if state in ("Z", "X") or (st_ is not None and st_ != start):
        return SEEN_GONE
    if st_ is None:
        return SEEN_UNKNOWN
    if state in ("T", "t") or status_stopped(status):
        return SEEN_STOPPED
    pnd = sigstop_pending(status)
    if pnd is True:
        return SEEN_STOPPED
    if pnd is False:
        if stat2 is None:
            return SEEN_GONE if gone else SEEN_UNKNOWN
        r2 = parse_state_start(stat2)
        if r2 is None:
            return SEEN_UNKNOWN
        s2, st2 = r2
        if s2 in ("Z", "X") or (st2 is not None and st2 != start):
            return SEEN_GONE
        if st2 is None:
            return SEEN_UNKNOWN
        return SEEN_STOPPED if s2 in ("T", "t") else SEEN_RUNNING
    return SEEN_GONE if gone else SEEN_UNKNOWN


def classify_pid(stat, gone, status, start):
    return classify_pid_pair(stat, gone, status, stat, start)


def proc_gone(pid):
    try:
        os.stat("/proc/%d" % pid)
    except FileNotFoundError:
        return True
    except OSError:
        return False
    return False


def pid_seen(pid, start):
    stat1 = read_trim("/proc/%d/stat" % pid, CAP_STATUS)
    status = read_trim("/proc/%d/status" % pid, CAP_STATUS) if stat1 is not None else None
    first = classify_pid(stat1, False, status, start)
    stat2 = read_trim("/proc/%d/stat" % pid, CAP_STATUS) if first == SEEN_RUNNING else stat1
    gone = (stat1 is None or status is None or stat2 is None) and proc_gone(pid)
    return classify_pid_pair(stat1, gone, status, stat2, start)


def reconcile_pure(m, scope, pid):
    """Drop marker entries the kernel contradicts (vanished or externally
    resumed scopes; pids gone, reused or running again); keep the ones we
    cannot read now. Returns (next, thawed scopes that still exist)."""
    nxt = {"pids": [], "scopes": [], "high": dict(m["high"]), "legacy": list(m.get("legacy", [])),
           "gen": m.get("gen", 0), "scope_gen": dict(m.get("scope_gen", {})),
           "pid_gen": dict(m.get("pid_gen", {}))}
    thawed = []
    for cg in m["scopes"]:
        seen = scope(cg)
        if seen == SEEN_RUNNING:
            thawed.append(cg)
        elif seen != SEEN_GONE:
            nxt["scopes"].append(cg)
    nxt["pids"] = [(p, s) for p, s in m["pids"] if pid(p, s) in (SEEN_STOPPED, SEEN_UNKNOWN)]
    return marker_tidy(nxt), thawed


def reconcile_markers():
    """Reconcile frozen.json with the kernel (under the state lock), so a
    stale entry can never keep the ANR dialog off forever."""
    try:
        with state_lock():
            m = marker_load_opt()
            if m is None or (not m["scopes"] and not m["pids"]):
                return
            nxt, thawed = reconcile_pure(m, scope_seen, pid_seen)
            for cg in thawed:
                # Resumed by someone else: our squeeze must not starve it. A
                # limit we could not put back keeps its record for later.
                if not restore_scope_high(cg, m):
                    nxt["scopes"].append(cg)
                    if cg in m["high"]:
                        nxt["high"][cg] = m["high"][cg]
                    if cg in m.get("legacy", []):
                        nxt["legacy"].append(cg)
                    if cg in m.get("scope_gen", {}):
                        nxt["scope_gen"][cg] = m["scope_gen"][cg]
            if marker_json(nxt) != marker_json(m):
                marker_store(nxt)
    except LockUnavailable:
        return


HIGH_ALIGN = 64 * 1024


def align_high(v):
    """memory.high is page-granular; 64 KiB-aligned values read back exactly
    on 4K/16K/64K pages, which is how our own value is recognised."""
    return v & ~(HIGH_ALIGN - 1)


def high_restore_value(cur, rec, legacy, legacy_floor):
    """What a thaw writes back to memory.high, if anything: the recorded
    original while the live value is still ours. A legacy v1 marker wrote a
    variable clamp(cur/4, 96M, 512M) without recording the original, so
    ambiguous v1 limits are preserved rather than guessing "max". A v2 scope
    without a record was never touched: nothing."""
    try:
        cur = int(cur)
    except (TypeError, ValueError):
        return None
    if rec is not None:
        return rec[0] if cur == rec[1] else None
    return None


HIGH_DONE, HIGH_FAIL, HIGH_AMBIGUOUS = "done", "fail", "ambiguous"


def high_plan(exists, cur, rec, legacy, floor):
    """HIGH_DONE (nothing of ours left), HIGH_AMBIGUOUS (legacy v1 finite
    limit preserved), HIGH_FAIL (cannot tell now: keep the record) or the
    value to write. `exists` False = vanished, None = unreadable."""
    if rec is None and not legacy:
        return HIGH_DONE
    if exists is False:
        return HIGH_DONE
    if exists is None or cur is None:
        return HIGH_FAIL
    if rec is None and legacy:
        return HIGH_AMBIGUOUS if cur.isdigit() else HIGH_DONE
    v = high_restore_value(cur, rec, legacy, floor)
    return HIGH_DONE if v is None else v


def cg_exists(cg):
    try:
        os.stat(CGROOT + cg)
        return True
    except FileNotFoundError:
        return False
    except OSError:
        return None


def restore_scope_high(cg, m):
    """Undo our freeze squeeze on `cg` (per `m`'s record). True only when
    nothing of ours is left: not ours, vanished, changed since, ambiguous
    legacy limit preserved, or the original was written back."""
    cur = read_trim("%s%s/memory.high" % (CGROOT, cg))
    plan = high_plan(cg_exists(cg), cur, m["high"].get(cg),
                     cg in m.get("legacy", []), MemProfile.current().freeze_floor_bytes())
    if plan == HIGH_DONE:
        return True
    if plan == HIGH_AMBIGUOUS:
        warn("preserving memory.high=%s on legacy frozen scope %s (pre-v2 marker has no recorded original limit)"
             % (cur, unit_of(cg)))
        return True
    if plan == HIGH_FAIL:
        return cg_exists(cg) is False
    return cg_write(cg, "memory.high", plan) or cg_exists(cg) is False


def squeeze_record(m, cg, cur, v):
    """Record (orig, wrote) for a squeeze of `cg` to `v`; the value to write,
    or None (not ours any more, original unknown, already as tight)."""
    if cg not in m["scopes"] or not valid_high(cur):
        return None
    rec = m["high"].get(cg)
    if rec is not None and cur.isdigit() and int(cur) == rec[1]:
        orig = rec[0]       # re-squeeze: keep the first original
    else:
        if cur.isdigit() and int(cur) <= v:
            return None
        orig = cur
    m["high"][cg] = (orig, v)
    return v


def squeeze_high(cg, floor):
    """Lower memory.high of a scope we froze, all under the state lock: the
    scope must still be marked AND live-frozen, what the write replaces is
    recorded BEFORE the write, and a failed write drops the record again. A
    limit already at or below the target is left alone, never recorded."""
    try:
        with state_lock():
            if not scope_frozen(cg):
                return False        # thawed meanwhile
            v = align_high(floor)
            cur = read_trim("%s%s/memory.high" % (CGROOT, cg))
            m = marker_load_opt()
            if m is None:
                return False
            before = marker_json(m)
            w = squeeze_record(m, cg, cur, v)
            if w is None:
                return True         # untouched
            changed = marker_json(m) != before
            if changed and not marker_store(m):
                return False
            if cg_write(cg, "memory.high", str(w)):
                return True
            if changed:
                marker_store(marker_parse(before))
            return False
    except LockUnavailable:
        return False


def cg_within(cg, scope):
    """`cg` is `scope` or one of its sub-cgroups."""
    return cg == scope or cg.startswith(scope + "/")


def cg_overlaps(a, b):
    """True when two cgroup paths overlap (equal, ancestor, or descendant)."""
    return cg_within(a, b) or cg_within(b, a)


def scope_fully_frozen(cgpath):
    """True only once cgroup.freeze=1 AND cgroup.events confirms `frozen 1`."""
    if not scope_frozen(cgpath):
        return False
    ev = read_trim("%s%s/cgroup.events" % (CGROOT, cgpath)) or ""
    return any(l.strip() == "frozen 1" for l in ev.splitlines())


def frozen_addrs_pure(wins, m, pid_live, cgroup_of, scope_live):
    """Addresses (of (pid, address) pairs) whose process WE froze AND that are
    still frozen right now: a marked, live-stopped pid, or a pid inside a
    marked scope whose freeze completed (`frozen 1`)."""
    live_scopes = [cg for cg in m["scopes"] if scope_live(cg)]
    out = set()
    for pid, addr in wins:
        if any(p == pid and pid_live(p, s) for p, s in m["pids"]):
            out.add(addr)
            continue
        cg = cgroup_of(pid)
        if cg and any(cg_within(cg, s) for s in live_scopes):
            out.add(addr)
    return out


def pid_fully_stopped_stat(stat, start):
    """True only when /proc/<pid>/stat confirms the same process is ACTUALLY
    stopped ('T'/'t'), not merely queued with a pending SIGSTOP."""
    r = parse_state_start(stat) if stat is not None else None
    return r is not None and r[0] in ("T", "t") and r[1] == start


def pid_fully_stopped(pid, start):
    return pid_fully_stopped_stat(read_trim("/proc/%d/stat" % pid, CAP_STATUS), start)


def frozen_window_addrs(wins):
    m = marker_load_opt()
    if m is None:
        return set()
    addrs = frozen_addrs_pure(wins, m, pid_fully_stopped,
                              lambda p: (proc_cgroup(p) or (None,))[0], scope_fully_frozen)
    pk = park_window_addrs()
    return (addrs - pk) if pk else addrs


# ---------- Hyprland ----------

def valid_signature(sig):
    """One path component of printable ASCII (Hyprland's runtime dir name)."""
    return (isinstance(sig, str) and 0 < len(sig) <= 128 and sig not in (".", "..")
            and all(0x21 <= ord(c) < 0x7F and c != "/" for c in sig))


def _instance_sig(rt):
    def ok(sig):
        return valid_signature(sig) and os.path.exists("%s/hypr/%s/.socket.sock" % (rt, sig))
    cur = os.environ.get("HYPRLAND_INSTANCE_SIGNATURE", "")
    if ok(cur):
        return cur
    try:
        names = sorted(os.listdir(rt + "/hypr"))
    except OSError:
        return None
    for n in names:
        if ok(n):
            return n
    return None


def _instance_dir(rt):
    sig = _instance_sig(rt)
    return "%s/hypr/%s" % (rt, sig) if sig else None


def instance_signature():
    """The compositor instance we talk to (None: no live compositor)."""
    try:
        return _instance_sig(xdg_runtime())
    except OSError:
        return None


def _socket(name):
    import socket
    try:
        d = _instance_dir(xdg_runtime())
    except OSError:
        return None
    if not d:
        return None
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM | socket.SOCK_CLOEXEC)
    try:
        s.settimeout(HYPR_TIMEOUT)
        s.connect("%s/%s" % (d, name))
        return s
    except OSError:
        s.close()
        return None


def hypr_request(req, cap=REPLY_CAP):
    s = _socket(".socket.sock")
    if not s:
        return None
    try:
        s.sendall(req.encode())
        deadline = time.monotonic() + HYPR_TIMEOUT
        buf = bytearray()
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                return None
            s.settimeout(left)
            b = s.recv(65536)
            if not b:
                break
            if len(buf) + len(b) > cap:
                return None
            buf += b
        return buf.decode("utf-8")
    except (OSError, UnicodeDecodeError):
        return None
    finally:
        s.close()


def hypr_query(what):
    r = hypr_request("j/" + what)
    try:
        return json.loads(r) if r else None
    except ValueError:
        return None


def valid_address(a):
    return (isinstance(a, str) and 2 < len(a) <= 34 and a.startswith("0x")
            and all(c in "0123456789abcdefABCDEF" for c in a[2:]))


def hypr_dispatch(lua):
    r = hypr_request("dispatch " + lua, 4096)
    return bool(r) and r.strip() == "ok"


def valid_option(opt):
    """Option names as Hyprland prints them: the only shape sent to getoption."""
    return (isinstance(opt, str) and 0 < len(opt) <= 64
            and all(c in "abcdefghijklmnopqrstuvwxyz0123456789_:.-" for c in opt))


def _get_option(opt):
    if not valid_option(opt):
        return None
    r = hypr_request("j/getoption " + opt, 4096)
    try:
        v = json.loads(r) if r else None
    except ValueError:
        return None
    return v if isinstance(v, dict) else None


def parse_option_bool(v):
    if isinstance(v.get("bool"), bool):
        return v["bool"]
    n = v.get("int")
    return n != 0 if isinstance(n, int) and not isinstance(n, bool) else None


def hypr_get_option_bool(opt):
    v = _get_option(opt)
    return parse_option_bool(v) if v else None


def hypr_get_option_int(opt):
    v = _get_option(opt)
    n = v.get("int") if v else None
    return n if isinstance(n, int) and not isinstance(n, bool) else None


def safe_command(c):
    """One batch command: printable ASCII only, so no newline, `;` (the batch
    separator) or control character can split or extend it."""
    return (isinstance(c, str) and 0 < len(c) <= 1024
            and all(0x20 <= ord(ch) < 0x7F and ch != ";" for ch in c))


def hypr_eval(lua):
    """Runtime Lua (hl.config): never touches the user's files."""
    if not safe_command(lua):
        return False
    r = hypr_request("eval " + lua, 4096)
    return bool(r) and r.strip() == "ok"


def _find_bin(name):
    for d in ("/usr/bin", "/usr/local/bin", "/bin"):
        p = d + "/" + name
        if os.path.isfile(p) and os.access(p, os.X_OK):
            return p
    return None


def parse_hypr_option_value(v):
    """Extract normalized string value from `hyprctl getoption -j` / IPC dict."""
    if not isinstance(v, dict):
        return None
    if isinstance(v.get("bool"), bool):
        return "1" if v["bool"] else "0"
    n = v.get("int")
    if isinstance(n, int) and not isinstance(n, bool):
        return str(n)
    f = v.get("float")
    if isinstance(f, (int, float)) and not isinstance(f, bool):
        return str(f)
    s = v.get("str")
    if isinstance(s, str) and safe_command(s):
        return s
    return None


def hypr_get_option_str(opt):
    """Runtime `hyprctl getoption -j <opt>` via Hyprland IPC (fallback CLI)."""
    if not valid_option(opt):
        return None
    v = _get_option(opt)
    if v is None and os.environ.get("HYPRLAND_INSTANCE_SIGNATURE"):
        hb = _find_bin("hyprctl")
        if hb:
            raw = _run_cmd_capture([hb, "getoption", "-j", opt], secs=1.5, cap=4096)
            if raw:
                try:
                    d = json.loads(raw)
                    if isinstance(d, dict):
                        v = d
                except ValueError:
                    v = None
    return parse_hypr_option_value(v) if v else None


def _hypr_lua(opt, val):
    """Build runtime `hl.config({...})` for known Hyprland 0.57+ Lua options."""
    bool_opts = {"decoration:blur:enabled", "decoration:shadow:enabled"}
    int_opts = {"render:direct_scanout"}
    if opt not in bool_opts and opt not in int_opts:
        return None
    try:
        iv = int(val)
    except (TypeError, ValueError):
        return None
    val_lua = ("true" if iv != 0 else "false") if opt in bool_opts else str(max(0, min(2, iv)))
    parts = opt.split(":")
    s = "hl.config({ "
    for p in parts[:-1]:
        s += "%s = { " % p
    s += "%s = %s" % (parts[-1], val_lua)
    for _ in parts[:-1]:
        s += " }"
    s += " })"
    return s


def hypr_keyword(opt, val):
    """Runtime Hyprland option set (`eval hl.config(...)` on 0.57+, fallback `keyword`)."""
    val_s = str(val)
    if not valid_option(opt) or not safe_command(val_s):
        return False
    lua = _hypr_lua(opt, val)
    if lua:
        r_eval = hypr_request("eval " + lua, 4096)
        if r_eval is not None and r_eval.strip() == "ok":
            return True
    r = hypr_request("keyword %s %s" % (opt, val_s), 4096)
    if r is not None:
        return r.strip() == "ok"
    if os.environ.get("HYPRLAND_INSTANCE_SIGNATURE"):
        hb = _find_bin("hyprctl")
        if hb:
            if lua:
                raw_e = _run_cmd_capture([hb, "eval", lua], secs=1.5, cap=4096)
                if raw_e is not None and raw_e.strip() == "ok":
                    return True
            raw = _run_cmd_capture([hb, "keyword", opt, val_s], secs=1.5, cap=4096)
            return raw is not None and raw.strip() == "ok"
    return False


BATCH_MAX = 64


def batch_request(cmds):
    if not cmds or len(cmds) > BATCH_MAX or not all(safe_command(c) for c in cmds):
        return None
    return "[[BATCH]]" + ";".join(cmds)


def batch_ok(reply, expected):
    """Exactly `expected` replies, every one "ok" (a short reply means
    commands were dropped)."""
    toks = (reply or "").split()
    return expected > 0 and len(toks) == expected and all(t == "ok" for t in toks)


def hypr_batch(cmds):
    """Several commands per socket round trip, in chunks of BATCH_MAX."""
    ok = True
    for i in range(0, len(cmds), BATCH_MAX):
        req = batch_request(cmds[i:i + BATCH_MAX])
        if req is None:
            return False
        r = hypr_request(req, 64 * 1024)
        ok = ok and bool(r) and batch_ok(r, len(cmds[i:i + BATCH_MAX]))
    return ok


def _i(v):
    return v if isinstance(v, int) and not isinstance(v, bool) else 0


def parse_monitors(arr):
    """j/monitors. `client.monitor` is the monitor `id` (NOT the array index:
    ids are not contiguous after a hotplug)."""
    mons = []
    for m in (arr if isinstance(arr, list) else [])[:64]:
        if not isinstance(m, dict) or not isinstance(m.get("name"), str):
            continue
        ws, sp = m.get("activeWorkspace"), m.get("specialWorkspace")
        special = _i(sp.get("id")) if isinstance(sp, dict) else 0
        sname = sp.get("name") if isinstance(sp, dict) and isinstance(sp.get("name"), str) else ""
        mid = m.get("id")
        mons.append({
            "id": mid if isinstance(mid, int) and not isinstance(mid, bool) else -1,
            "name": cap_str(m["name"]),
            "active_ws": _i(ws.get("id")) if isinstance(ws, dict) else 0,
            "special_ws": special,
            "special_name": cap_str(sname) if special else "",
            "x": _i(m.get("x")), "y": _i(m.get("y")),
            "focused": m.get("focused") is True,
            "w": _i(m.get("width")), "h": _i(m.get("height")),
        })
    return mons


def monitors():
    return parse_monitors(hypr_query("monitors"))


def clients(mons):
    return parse_wins(hypr_query("clients"), mons)


def parse_wins(arr, mons):
    by_id = {m["id"]: m["name"] for m in mons}
    wins = []
    for c in (arr if isinstance(arr, list) else [])[:MAX_CLIENTS]:
        if not isinstance(c, dict) or c.get("mapped") is False:
            continue
        at, size, pid = c.get("at"), c.get("size"), c.get("pid")
        addr = c.get("address")
        if not (isinstance(at, list) and isinstance(size, list) and _i(pid) > 0
                and valid_address(addr)):
            continue
        mid = c.get("monitor")
        ws = c.get("workspace")
        title = c.get("title") if isinstance(c.get("title"), str) else ""
        cls = c.get("class") if isinstance(c.get("class"), str) else ""
        wins.append({
            "addr": addr,
            "x": _i(at[0]) if at else 0, "y": _i(at[1]) if len(at) > 1 else 0,
            "w": _i(size[0]) if size else 0, "h": _i(size[1]) if len(size) > 1 else 0,
            "ws": _i(ws.get("id")) if isinstance(ws, dict) else 0,
            "mon": by_id.get(mid, "") if isinstance(mid, int) and not isinstance(mid, bool) else "",
            "pinned": c.get("pinned") is True,
            "title": title[:60], "class": cls[:128], "_pid": pid,
            "_fs": fs_covering(c.get("fullscreen")),
            "_fhid": c.get("focusHistoryID") if isinstance(c.get("focusHistoryID"), int) and not isinstance(c.get("focusHistoryID"), bool) else (1 << 60),
        })
    return wins


def _flag(v):
    if isinstance(v, bool):
        return v
    return isinstance(v, int) and v > 0


def fs_covering(v):
    """Hyprland's `fullscreen` field: 0 none, 1 maximized, 2 fullscreen, 3
    both (older builds: a bool). Only real fullscreen covers the workspace."""
    if isinstance(v, bool):
        return v
    return isinstance(v, int) and v >= 2


def group_by_pid(wins):
    by = {}
    for w in wins:
        w.pop("_fs", None)
        w.pop("_fhid", None)
        by.setdefault(w.pop("_pid"), []).append(w)
    return by


def windows_by_pid(mons):
    return group_by_pid(clients(mons))


FOCUS_UNKNOWN, FOCUS_EMPTY = None, 0


def all_client_pids_from(raw):
    """Complete set of mapped client pids (no MAX_CLIENTS cap, for safety
    checks). None if the reply is not a list or any mapped client lacks a
    valid positive integer pid."""
    if not isinstance(raw, list):
        return None
    out = set()
    for c in raw:
        if not isinstance(c, dict):
            return None
        if c.get("mapped") is False:
            continue
        p = c.get("pid")
        if not (isinstance(p, int) and not isinstance(p, bool) and p > 0):
            return None
        out.add(p)
    return out


def parse_focus(v):
    """j/activewindow -> pid (> 0), FOCUS_EMPTY (genuinely empty workspace
    reply) or FOCUS_UNKNOWN (partial window object or IPC failure)."""
    if not isinstance(v, dict):
        return FOCUS_UNKNOWN
    p = v.get("pid")
    if isinstance(p, int) and not isinstance(p, bool) and p > 0:
        return p
    if not v:
        return FOCUS_EMPTY
    empty_keys = {"address", "class", "title", "initialClass", "initialTitle"}
    for k, val in v.items():
        if k == "pid":
            if val is not None and not (isinstance(val, int) and not isinstance(val, bool) and val == 0):
                return FOCUS_UNKNOWN
        elif k in empty_keys:
            if val is not None and val != "":
                return FOCUS_UNKNOWN
        else:
            return FOCUS_UNKNOWN
    return FOCUS_EMPTY


def focus_state():
    return parse_focus(hypr_query("activewindow"))


def focused_pid():
    return focus_state() or None


# ---------- memory and pressure ----------

def file_cache_mb():
    """Clean file + executable (.text) cache in MiB: Active(file) + Inactive(file)."""
    active = inactive = 0
    for line in (read_trim("/proc/meminfo") or "").splitlines():
        k, _, rest = line.partition(":")
        if k == "Active(file)":
            active = _first_int(rest)
        elif k == "Inactive(file)":
            inactive = _first_int(rest)
    return (active + inactive) // 1024


_MIN_ZRAM_RATIO_ORIG_BYTES = 256 * 1024 * 1024


def zram_effective_ratio_from(orig_eff, used_sum):
    if used_sum > 0 and orig_eff >= _MIN_ZRAM_RATIO_ORIG_BYTES:
        return max(1.0, min(8.0, float(orig_eff) / float(used_sum)))
    return 2.0


def zram_effective_ratio_and_free_from(mm_stats, base_free_mb, page_size=4096):
    orig_eff = used_sum = 0
    limit_room = None
    for txt in mm_stats:
        cols = []
        for tok in (txt or "").split():
            try:
                cols.append(int(tok))
            except ValueError:
                pass
        if len(cols) < 3:
            continue
        orig, used = cols[0], cols[2]
        mem_limit = cols[3] if len(cols) > 3 else 0
        same_b = (cols[5] if len(cols) > 5 else 0) * page_size
        orig_eff += max(0, orig - same_b)
        used_sum += used
        if mem_limit > 0:
            room = max(0, mem_limit - used)
            limit_room = room if limit_room is None else (limit_room + room)
    ratio = zram_effective_ratio_from(orig_eff, used_sum)
    eff_free = min(base_free_mb, limit_room // (1024 * 1024)) if limit_room is not None else base_free_mb
    return ratio, eff_free


def zram_effective_ratio_and_free(base_free_mb):
    ps = os.sysconf("SC_PAGE_SIZE") if hasattr(os, "sysconf") else 4096
    texts = []
    for i in range(4):
        txt = read_trim("/sys/block/zram%d/mm_stat" % i)
        if txt:
            texts.append(txt)
    return zram_effective_ratio_and_free_from(texts, base_free_mb, ps)


def swappable_anon_mb_from(meminfo, session_swap_max=None, session_mem_stat=None):
    act = inact = 0
    for line in (meminfo or "").splitlines():
        k, _, rest = line.partition(":")
        if k == "Active(anon)":
            act = _first_int(rest)
        elif k == "Inactive(anon)":
            inact = _first_int(rest)
    sess_kb = 0
    if session_swap_max is not None and session_swap_max.strip() == "0" and session_mem_stat:
        sa = si = 0
        for line in session_mem_stat.splitlines():
            if line.startswith("active_anon "):
                sa = _first_int(line[12:])
            elif line.startswith("inactive_anon "):
                si = _first_int(line[14:])
        sess_kb = (sa + si) // 1024
    return max(0, act + inact - sess_kb) // 1024


def swappable_anon_mb():
    mi = read_trim("/proc/meminfo") or ""
    uid = os.getuid()
    sdir = "%s/user.slice/user-%d.slice/user@%d.service/session.slice" % (CGROOT, uid, uid)
    smax = read_trim(sdir + "/memory.swap.max")
    sstat = read_trim(sdir + "/memory.stat") if (smax is not None and smax.strip() == "0") else None
    return swappable_anon_mb_from(mi, smax, sstat)


def gpu_reclaim_mb_from(meminfo):
    for line in (meminfo or "").splitlines():
        if line.startswith("GPUReclaim:"):
            return _first_int(line[11:]) // 1024
    return 0


def gpu_reclaim_mb():
    return gpu_reclaim_mb_from(read_trim("/proc/meminfo") or "")


def effective_avail_pct_full(total_mb, avail_mb, free_swap_mb, zram_backed, gpu_reclaim_mb_, psi_some, ratio):
    """macOS kern.memorystatus_level-style effective availability percentage:
    combines MemAvailable with compressible zram headroom (capped to swappable
    anon) and conservative GPUReclaim / 2 credit when memory stalls are low.
    Never alters raw avail_pct or raw OOM emergency floors."""
    if total_mb <= 0:
        return 0.0
    base = (avail_mb / total_mb) * 100.0
    psi_scale = (1.0 - max(psi_some, 0.0) / 10.0) if psi_some < 10.0 else 0.0
    zram_credit = 0.0
    if zram_backed and free_swap_mb > 0 and psi_scale > 0.0:
        r = min(max(float(ratio), 1.2), 8.0)
        frac = min(max(1.0 - 1.0 / r, 0.15), 0.85)
        zram_credit = min(free_swap_mb * frac, total_mb / 4.0) * psi_scale
    gpu_credit = (gpu_reclaim_mb_ * 0.5 * psi_scale) if (gpu_reclaim_mb_ > 0 and psi_scale > 0.0) else 0.0
    eff = ((avail_mb + zram_credit + gpu_credit) / total_mb) * 100.0
    return min(max(eff, base), 99.0)


def effective_avail_pct_with_ratio(total_mb, avail_mb, free_swap_mb, zram_backed, psi_some, ratio):
    return effective_avail_pct_full(total_mb, avail_mb, free_swap_mb, zram_backed, 0, psi_some, ratio)


def effective_avail_pct(total_mb, avail_mb, free_swap_mb, zram_backed, psi_some):
    return effective_avail_pct_with_ratio(total_mb, avail_mb, free_swap_mb, zram_backed, psi_some, 2.0)


def mem_psi_totals():
    """Cumulative `(some_total_us, full_total_us)` from `/proc/pressure/memory`."""
    some_us = full_us = 0
    for line in (read_trim("/proc/pressure/memory") or "").splitlines():
        for tok in line.split():
            if tok.startswith("total="):
                try:
                    n = int(tok[6:])
                except ValueError:
                    n = 0
                if line.startswith("some"):
                    some_us = n
                elif line.startswith("full"):
                    full_us = n
    return some_us, full_us


def disk_swap_used_mb_from(swaps_text):
    used_kb = 0
    for line in (swaps_text or "").splitlines()[1:]:
        cols = line.split()
        if len(cols) < 4 or "zram" in cols[0]:
            continue
        try:
            used_kb += int(cols[3])
        except ValueError:
            continue
    return used_kb // 1024


def disk_swap_used_mb():
    return disk_swap_used_mb_from(read_trim("/proc/swaps") or "")


def parse_zram_mm_stat(text):
    cols = (text or "").split()
    if len(cols) < 3:
        return None
    try:
        return int(cols[0]), int(cols[1]), int(cols[2])
    except ValueError:
        return None


def zram_mm_bytes():
    found = False
    orig = used = 0
    for i in range(4):
        txt = read_trim("/sys/block/zram%d/mm_stat" % i)
        if not txt:
            continue
        parsed = parse_zram_mm_stat(txt)
        if parsed:
            found = True
            orig += parsed[0]
            used += parsed[2]
    return (orig, used) if found else None


def zram_active_algo():
    txt = read_trim("/sys/block/zram0/comp_algorithm") or ""
    for tok in txt.split():
        if tok.startswith("[") and tok.endswith("]") and len(tok) > 2:
            return cap_str(tok[1:-1])
    return ""


def comp_stats():
    cap_mb, free_mb = zram_stats()
    if cap_mb > 0:
        mm = zram_mm_bytes() or (0, 0)
        return {
            "kind": "zram",
            "orig_mb": mm[0] // MIB,
            "used_mb": mm[1] // MIB,
            "cap_mb": cap_mb,
            "free_mb": free_mb,
            "algo": zram_active_algo(),
        }
    mi = read_trim("/proc/meminfo") or ""
    zswap_kb = zswapped_kb = 0
    for line in mi.splitlines():
        k, _, rest = line.partition(":")
        if k == "Zswap":
            zswap_kb = _first_int(rest)
        elif k == "Zswapped":
            zswapped_kb = _first_int(rest)
    if zswap_kb > 0 or zswapped_kb > 0:
        return {
            "kind": "zswap",
            "orig_mb": zswapped_kb // 1024,
            "used_mb": zswap_kb // 1024,
            "cap_mb": 0,
            "free_mb": 0,
            "algo": "",
        }
    return None


def uma_gpu_mb():
    """Unified-memory GPU pool currently pinned (Apple Silicon / AMD APU)."""
    try:
        cards = sorted(os.listdir("/sys/class/drm"))
    except OSError:
        return 0
    total_b = 0
    for name in cards:
        if not name.startswith("card") or "-" in name:
            continue
        dev = "/sys/class/drm/%s/device" % name
        txt = read_trim(dev + "/gpu_memory")
        if txt:
            m = parse_agx_mem(txt)
            if m:
                total_b += int(m.get("user_resident", 0)) + int(m.get("kernel_resident", 0))
                continue
        gtt = read_trim(dev + "/mem_info_gtt_used")
        if gtt and gtt.isdigit():
            vram_tot = read_trim(dev + "/mem_info_vram_total")
            if vram_tot and vram_tot.isdigit() and int(vram_tot) <= 2 * 1024 * MIB:
                total_b += int(gtt)
    return total_b // MIB


def mem_info():
    """(total_mb, avail_mb, psi_some10, psi_full10, swap_total_mb, swap_used_mb)"""
    vals = {}
    for line in (read_trim("/proc/meminfo") or "").splitlines():
        k, _, rest = line.partition(":")
        if k in ("MemTotal", "MemAvailable", "SwapTotal", "SwapFree"):
            vals[k] = _first_int(rest) // 1024
    some = full = 0.0
    for line in (read_trim("/proc/pressure/memory") or "").splitlines():
        for tok in line.split():
            if tok.startswith("avg10="):
                try:
                    n = float(tok[6:])
                except ValueError:
                    n = 0.0
                if line.startswith("some"):
                    some = n
                elif line.startswith("full"):
                    full = n
    st_ = vals.get("SwapTotal", 0)
    return (vals.get("MemTotal", 0), vals.get("MemAvailable", 0), some, full,
            st_, max(0, st_ - vals.get("SwapFree", 0)))


def zram_stats_from(swaps_text):
    """(total_mb, free_mb) across zram swap devices, parsed from /proc/swaps.
    Excludes disk swapfiles/partitions so effective availability and proactive
    reclaim never count slow disk swap as fast in-RAM zram headroom."""
    tot_kb = 0
    free_kb = 0
    for line in (swaps_text or "").splitlines()[1:]:
        cols = line.split()
        if len(cols) < 4 or "zram" not in cols[0]:
            continue
        try:
            size, used = int(cols[2]), int(cols[3])
        except ValueError:
            continue
        tot_kb += size
        if size > used:
            free_kb += size - used
    return tot_kb // 1024, free_kb // 1024


def zram_free_mb_from(swaps_text):
    return zram_stats_from(swaps_text)[1]


def zram_stats():
    return zram_stats_from(read_trim("/proc/swaps") or "")


def zram_free_mb():
    return zram_stats()[1]


def proactive_swap_free_mb(total_ram_mb, zram_total_mb, zram_free_mb_):
    """Fast zram headroom available for proactive background reclaim (MiB).
    Never credits disk swapfiles; on <= 8 GB machines reserves 25% (min 256 MiB)
    of zram so compressed pools do not starve physical RAM."""
    if zram_total_mb <= 0:
        return 0
    if total_ram_mb <= 8192:
        reserve = max(zram_total_mb // 4, 256)
        return max(0, zram_free_mb_ - reserve)
    return zram_free_mb_


def zswap_status():
    p = "/sys/module/zswap/parameters/enabled"
    zram = any("zram" in l for l in (read_trim("/proc/swaps") or "").splitlines()[1:])
    if not os.path.exists(p):
        return False, False, zram
    return True, read_trim(p) == "Y", zram


def valid_rule_comm(s):
    if not isinstance(s, str) or not s or len(s) > 32:
        return False
    if s in GENERIC_COMMS or s in PROTECT_COMMS:
        return False
    return all(c.isalnum() or c in "._-+" for c in s) and s.isascii()


def validate_mem_rules(obj):
    out_map = {}
    if not isinstance(obj, dict):
        return out_map
    for k, v in list(obj.items())[:128]:
        if valid_rule_comm(k) and v in ("pin", "eager"):
            out_map[k] = v
    return out_map


def mem_rules():
    r = read_prefs().get("memRules")
    return r if isinstance(r, dict) else {}


def read_prefs():
    v = read_json(state_dir(), PREFS)
    outp = {}
    if not isinstance(v, dict):
        return outp
    for k, kind in PREF_KEYS.items():
        x = v.get(k)
        if x is None:
            continue
        if kind == "bool":
            ok = isinstance(x, bool)
        elif kind == "rules_map":
            cleaned = validate_mem_rules(x)
            if cleaned:
                outp[k] = cleaned
            continue
        elif kind in ("mode", "sort", "px", "engine", "gov_profile", "session_boost", "anr_mode", "park_relaunch", "surface", "graph_style"):
            ok = isinstance(x, str) and pref_value(kind, x) is not None
        else:
            ok = (isinstance(x, int) and not isinstance(x, bool)
                  and pref_value(kind, str(x)) is not None)
        if ok:
            outp[k] = x
    return outp


def pref_value(kind, value):
    if kind == "bool":
        return {"1": True, "true": True, "0": False, "false": False}.get(value)
    if kind == "mode":
        return value if value in ("off", "numbers", "graph") else None
    if kind == "graph_style":
        return value if value in ("clean", "border", "fill", "both") else None
    if kind == "sort":
        return value if value in ("ram", "cpu", "name") else None
    if kind == "engine":
        return value if value in ("auto", "light") else None
    if kind == "gov_profile":
        return value if value in ("auto", "proactive", "conservative", "off") else None
    if kind == "session_boost":
        return value if value in ("auto", "on", "off") else None
    if kind == "anr_mode":
        return value if value in ("auto", "freeze", "off") else None
    if kind == "park_relaunch":
        return value if value in ("restore", "ask") else None
    if kind == "surface":
        return value if value in ("glass", "solid", "clear") else None
    if not value.isdigit() or len(value) > 6:
        return None
    n = int(value)
    if kind == "px":
        return str(n) if 300 <= n <= 3000 else None
    if kind == "ram":
        return n if 50 <= n <= 99 else None
    if kind == "cpu":
        return n if n == 0 or 50 <= n <= 99 else None
    return None


def pref_str(key, dflt):
    v = read_prefs().get(key)
    return v if isinstance(v, str) else dflt


def pref_num(key, dflt):
    v = read_prefs().get(key)
    if isinstance(v, bool):
        return 1.0 if v else 0.0
    return float(v) if isinstance(v, (int, float)) else dflt


def _env_num(name, dflt):
    try:
        return float(os.environ[name])
    except (KeyError, ValueError):
        return dflt


def crit_avail_pct():
    """Free-RAM % under which the watchdog trips: env, else the saved
    watchMaxRam, else the RAM-adaptive default (MemProfile)."""
    env = _env_num("TM_CRIT_AVAIL_PCT", None)
    if env is not None:
        return env      # never touches prefs.json
    saved = read_prefs().get("watchMaxRam")
    return crit_avail_from(None, float(saved) if isinstance(saved, int) else None,
                           MemProfile.current().default_max_ram_pct)


def crit_avail_from(env, saved_max_ram, default_max_ram):
    if env is not None:
        return env
    v = saved_max_ram if saved_max_ram is not None else float(default_max_ram)
    return 100.0 - min(max(v, 50.0), 99.0)


def crit_cpu_pct():
    v = _env_num("TM_CRIT_CPU_PCT", None)
    if v is not None:
        return v
    n = pref_num("watchMaxCpu", 0.0)
    return 0.0 if n <= 0 else min(max(n, 50.0), 99.0)


def freeze_critical(pct, crit, psi_full, crit_psi):
    """Freezing is the last resort: real scarcity, or close to it with a
    severe stall. PSI alone never freezes (zram reclaim bursts)."""
    return pct < crit or (pct < crit * 1.5 and psi_full >= crit_psi)


def raw_emergency_floor(crit):
    return min(max(crit * 0.5, 4.0), 6.0, crit)


def freeze_critical_v2(pct, eff_pct, crit, psi_full, crit_psi, zram_backed, zram_free_mb_, total_mb):
    raw_floor = raw_emergency_floor(crit)
    if pct < raw_floor:
        return True
    if pct < crit * 1.5 and psi_full >= crit_psi:
        return True
    min_zram_free = max(total_mb // 20, min(512, total_mb // 8))
    if pct < crit:
        if (not zram_backed) or zram_free_mb_ < min_zram_free or eff_pct < crit or psi_full >= 10.0:
            return True
    return False


def pressure_details(total, avail, psi_some, psi_full, crit=None):
    pct = avail * 100.0 / total if total > 0 else 100.0
    if crit is None:
        crit = crit_avail_pct()
    zram_cap, zram_free_raw = zram_stats()
    zram_backed = zram_cap > 0
    if zram_backed:
        ratio, zram_free = zram_effective_ratio_and_free(zram_free_raw)
    else:
        ratio, zram_free = 2.0, 0
    capped_zram_free = min(zram_free, swappable_anon_mb())
    eff_pct = effective_avail_pct_full(
        total, avail, capped_zram_free, zram_backed, gpu_reclaim_mb(), psi_some, ratio
    )
    crit_flag = freeze_critical_v2(
        pct, eff_pct, crit, psi_full, _env_num("TM_CRIT_PSI", 30.0), zram_backed, capped_zram_free, total
    )
    return pct, eff_pct, crit_flag


def pressure(total, avail, psi_some, psi_full, crit=None):
    pct = avail * 100.0 / total if total > 0 else 100.0
    if crit is None:
        crit = crit_avail_pct()
    if pct >= crit:
        return pct, (pct < crit * 1.5 and psi_full >= _env_num("TM_CRIT_PSI", 30.0))
    _, _, crit_flag = pressure_details(total, avail, psi_some, psi_full, crit)
    return pct, crit_flag


def cpu_times():
    total, cores = (0, 0), []
    for line in (read_trim("/proc/stat") or "").splitlines():
        if not line.startswith("cpu"):
            break
        is_total = line.startswith("cpu ")
        try:
            v = [int(x) for x in line.split()[1:]]
        except ValueError:
            continue
        if len(v) < 7:
            continue
        busy = v[0] + v[1] + v[2] + v[5] + v[6] + (v[7] if len(v) > 7 else 0)
        rec = (busy, busy + v[3] + v[4])
        if is_total:
            total = rec
        else:
            cores.append(rec)
    return total[0], total[1], cores


def now_from_history():
    v = read_json(runtime(), HISTORY)
    try:
        if time.time() - v["ts"][-1] > 15:
            return None
        return {"cpu": round(float(v["cpu"][-1]), 1), "mem": round(float(v["mem"][-1]), 1)}
    except (TypeError, KeyError, IndexError, ValueError):
        return None


# ---------- state ----------

def collect_background(by_pid, marks, use_pss=False):
    windowed = {comm(p) for p in by_pid} - EXCLUDE_COMMS
    groups = {}
    for pid, u in all_pids():
        if u != UID or pid in by_pid:
            continue
        c = comm(pid)
        if c in EXCLUDE_COMMS or c in windowed:
            continue
        g = groups.setdefault(c, [0, 0, []])
        g[0] += rss_kb(pid)
        g[1] += swap_kb(pid)
        g[2].append(pid)
    units = marker_units()
    rows = []
    for name, (rkb, skb, pids) in groups.items():
        biggest = max(pids, key=rss_kb)
        cg = proc_cgroup(biggest)
        if cg and scope_safe_to_freeze(*cg):
            mech, unit, frozen = "scope", cg[1], scope_frozen(cg[0]) or cg[1] in units
        else:
            mech, unit, frozen = "signal", "", biggest in marks and pid_stopped(biggest)
        if rkb + skb < MIN_BG_RSS_KB and not frozen:
            continue
        mem_kb = family_mem_kb(pids, 0) if use_pss else rkb
        if mem_kb + skb < MIN_BG_RSS_KB and not frozen:
            continue
        rows.append({"pid": biggest, "name": name, "rss_mb": mem_kb // 1024,
                     "swap_mb": skb // 1024, "procs": len(pids), "unit": unit,
                     "mechanism": mech, "frozen": frozen})
    rows.sort(key=lambda r: -(r["rss_mb"] + r["swap_mb"]))
    return rows[:40]


def collect_system(by_pid):
    return [row for row, _ in system_groups(by_pid)]


def _is_kthread_statm(pid):
    s = read_trim("/proc/%d/statm" % pid)
    return bool(s) and s.startswith("0 ")


def system_groups(by_pid):
    """The top system groups with every pid of each: the history sums their
    CPU (comm_family only knows the user's own pids)."""
    windowed = {comm(p) for p in by_pid} - EXCLUDE_COMMS
    groups = {}
    for pid, u in all_pids():
        if u == UID or pid in by_pid:
            continue
        if _is_kthread_statm(pid):
            continue
        c = comm(pid)
        if c in EXCLUDE_COMMS or c in windowed:
            continue
        r = rss_kb(pid)
        if r == 0:
            continue
        g = groups.setdefault(c, [0, []])
        g[0] += r
        g[1].append(pid)
    rows = [({"pid": max(pids), "name": n, "rss_mb": kb // 1024, "procs": len(pids)}, pids)
            for n, (kb, pids) in groups.items()]
    rows.sort(key=lambda r: -r[0]["rss_mb"])
    return rows[:6]


def app_rows(by_pid, brief=False):
    """One row per windowed app. `brief` (card closed: only the frozen state
    for the veils and the badge matters) looks at the window's own process
    instead of walking /proc for its whole family."""
    marks, units = marker_pids(), marker_units()
    global_drm = {} if (brief or not by_pid) else global_drm_per_pid_kb()
    apps = []
    for pid, wins in by_pid.items():
        c = comm(pid)
        if c in EXCLUDE_COMMS:
            continue
        family = [pid] if brief else comm_family(pid)
        scopes = family_scopes(family)
        drm_kb = 0 if brief else drm_family_kb(family, global_drm)
        rss = sum(rss_kb(p) for p in family) if brief else family_mem_kb(family, drm_kb)
        swp_kb = 0 if brief else sum(swap_kb(p) for p in family)
        gpu_mb = drm_kb // 1024
        if scopes:
            frozen = any(scope_frozen(cg) for cg, _ in scopes) or any(u in units for _, u in scopes)
            mech, unit = "scope", scopes[0][1]
        else:
            frozen = pid in marks and pid_stopped(pid)
            cg = proc_cgroup(pid)
            mech, unit = "signal", cg[1] if cg else ""
        apps.append({"pid": pid, "name": cap_str(c), "title": cap_str(wins[0]["title"]),
                     "class": wins[0]["class"],
                     "rss_mb": rss // 1024, "swap_mb": swp_kb // 1024,
                     "gpu_mb": gpu_mb, "unit": cap_str(unit), "mechanism": mech,
                     "frozen": frozen, "windows": len(wins), "procs": len(family),
                     "wins": wins[:64]})
    apps.sort(key=lambda a: -(a["rss_mb"] + a["gpu_mb"]))
    return apps[:MAX_APPS], marks


def cmd_state(brief=False):
    """`state --brief`: what the bar and the veils need while the card is
    closed (windowed apps and their frozen state), without walking /proc."""
    mons = monitors()
    wins = clients(mons)
    # A fullscreen window on a monitor's active workspace covers it: the
    # card hides veils there unless that window is itself frozen.
    for m in mons:
        fs = next((w["addr"] for w in wins if w["_fs"] and w["ws"] == m["active_ws"]
                   and w["mon"] == m["name"]), "")
        m["fullscreen"], m["fs_addr"] = bool(fs), fs
    by_pid = group_by_pid(wins)
    apps, marks = app_rows(by_pid, brief)
    background = [] if brief else collect_background(by_pid, marks, use_pss=True)
    system = [] if brief else collect_system(by_pid)
    for row in apps + background + system:
        row["start"] = start_time(row["pid"]) or 0
        row["name"] = cap_str(row["name"])
    total, avail, psi, psi_full, swap_total, swap_used = mem_info()
    fc_mb = file_cache_mb()
    zs_avail, zs_on, zram = zswap_status()
    comp = comp_stats()
    avail_pct, eff_avail, critical = pressure_details(total, avail, psi, psi_full)
    disk_swp_mb = disk_swap_used_mb()
    uma_mb = uma_gpu_mb()
    sug = []
    for b in background:
        if not b["frozen"] and b["swap_mb"] >= 200 and b["rss_mb"] <= 100 and b["start"]:
            sug.append({"kind": "sleeper", "name": b["name"], "swap_mb": b["swap_mb"],
                        "text": "%s has %d MB asleep in swap; closing it frees that memory"
                                % (b["name"], b["swap_mb"]),
                        "action": "kill", "pid": b["pid"], "start": b["start"]})
    gov = governor_status()
    lim = gov["limited"] if gov else []
    if lim:
        names = ", ".join("%s ≤%d MB" % (cap_str(e["name"]), e["high_mb"]) for e in lim[:3])
        sug.append({"kind": "governor", "action": "none", "pid": 0,
                    "count": len(lim), "names": names,
                    "text": "Holding back %d background process(es) to keep the desktop smooth: %s"
                            % (len(lim), names)})
    if avail_pct < 25.0:
        sug.append({"kind": "pressure", "action": "none", "pid": 0,
                    "text": "Memory pressure is high: pause the apps you are not using"})
    out({
        "engine": "python",
        "mem": {"total_mb": total, "avail_mb": avail, "file_cache_mb": fc_mb,
                "effective_avail_pct": round(eff_avail, 1), "psi_some10": round(psi, 2),
                "swap_total_mb": swap_total, "swap_used_mb": swap_used,
                "swap_disk_used_mb": disk_swp_mb, "uma_gpu_mb": uma_mb,
                "comp": comp, "swappiness": vm_swappiness()},
        "pressure": {"avail_pct": round(avail_pct, 1), "critical": critical,
                     "default_max_ram": MemProfile.for_total_mb(total).default_max_ram_pct},
        "zswap": {"available": zs_avail, "enabled": zs_on, "zram": zram},
        "governor": gov,
        "now": now_from_history(),
        "prefs": read_prefs(),
        "monitors": mons,
        "apps": apps,
        "background": background,
        "system": system,
        "suggestions": sug,
        "parked": park_read_entries(),
    })


# ---------- actions ----------

def parse_target(arg):
    p, sep, s = arg.partition(":")
    if not p.isdigit() or not p.isascii():
        return None
    pid = int(p)
    if not 1 < pid <= 0x7FFFFFFF:
        return None
    if not sep:
        return pid, None
    if not s or not s.isdigit() or not s.isascii() or len(s) > 20:
        return None
    return pid, int(s)


def verify(t):
    """Pin the pid and compare its start time. Returns (pin, start): keep the
    pin open while acting on the pid. Exits 3 when it is gone or reused."""
    pid, start = t
    fd = pin(pid)
    now = start_time(pid)
    if fd is None or now is None or (start is not None and start != now):
        warn("pid %d is gone or was reused; nothing done" % pid)
        sys.exit(3)
    return fd, now


def fresh_comm(pid):
    """comm straight from /proc (no memo): identity re-checks."""
    return read_trim("/proc/%d/comm" % pid) or ""


def protected_pure(pid, owned, comm_, cgpath):
    """Never a freeze target: init, foreign pids, the compositor/shell/audio/
    terminals, Hyprland's dialogs, the session, our own daemon. An unknown
    cgroup fails closed."""
    return (pid <= 1 or not owned or comm_ in EXCLUDE_COMMS or comm_ in PROTECT_COMMS
            or cgpath is None or "/session.slice/" in cgpath or cgpath.endswith("/init.scope")
            or "omarchy-task-manager" in cgpath)


def is_protected_pid(pid):
    cg = proc_cgroup(pid)
    return (protected_pure(pid, owned_by_us(pid), fresh_comm(pid), cg[0] if cg else None)
            or is_shell_process(pid))


def refuse_protected(pid):
    if is_protected_pid(pid):
        warn("pid %d is protected; nothing done" % pid)
        sys.exit(4)


def _freeze_write(cg, on):
    """cgroup.freeze; True only when the write took."""
    return cg_write(cg, "cgroup.freeze", "1" if on else "0")


def _mark_scope(cg):
    return marker_add_scope_gen(cg)


def _members(cg):
    """Every process the scope's freeze covers (its whole subtree)."""
    return scope_all_procs(cg) or []


def _stop_member(pid, c):
    """SIGSTOP one family member, pinned and re-verified: its start time."""
    fd = pin(pid)
    if not fd:
        return None
    try:
        if fresh_comm(pid) != c or is_protected_pid(pid):
            return None
        st_ = start_time(pid)
        if st_ is None or not fd.signal(signal.SIGSTOP):
            return None
        return st_
    finally:
        fd.close()


def _cont_member(pid, st_):
    return signal_pid(pid, st_, signal.SIGCONT)


def _mark_pid(pid, st_):
    return marker_add_pid_gen(pid, st_)


def _drain_and_squeeze(cg, deadline):
    # Drain ONLY anonymous pages (swappiness=max), and NEVER write a
    # synchronous memory.high=48M squeeze (at swappiness=1 that strips
    # .text/.pak/FUSE file pages and risks AppImage SIGBUS).
    floor = MemProfile.current().freeze_floor_bytes()
    freed = drain_frozen(cg, floor, deadline)
    if freed:
        sys.stderr.write("freeze: drained %d MB anon from %s\n" % (freed >> 20, unit_of(cg)))


def freeze_members(c, prepare, gens_out=None):
    """Freeze an app family (see the Rust freeze_members). Phase 1 under the
    state lock (none within LOCK_WAIT: nothing at all): `prepare()` (ANR
    suppression and re-verification; None aborts) and every freeze write
    with its marker; a freeze or stop whose record cannot be written is
    rolled back at once. Only scopes whose freeze write TOOK cover their
    members: a scope that failed to freeze falls back to SIGSTOP. Phase 2
    drains/squeezes only the frozen scopes. Returns (pids, scopes)."""
    stopped_pids, stopped_scopes = [], []
    try:
        with state_lock():
            got = prepare()
            if got is None:
                return stopped_pids, stopped_scopes
            family, scopes = got
            for cg, _ in scopes:
                if not _freeze_write(cg, True):
                    continue
                g = _mark_scope(cg)
                if not g and not _freeze_write(cg, False):
                    g = _mark_scope(cg)
                if g:
                    stopped_scopes.append(cg)
                    if gens_out is not None and isinstance(g, int) and not isinstance(g, bool):
                        gens_out.setdefault("scope_gen", {})[cg] = g
                else:
                    warn("could not record the freeze of %s; thawed it back" % unit_of(cg))
            scoped = {p for cg in stopped_scopes for p in _members(cg)}
            for p in family:
                if p in scoped:
                    continue
                st_ = _stop_member(p, c)
                if st_ is None:
                    continue
                g = _mark_pid(p, st_)
                if not g and not _cont_member(p, st_):
                    g = _mark_pid(p, st_)
                if g:
                    stopped_pids.append((p, st_))
                    if gens_out is not None and isinstance(g, int) and not isinstance(g, bool):
                        gens_out.setdefault("pid_gen", {})[p] = g
                else:
                    warn("could not record the stop of pid %d; resumed it" % p)
    except LockUnavailable:
        return stopped_pids, stopped_scopes
    deadline = time.monotonic() + FREEZE_DRAIN_DEADLINE
    for cg in stopped_scopes:
        _drain_and_squeeze(cg, deadline)
    return stopped_pids, stopped_scopes


def freeze_family(pid):
    c = comm(pid)
    family = comm_family(pid)
    return freeze_members(c, lambda: (family, family_scopes(family)))


def drain_frozen(cgpath, floor, deadline):
    """Bounded anon-only drain loop for a frozen leaf (see the Rust engine)."""
    total = 0
    for _ in range(FREEZE_DRAIN_CHUNKS):
        if not scope_frozen(cgpath):
            break
        cur = mem_current(cgpath)
        if cur <= floor or time.monotonic() >= deadline:
            break
        freed = cg_reclaim(cgpath, min(cur - floor, FREEZE_DRAIN_CHUNK), SWAPPINESS_ANON_ONLY)
        total += freed
        if not freed:
            break
    return total


def nothing_frozen():
    """Nothing frozen by us any more, after dropping marker entries the
    kernel contradicts. False when frozen.json cannot be read."""
    reconcile_markers()
    m = marker_load_opt()
    return m is not None and not m["scopes"] and not m["pids"]


def cmd_freeze(t):
    pinned, s = verify(t)
    refuse_protected(t[0])
    c0 = fresh_comm(t[0])
    changed = []

    def prepare():
        # The ANR dialog goes off BEFORE the app stops answering pings.
        if not anr_suppress_once():
            warn("could not switch the ANR dialog off; freezing anyway")
        # The IPC took time: the pinned pid must still be the same
        # (unprotected) process.
        if start_time(t[0]) != s or fresh_comm(t[0]) != c0 or is_protected_pid(t[0]):
            warn("pid %d changed while preparing; nothing done" % t[0])
            changed.append(True)
            return None
        family = comm_family(t[0])
        return family, family_scopes(family)
    try:
        pids, scopes = freeze_members(c0, prepare)
    finally:
        pinned.close()
    if not pids and not scopes:
        # Aborted (lock, identity, rollback): never leave the ANR dialog off
        # when no watchdog will put it back.
        anr_restore_if_unwatched()
        sys.exit(3 if changed else 1)


def cmd_thaw(t):
    verify(t)[0].close()
    ok = thaw_family(t[0])
    anr_restore_if_unwatched()
    if not ok:
        warn("pid %d did not confirm thawed; kept recorded" % t[0])
        sys.exit(1)


def scope_is_thawed(cg):
    """Gone, or freeze=0 with no `frozen 1` left in cgroup.events."""
    if cg_exists(cg) is False:
        return True
    freeze = read_trim("%s%s/cgroup.freeze" % (CGROOT, cg))
    events = read_trim("%s%s/cgroup.events" % (CGROOT, cg))
    if freeze == "0" and events is not None and "frozen 1" not in [l.strip() for l in events.splitlines()]:
        return True
    return cg_exists(cg) is False


def thaw_scope_confirmed(cg, m):
    """Our memory.high back (per `m`), freeze=0, then confirmed by the kernel;
    True only when BOTH the limit and the thaw are settled."""
    if cg_exists(cg) is False:
        return True
    high_ok = restore_scope_high(cg, m)
    cg_write(cg, "cgroup.freeze", "0")
    for i in range(10):
        if i:
            time.sleep(0.01)
        if scope_is_thawed(cg):
            return high_ok
    return False


def thaw_family(pid):
    """Thaw an app family under the state lock (none: nothing done); only
    entries confirmed thawed or gone leave frozen.json (re-read)."""
    c = fresh_comm(pid)
    family = comm_family(pid)
    try:
        with state_lock():
            m = marker_load_opt()
            if m is None:
                return False
            cgs = [cg for cg, _ in family_scopes(family)]
            for p in family:
                cg = proc_cgroup(p)
                owner = next((sc for sc in m["scopes"] if cg and cg_within(cg[0], sc)), None)
                if owner and owner not in cgs:
                    cgs.append(owner)
            done_scopes = [cg for cg in cgs if thaw_scope_confirmed(cg, m)]
            mine = [(p, st_) for p, st_ in m["pids"] if p in family]
            done_pids = [x for x in mine if cont_pid_confirmed(*x)]
            marked = {p for p, _ in m["pids"]}
            for p in family:
                if p not in marked and (not cgs or pid_stopped(p)):
                    signal_member(p, c, signal.SIGCONT)

            def drop(mm):
                mm["scopes"] = [cg for cg in mm["scopes"] if cg not in done_scopes]
                mm["pids"] = [x for x in mm["pids"] if x not in done_pids]
            return (marker_update(drop) is not None and len(done_scopes) == len(cgs)
                    and len(done_pids) == len(mine))
    except LockUnavailable:
        return False


def kill_survivors(pinned):
    deadline = time.monotonic() + 2.5
    while any(not fd.exited() for fd in pinned) and time.monotonic() < deadline:
        time.sleep(0.1)
    for fd in pinned:
        if not fd.exited():
            fd.signal(signal.SIGKILL)


def cmd_kill(t):
    verify(t)[0].close()
    c = comm(t[0])
    pinned = []
    for p in comm_family(t[0]):
        fd = pin(p)
        if fd and read_trim("/proc/%d/comm" % p) == c and owned_by_us(p):
            pinned.append(fd)
    thaw_family(t[0])
    for fd in pinned:
        fd.signal(signal.SIGTERM)
    kill_survivors(pinned)
    anr_restore_if_unwatched()


def cmd_focus(t):
    verify(t)[0].close()
    cg = proc_cgroup(t[0])
    members = set(scope_all_procs(cg[0]) or []) if cg and scope_safe_to_freeze(*cg) else {t[0]}
    for w in clients(monitors()):
        if w["_pid"] in members:
            hypr_dispatch('hl.dsp.focus({ window = "address:%s" })' % w["addr"])
            return


def cmd_freeze_pid(t):
    pinned, s = verify(t)
    code = 0
    try:
        refuse_protected(t[0])
        if pid_stopped(t[0]):
            return
        c0 = fresh_comm(t[0])
        # Suppression, re-verification, stop and marker in one locked step;
        # a stop whose marker cannot be written is resumed at once.
        try:
            with state_lock():
                if not anr_suppress_once():
                    warn("could not switch the ANR dialog off; pausing anyway")
                if start_time(t[0]) != s or fresh_comm(t[0]) != c0 or is_protected_pid(t[0]):
                    warn("pid %d changed while preparing; nothing done" % t[0])
                    code = 3
                elif not pinned.signal(signal.SIGSTOP):
                    code = 1
                elif not marker_add_pid(t[0], s):
                    pinned.signal(signal.SIGCONT)
                    warn("could not record the pause of pid %d; resumed it" % t[0])
                    code = 1
        except LockUnavailable:
            code = 1
    finally:
        pinned.close()
    if code:
        anr_restore_if_unwatched()
        sys.exit(code)


def cmd_thaw_pid(t):
    """Resume ONE subprocess; its marker goes only once confirmed running
    (or gone)."""
    pinned, s = verify(t)
    pinned.close()
    try:
        with state_lock():
            ok = cont_pid_confirmed(t[0], s) and marker_remove(t[0])
    except LockUnavailable:
        ok = False
    anr_restore_if_unwatched()
    if not ok:
        sys.exit(1)


def cmd_kill_pid(t):
    fd, s = verify(t)
    if start_time(t[0]) != s:
        return
    fd.signal(signal.SIGCONT)
    fd.signal(signal.SIGTERM)
    kill_survivors([fd])
    # Gone (or confirmed running) entries leave frozen.json.
    reconcile_markers()
    anr_restore_if_unwatched()


def proc_role(pid):
    raw = read_kernel("/proc/%d/cmdline" % pid, CAP_CMDLINE)
    if not raw:
        return ""
    s = raw.decode("utf-8", "replace").replace("\0", " ")
    i = s.find("--type=")
    if i >= 0:
        t = s[i + 7:].split(" ", 1)[0]
        if t == "utility":
            j = s.find("--utility-sub-type=")
            return s[j + 19:].split(" ", 1)[0].split(".")[0] if j >= 0 else "utility"
        return {"renderer": "renderer", "gpu-process": "gpu", "zygote": "zygote",
                "crashpad-handler": "crashpad"}.get(t, t)
    return "crashpad" if "crashpad" in s else ""


ROLE_RANK = {"browser": 0, "renderer": 1, "gpu": 2, "network": 3, "audio": 4,
             "utility": 5, "storage": 5, "zygote": 6, "crashpad": 7}


def cmd_procs(t):
    verify(t)[0].close()
    members = comm_family(t[0])
    drm_by_pid = drm_per_pid_kb(members)
    rows = []
    for p in members:
        pid_drm_kb = drm_by_pid.get(p, 0)
        mem_kb = family_mem_kb([p], pid_drm_kb)
        rows.append({"pid": p, "start": 0, "comm": cap_str(comm(p)),
                     "role": cap_str("browser" if p == t[0] else proc_role(p)),
                     "rss_mb": mem_kb // 1024, "gpu_mb": pid_drm_kb // 1024,
                     "state": pid_state(p)})
    rows.sort(key=lambda r: (ROLE_RANK.get(r["role"], 1), -(r["rss_mb"] + r["gpu_mb"])))
    rows = rows[:40]
    for r in rows:
        r["start"] = start_time(r["pid"]) or 0
    out(rows)


def _read_cmdline_clean(pid, cap=320):
    try:
        with open("/proc/%d/cmdline" % pid, "rb") as f:
            raw = f.read(4096)
    except OSError:
        return ""
    chars = []
    prev_sp = True
    for b in raw:
        if b in (0, 10, 13, 9):
            ch = " "
        elif 0x20 <= b != 0x7F:
            ch = chr(b)
        else:
            continue
        if ch == " ":
            if prev_sp:
                continue
            prev_sp = True
        else:
            prev_sp = False
        chars.append(ch)
        if len(chars) >= cap:
            break
    return "".join(chars).rstrip()


def _parse_stat_detail(text):
    rp = text.rfind(")")
    if rp < 0 or rp + 2 > len(text):
        return None
    parts = text[rp + 2:].split()
    if len(parts) < 20:
        return None
    st = parts[0][0] if parts[0] and parts[0][0].isalpha() else "?"
    def _u(idx):
        try:
            return int(parts[idx])
        except ValueError:
            return 0
    # parts[0]=state, [1]=ppid, [7]=minflt, [9]=majflt, [11]=utime, [12]=stime,
    # [16]=nice, [17]=num_threads, [19]=starttime
    return (st, _u(1), _u(7), _u(9), _u(11), _u(12), _u(16), _u(17), _u(19))


def _parse_smaps_detail(text):
    pss = None
    pc = pd = sc = sd = sp = 0
    for line in text.splitlines():
        for prefix, slot in (("Pss:", 0), ("Private_Clean:", 1), ("Private_Dirty:", 2),
                             ("Shared_Clean:", 3), ("Shared_Dirty:", 4), ("SwapPss:", 5)):
            if line.startswith(prefix):
                toks = line[len(prefix):].split()
                if toks:
                    try:
                        val = int(toks[0])
                    except ValueError:
                        val = 0
                    if slot == 0: pss = val
                    elif slot == 1: pc = val
                    elif slot == 2: pd = val
                    elif slot == 3: sc = val
                    elif slot == 4: sd = val
                    elif slot == 5: sp = val
                break
    if pss is None:
        return None
    return (pss, pc + pd, sc + sd, sp)


def _parse_status_detail(text):
    vals = {"VmRSS:": 0, "VmSwap:": 0, "RssAnon:": 0, "RssFile:": 0, "RssShmem:": 0,
            "voluntary_ctxt_switches:": 0, "nonvoluntary_ctxt_switches:": 0}
    for line in text.splitlines():
        for k in vals:
            if line.startswith(k):
                toks = line[len(k):].split()
                if toks:
                    try:
                        vals[k] = int(toks[0])
                    except ValueError:
                        pass
                break
    return (vals["VmRSS:"], vals["VmSwap:"], vals["RssAnon:"], vals["RssFile:"],
            vals["RssShmem:"], vals["voluntary_ctxt_switches:"], vals["nonvoluntary_ctxt_switches:"])


def _read_io_detail(pid):
    text = read_trim("/proc/%d/io" % pid, CAP_STATUS)
    if not text:
        return None
    vals = {"rchar:": 0, "wchar:": 0, "syscr:": 0, "syscw:": 0, "read_bytes:": 0, "write_bytes:": 0}
    for line in text.splitlines():
        for k in vals:
            if line.startswith(k):
                toks = line[len(k):].split()
                if toks:
                    try:
                        vals[k] = int(toks[0])
                    except ValueError:
                        pass
                break
    return (vals["rchar:"], vals["wchar:"], vals["syscr:"], vals["syscw:"],
            vals["read_bytes:"], vals["write_bytes:"])


def _fd_count(pid):
    try:
        it = os.scandir("/proc/%d/fd" % pid)
    except OSError:
        return None
    n = 0
    with it:
        for _ in it:
            n += 1
            if n >= 8192:
                break
    return n


def _is_dedicated_unit(unit):
    return (
        (unit.endswith(".service") or unit.endswith(".scope"))
        and not unit.startswith("session-")
        and not unit.startswith("user@")
        and unit != "init.scope"
    )


def _is_protected_comm(name):
    return name in EXCLUDE_COMMS or name in PROTECT_COMMS


def _parse_search_terms(raw_query):
    raw = (raw_query or "")[:256]
    terms = [s.strip().lower() for s in raw.split("+")]
    return [t for t in terms if t][:8]


def _self_wrapper_pids():
    skip = {os.getpid()}
    cur = os.getpid()
    for _ in range(4):
        sd = _parse_stat_detail(read_trim("/proc/%d/stat" % cur, CAP_STATUS) or "")
        ppid = sd[1] if sd else 0
        if ppid <= 1 or ppid in skip:
            break
        cmdl = _read_cmdline_clean(ppid, 256)
        if "task-manager" not in cmdl:
            break
        skip.add(ppid)
        cur = ppid
    return skip


def cmd_search(raw_query):
    terms = _parse_search_terms(raw_query)
    if not terms:
        out({"background": [], "system": []})
        return
    uid = os.getuid()
    skip_pids = _self_wrapper_pids()
    by_pid = group_by_pid(clients(monitors()))
    windowed_comms = {comm(p) for p in by_pid if comm(p) not in EXCLUDE_COMMS}
    marks = marker_pids()
    our_units = marker_units()

    bg_groups = {}
    sys_groups = {}
    try:
        entries = list(os.scandir("/proc"))
    except OSError:
        out({"background": [], "system": []})
        return
    for e in entries:
        if not e.name.isdigit():
            continue
        pid = int(e.name)
        if pid in skip_pids or any(pid == wp for wp in by_pid):
            continue
        try:
            st = os.stat(e.path)
        except OSError:
            continue
        owned = st.st_uid == uid
        c = comm(pid)
        if owned and c in windowed_comms:
            continue
        c_low = c.lower()
        matched = any((t in c_low) or (t in e.name) for t in terms)
        cg = proc_cgroup(pid)
        unit = cg[1] if cg else ""
        if not matched and unit:
            u_low = unit.lower()
            matched = any(t in u_low for t in terms)
        cmdl = ""
        if not matched:
            cmdl = _read_cmdline_clean(pid, 320)
            cmd_low = cmdl.lower()
            matched = any(t in cmd_low for t in terms)
        if not matched:
            continue
        if not cmdl:
            cmdl = _read_cmdline_clean(pid, 320)
        txt = read_trim("/proc/%d/status" % pid, CAP_STATUS) or ""
        r, s, _ = parse_status_kb(txt)
        target_map = bg_groups if owned else sys_groups
        g = target_map.get(c)
        if g is None:
            g = [0, 0, [], "", ""]
            target_map[c] = g
        g[0] += r
        g[1] += s
        g[2].append(pid)
        if not g[3] or len(cmdl) > len(g[3]):
            g[3] = cmdl
        if not g[4] and unit:
            g[4] = unit

    global_drm = global_drm_per_pid_kb()
    bg_rows = []
    for name, (rkb, skb, pids, cmdl, unit_hint) in bg_groups.items():
        biggest = max(pids, key=rss_kb)
        cg_info = proc_cgroup(biggest)
        prot = _is_protected_comm(name)
        if cg_info and not prot and scope_safe_to_freeze(cg_info[0], cg_info[1]):
            mechanism = "scope"
            unit = cg_info[1]
            frozen = scope_frozen(cg_info[0]) or (unit in our_units)
        else:
            mechanism = "none" if prot else "signal"
            unit = cg_info[1] if cg_info else unit_hint
            frozen = (not prot) and (biggest in marks) and pid_stopped(biggest)
        drm_kb = drm_family_kb(pids, global_drm)
        pss_kb = family_mem_kb(pids, drm_kb)
        bg_rows.append((pss_kb + drm_kb + skb, {
            "name": cap_str(name),
            "hkey": "bg:" + cap_str(name),
            "rss_mb": pss_kb // 1024,
            "rss_kb": pss_kb,
            "swap_mb": skb // 1024,
            "gpu_mb": drm_kb // 1024,
            "procs": len(pids),
            "pid": biggest,
            "start": start_time(biggest) or 0,
            "unit": cap_str(unit),
            "mechanism": mechanism,
            "frozen": bool(frozen),
            "protected": bool(prot),
            "cmdline": cmdl[:240],
        }))
    bg_rows.sort(key=lambda x: -x[0])

    sys_rows = []
    for name, (rkb, skb, pids, cmdl, unit_hint) in sys_groups.items():
        biggest = max(pids, key=rss_kb)
        sys_rows.append((rkb + skb, {
            "name": cap_str(name),
            "hkey": "sys:" + cap_str(name),
            "rss_mb": rkb // 1024,
            "rss_kb": rkb,
            "swap_mb": skb // 1024,
            "procs": len(pids),
            "pid": biggest,
            "start": start_time(biggest) or 0,
            "unit": cap_str(unit_hint),
            "protected": True,
            "cmdline": cmdl[:240],
        }))
    sys_rows.sort(key=lambda x: -x[0])
    out({"background": [r for _, r in bg_rows[:40]], "system": [r for _, r in sys_rows[:20]]})


def cmd_inspect(t):
    pid, want_start = t
    try:
        md = os.stat("/proc/%d" % pid)
    except OSError:
        out({"ok": False})
        return
    live_start = start_time(pid) or 0
    if want_start is not None and (live_start == 0 or live_start != want_start):
        out({"ok": False})
        return
    my_uid = os.getuid()
    proc_uid = md.st_uid
    owned = proc_uid == my_uid
    lead_comm = comm(pid)
    cg_info = proc_cgroup(pid)
    cgpath, unit = cg_info if cg_info else ("", "")

    member_set = {pid}
    if unit and _is_dedicated_unit(unit):
        u_pids = unit_procs_opt(cgpath)
        if u_pids:
            for p in u_pids[:512]:
                member_set.add(p)
    if owned:
        for p in comm_family(pid)[:512]:
            member_set.add(p)
    else:
        try:
            for e in os.scandir("/proc"):
                if len(member_set) >= 512:
                    break
                if not e.name.isdigit():
                    continue
                p = int(e.name)
                try:
                    if os.stat(e.path).st_uid == proc_uid and comm(p) == lead_comm:
                        member_set.add(p)
                except OSError:
                    continue
        except OSError:
            pass
    members = sorted(member_set)
    drm_by_pid = drm_per_pid_kb(members)

    _, total_jiffies, _ = cpu_times()
    clk = os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100
    if not clk or clk <= 0:
        clk = 100
    ncpu = os.cpu_count() or 1
    ts_ms = int(time.time() * 1000)
    up_txt = read_trim("/proc/uptime", 256) or ""
    try:
        sys_uptime_s = float(up_txt.split()[0]) if up_txt else 0.0
    except ValueError:
        sys_uptime_s = 0.0

    lead_stat_txt = read_trim("/proc/%d/stat" % pid, CAP_STATUS) or ""
    lead_sd = _parse_stat_detail(lead_stat_txt)
    lead_state = lead_sd[0] if lead_sd else "?"
    lead_ppid = lead_sd[1] if lead_sd else 0
    lead_nice = lead_sd[6] if lead_sd else 0
    uptime_s = int(max(0.0, sys_uptime_s - (live_start / float(clk)))) if live_start > 0 else 0

    try:
        exe = os.readlink("/proc/%d/exe" % pid)[:256]
    except OSError:
        exe = ""
    lead_cmdline = _read_cmdline_clean(pid, 480)

    def _opt_int(path):
        txt = (read_trim(path, 64) or "").strip()
        try:
            return int(txt) if txt else None
        except ValueError:
            return None

    oom_score = _opt_int("/proc/%d/oom_score" % pid)
    oom_score_adj = _opt_int("/proc/%d/oom_score_adj" % pid)
    timerslack_ns = _opt_int("/proc/%d/timerslack_ns" % pid)
    mem_high_mb = None
    if cgpath and cg_path_ok(cgpath):
        mh = _opt_int(CGROOT + cgpath + "/memory.high")
        if mh is not None:
            mem_high_mb = mh // (1024 * 1024)

    prot = (not owned) or _is_protected_comm(lead_comm)
    marks = marker_pids() if owned else set()
    our_units = marker_units() if owned else set()
    if prot:
        mechanism, frozen = "none", False
    elif cgpath and scope_safe_to_freeze(cgpath, unit):
        mechanism = "scope"
        frozen = scope_frozen(cgpath) or (unit in our_units)
    else:
        mechanism = "signal"
        frozen = (pid in marks) and pid_stopped(pid)

    sum_threads = sum_utime = sum_stime = sum_minflt = sum_majflt = 0
    sum_rss = sum_pss = sum_uss = sum_shared = sum_anon = sum_file = sum_shmem = 0
    sum_swap = sum_swap_pss = sum_vctxt = sum_nvctxt = sum_gpu_kb = 0
    any_io = False
    sum_rchar = sum_wchar = sum_syscr = sum_syscw = sum_rbytes = sum_wbytes = 0
    any_fd = False
    sum_fd = 0
    mrows = []

    for p in members:
        sd = _parse_stat_detail(read_trim("/proc/%d/stat" % p, CAP_STATUS) or "")
        if sd:
            st, ppid, minf, majf, ut, stm, ni, th, pstart = sd
        else:
            st, ppid, minf, majf, ut, stm, ni, th, pstart = "?", 0, 0, 0, 0, 0, 0, 1, (start_time(p) or 0)
        sum_threads += th
        sum_utime += ut
        sum_stime += stm
        sum_minflt += minf
        sum_majflt += majf

        rss, swp, anon, fl, shmem, vctx, nvctx = _parse_status_detail(
            read_trim("/proc/%d/status" % p, CAP_STATUS) or ""
        )
        smaps = _parse_smaps_detail(read_trim("/proc/%d/smaps_rollup" % p, CAP_STATUS) or "")
        pss, uss, shared, swp_pss = smaps if smaps else (rss, max(0, rss - shmem), shmem, swp)
        pid_gpu_kb = drm_by_pid.get(p, 0)

        sum_rss += rss
        sum_pss += pss
        sum_uss += uss
        sum_shared += shared
        sum_anon += anon
        sum_file += fl
        sum_shmem += shmem
        sum_swap += swp
        sum_swap_pss += swp_pss
        sum_vctxt += vctx
        sum_nvctxt += nvctx
        sum_gpu_kb += pid_gpu_kb

        io_d = _read_io_detail(p)
        if io_d is not None:
            any_io = True
            sum_rchar += io_d[0]
            sum_wchar += io_d[1]
            sum_syscr += io_d[2]
            sum_syscw += io_d[3]
            sum_rbytes += io_d[4]
            sum_wbytes += io_d[5]
        fdc = _fd_count(p)
        if fdc is not None:
            any_fd = True
            sum_fd += fdc
        mrows.append({
            "pid": p, "ppid": ppid, "start": pstart,
            "comm": cap_str(comm(p)), "role": cap_str(proc_role(p)),
            "state": st, "threads": th, "nice": ni,
            "rss_kb": rss, "pss_kb": pss, "swap_kb": swp,
            "gpu_mb": pid_gpu_kb // 1024, "cpu_jiffies": ut + stm,
            "fd_count": fdc, "cmdline": _read_cmdline_clean(p, 200),
        })

    mrows.sort(key=lambda m: (0 if m["pid"] == pid else 1, -(m["pss_kb"] + m["gpu_mb"] * 1024)))
    mrows = mrows[:48]
    hkey = (unit if unit else ("bg:" + lead_comm)) if owned else ("sys:" + lead_comm)
    out({
        "ok": True, "ts_ms": ts_ms, "total_jiffies": total_jiffies, "clk_tck": clk, "ncpu": ncpu,
        "pid": pid, "ppid": lead_ppid, "start": live_start, "uid": proc_uid,
        "name": cap_str(lead_comm), "hkey": cap_str(hkey), "exe": exe, "cmdline": lead_cmdline,
        "unit": cap_str(unit), "cgroup": cgpath[:256], "state": lead_state,
        "frozen": bool(frozen), "protected": bool(prot), "owned": bool(owned),
        "mechanism": mechanism, "uptime_s": uptime_s, "nice": lead_nice,
        "threads": sum_threads, "procs": len(members),
        "cpu_jiffies": sum_utime + sum_stime,
        "utime_s": round(sum_utime / float(clk), 2),
        "stime_s": round(sum_stime / float(clk), 2),
        "voluntary_ctxt": sum_vctxt, "nonvoluntary_ctxt": sum_nvctxt,
        "timerslack_ns": timerslack_ns,
        "rss_kb": sum_rss, "pss_kb": sum_pss, "uss_kb": sum_uss, "shared_kb": sum_shared,
        "anon_kb": sum_anon, "file_kb": sum_file, "shmem_kb": sum_shmem,
        "swap_kb": sum_swap, "swap_pss_kb": sum_swap_pss, "gpu_mb": sum_gpu_kb // 1024,
        "minflt": sum_minflt, "majflt": sum_majflt,
        "oom_score": oom_score, "oom_score_adj": oom_score_adj, "mem_high_mb": mem_high_mb,
        "io_read_bytes": sum_rbytes if any_io else None,
        "io_write_bytes": sum_wbytes if any_io else None,
        "io_rchar": sum_rchar if any_io else None,
        "io_wchar": sum_wchar if any_io else None,
        "io_syscr": sum_syscr if any_io else None,
        "io_syscw": sum_syscw if any_io else None,
        "fd_count": sum_fd if any_fd else None,
        "members": mrows,
    })


def cmd_inspect_by_name(raw_name):
    q = (raw_name or "").strip()[:128].lower()
    if not q:
        out({"ok": False, "waiting": True, "query": ""})
        return
    uid = os.getuid()
    skip_pids = _self_wrapper_pids()
    q_svc = q + ".service"
    q_scp = q + ".scope"
    best = None  # (rank, rss_kb, pid)
    try:
        entries = list(os.scandir("/proc"))
    except OSError:
        entries = []
    for e in entries:
        if not e.name.isdigit():
            continue
        pid = int(e.name)
        if pid in skip_pids:
            continue
        try:
            st = os.stat(e.path)
        except OSError:
            continue
        owned = st.st_uid == uid
        c_low = comm(pid).lower()
        cg = proc_cgroup(pid)
        unit_low = cg[1].lower() if cg else ""
        if c_low == q:
            br = 4
        elif unit_low and unit_low in (q, q_svc, q_scp):
            br = 3
        elif q in c_low:
            br = 2
        elif (unit_low and q in unit_low) or (q in _read_cmdline_clean(pid, 320).lower()):
            br = 1
        else:
            continue
        rank = br + 4 if owned else br
        rkb = rss_kb(pid)
        cand = (rank, rkb, pid)
        if best is None or (cand[0], cand[1]) > (best[0], best[1]):
            best = cand
    if best is not None:
        cmd_inspect((best[2], None))
    else:
        out({"ok": False, "waiting": True, "query": q})


def cmd_pref(key, value):
    kind = PREF_KEYS.get(key)
    val = pref_value(kind, value) if kind else None
    if val is None:
        return
    d = state_dir()
    if not d:
        return
    fd = None
    try:
        deadline = time.monotonic() + 2.0
        while fd is None:
            fd = d.try_lock("prefs.lock")
            if fd is None:
                if time.monotonic() >= deadline:
                    warn("preferences lock timed out")
                    return
                time.sleep(.01)
        # Serialize the whole read/modify/replace, across both engines.
        v = read_prefs()
        v[key] = val
        d.write_atomic(PREFS, json.dumps(v, separators=(",", ":")).encode())
    except OSError:
        warn("preferences lock unavailable")
    finally:
        if fd is not None:
            os.close(fd)


def cmd_prefs_batch(pairs):
    """Apply multiple UI prefs atomically under `prefs.lock` (`key=val` or `key=__unset__`)."""
    updates = []
    for pair in pairs[:32]:
        if "=" not in pair:
            continue
        k, raw = pair.split("=", 1)
        kind = PREF_KEYS.get(k)
        if not kind:
            continue
        if raw == "__unset__":
            updates.append((k, None))
        else:
            val = pref_value(kind, raw)
            if val is not None:
                updates.append((k, val))
    if not updates:
        return
    d = state_dir()
    if not d:
        return
    fd = None
    try:
        deadline = time.monotonic() + 2.0
        while fd is None:
            fd = d.try_lock("prefs.lock")
            if fd is None:
                if time.monotonic() >= deadline:
                    warn("preferences lock timed out")
                    return
                time.sleep(.01)
        v = read_prefs()
        for k, val in updates:
            if val is None:
                v.pop(k, None)
            else:
                v[k] = val
        d.write_atomic(PREFS, json.dumps(v, separators=(",", ":")).encode())
    except OSError:
        warn("preferences lock unavailable")
    finally:
        if fd is not None:
            os.close(fd)


def cmd_probe():
    """Deterministic rootless hardware/kernel capability probe (mirrors Rust probe.rs)."""
    mem_total_mb = 0
    txt = read_trim("/proc/meminfo", 64 * 1024) or ""
    for line in txt.splitlines():
        if line.startswith("MemTotal:"):
            parts = line.split()
            if len(parts) >= 2 and parts[1].isdigit():
                mem_total_mb = int(parts[1]) // 1024
            break
    page_size_kb = max(1, os.sysconf("SC_PAGE_SIZE") // 1024)
    logical_cpus = os.cpu_count() or 1
    topo = cpu_topology()
    ecore_pct, p_cores = (topo[0], topo[1]) if topo else (None, None)
    scx_ops = read_sched_ext_ops()
    rdev, rsched = read_root_block_io()
    rot = (read_trim("/sys/dev/block/%s/queue/rotational" % rdev) == "1") if rdev else False
    btrfs = is_btrfs_root()

    drivers = []
    try:
        for name in sorted(os.listdir("/sys/class/drm")):
            if not name.startswith("card") or "-" in name:
                continue
            try:
                drv = os.path.basename(os.readlink("/sys/class/drm/%s/device/driver" % name))
                if drv and drv not in drivers:
                    drivers.append(drv)
            except OSError:
                pass
    except OSError:
        pass
    rank = {"legacy_or_sw": 0, "entry_igpu": 1, "pro_or_dgpu": 2}
    gpu_driver, gpu_class = "", "legacy_or_sw"
    for d in drivers:
        if d in ("apple-drm", "simpledrm", "vkms", "vgem", "evdi", "udl"):
            continue
        if d in ("nvidia", "amdgpu", "nouveau"):
            cls = "entry_igpu" if mem_total_mb <= 4096 else "pro_or_dgpu"
        elif d.startswith("aurora") or d == "asahi":
            cls = "pro_or_dgpu" if mem_total_mb >= 12288 else "entry_igpu"
        elif d == "xe":
            cls = "pro_or_dgpu" if mem_total_mb >= 16384 else "entry_igpu"
        elif d == "i915":
            cls = "legacy_or_sw" if mem_total_mb <= 4096 else "entry_igpu"
        else:
            cls = "legacy_or_sw"
        if not gpu_driver or rank[cls] > rank[gpu_class]:
            gpu_driver, gpu_class = d, cls
    if not gpu_driver:
        gpu_driver, gpu_class = "software", "legacy_or_sw"

    zram_b = read_trim("/sys/block/zram0/disksize") or "0"
    zram_mb = (int(zram_b) // (1024 * 1024)) if zram_b.isdigit() else 0
    zram_algo = ""
    for tok in (read_trim("/sys/block/zram0/comp_algorithm") or "").split():
        if tok.startswith("[") and tok.endswith("]") and len(tok) > 2:
            zram_algo = tok[1:-1]
            break
    swaps_txt = read_trim("/proc/swaps", 32 * 1024) or ""
    has_swap = zram_mb > 0 or any(l.strip() for l in swaps_txt.splitlines()[1:])

    has_battery = False
    try:
        for ent in os.listdir("/sys/class/power_supply"):
            p = "/sys/class/power_supply/" + ent
            if read_trim(p + "/type") == "Battery" and read_trim(p + "/scope") != "Device":
                has_battery = True
                break
    except OSError:
        pass

    has_cpu_ctrl = has_controller(user_root(), "cgroup.controllers", "cpu")
    if not has_cpu_ctrl:
        xdg = os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config")
        for cp in ("/etc/systemd/user/app-.scope.d/10-omarchy.conf",
                   "/usr/lib/systemd/user/app-.scope.d/10-omarchy.conf",
                   xdg + "/systemd/user/app-.scope.d/10-omarchy-tm-cpu.conf",
                   xdg + "/systemd/user/app-.scope.d/10-omarchy-cpu.conf"):
            t = read_trim(cp, 4096) or ""
            if any(l.lstrip().startswith("CPUWeight=") for l in t.splitlines()):
                has_cpu_ctrl = True
                break

    has_rlimit_nice = False
    for line in (read_trim("/proc/self/limits", 16 * 1024) or "").splitlines():
        if line.startswith("Max nice priority"):
            toks = line.split()
            if toks and toks[-1].isdigit() and int(toks[-1]) >= 20:
                has_rlimit_nice = True
            break

    cap_timerslack = False
    orig_sl = read_trim("/proc/self/timerslack_ns")
    if orig_sl is not None:
        try:
            write_kernel_io("/proc/self/timerslack_ns", "50000000")
            cap_timerslack = read_trim("/proc/self/timerslack_ns") == "50000000"
        except OSError:
            pass
        finally:
            try:
                write_kernel_io("/proc/self/timerslack_ns", orig_sl)
            except OSError:
                pass
    pid = os.getpid()
    cap_ioprio = False
    orig_io = ioprio_get(pid)
    if orig_io is not None:
        try:
            cap_ioprio = bool(ioprio_set(pid, IOPRIO_CLASS_IDLE) and ioprio_get(pid) == IOPRIO_CLASS_IDLE)
        finally:
            ioprio_set(pid, orig_io)
    cap_uclamp = False
    orig_uc = get_task_uclamp_max(pid) if "get_task_uclamp_max" in globals() else None
    if orig_uc is not None and "set_task_uclamp_max" in globals():
        tv = 768 if orig_uc == 512 else 512
        try:
            cap_uclamp = bool(set_task_uclamp_max(pid, tv) and get_task_uclamp_max(pid) == tv)
        finally:
            set_task_uclamp_max(pid, orig_uc)
    cap_eevdf = False
    cap_nice_20 = False
    if has_rlimit_nice:
        try:
            os.setpriority(os.PRIO_PROCESS, 0, 5)
            os.setpriority(os.PRIO_PROCESS, 0, 0)
            cap_nice_20 = True
        except OSError:
            pass

    gb_str = "%d GB" % max(1, (mem_total_mb + 512) // 1024)
    recs = []
    if 0 < mem_total_mb <= 4096:
        recs.append({"key": "governorProfile", "value": "proactive", "status": "value",
                     "reason_code": "probeGovProactiveLowRam", "reason_arg": gb_str})
    else:
        recs.append({"key": "governorProfile", "value": "auto", "status": "value",
                     "reason_code": "probeGovAuto", "reason_arg": gb_str})

    ram_cap = 85 if 0 < mem_total_mb <= 4096 else (91 if mem_total_mb <= 9216 else (90 if mem_total_mb <= 18432 else (92 if mem_total_mb <= 36864 else 94)))
    recs.append({"key": "watchMaxRam", "value": ram_cap, "status": "value",
                 "reason_code": "probeWatchRamTier", "reason_arg": "%d%%" % ram_cap})

    if has_swap:
        arg = (("zram " + zram_algo).strip() if zram_mb > 0 else "swap")
        recs.append({"key": "govReclaim", "value": True, "status": "on",
                     "reason_code": "probeReclaimOn", "reason_arg": arg})
    else:
        recs.append({"key": "govReclaim", "value": False, "status": "unsupported",
                     "reason_code": "probeReclaimNoSwap", "reason_arg": ""})

    if scx_ops:
        recs.append({"key": "govAppNap", "value": True, "status": "on",
                     "reason_code": "probeAppNapScx", "reason_arg": scx_ops})
    elif not has_cpu_ctrl:
        recs.append({"key": "govAppNap", "value": True, "status": "needs_dropin",
                     "reason_code": "probeNeedsCpuDropin", "reason_arg": "+cpu"})
    else:
        recs.append({"key": "govAppNap", "value": True, "status": "on",
                     "reason_code": "probeAppNapOn", "reason_arg": ""})

    if scx_ops:
        recs.append({"key": "govSessionBoost", "value": "off", "status": "off",
                     "reason_code": "probeDeferScx", "reason_arg": scx_ops})
    elif p_cores is not None:
        if p_cores >= 4 and cap_uclamp:
            recs.append({"key": "govSessionBoost", "value": "auto", "status": "value",
                         "reason_code": "probeSessionBoostHybrid", "reason_arg": "%dP" % p_cores})
        else:
            recs.append({"key": "govSessionBoost", "value": "off", "status": "off",
                         "reason_code": "probeSessionBoostFewPcores", "reason_arg": "%dP" % p_cores})
    else:
        recs.append({"key": "govSessionBoost", "value": "off", "status": "unsupported",
                     "reason_code": "probeSessionBoostHomog", "reason_arg": ""})

    recs.append({"key": "govTimerslack", "value": cap_timerslack,
                 "status": "on" if cap_timerslack else "unsupported",
                 "reason_code": "probeTimerslackOn" if cap_timerslack else "probeTimerslackUnsupported",
                 "reason_arg": ""})

    if rsched in ("bfq", "mq-deadline") and cap_ioprio:
        recs.append({"key": "govIoQos", "value": True, "status": "on",
                     "reason_code": "probeIoQosSupported", "reason_arg": rsched})
    else:
        recs.append({"key": "govIoQos", "value": False, "status": "unsupported",
                     "reason_code": "probeIoQosInactive", "reason_arg": rsched or "unknown"})

    if gpu_class == "legacy_or_sw":
        recs.append({"key": "govFrameGuard", "value": True, "status": "on",
                     "reason_code": "probeFrameGuardLegacyGpu", "reason_arg": gpu_driver})
    else:
        recs.append({"key": "govFrameGuard", "value": False, "status": "off",
                     "reason_code": "probeFrameGuardFastGpu", "reason_arg": gpu_driver})

    enough_cores = (p_cores >= 4) if p_cores is not None else (logical_cpus >= 8)
    if scx_ops:
        recs.append({"key": "govFocusBoost", "value": False, "status": "off",
                     "reason_code": "probeDeferScx", "reason_arg": scx_ops})
    elif not enough_cores or mem_total_mb < 12288:
        arg = ("%dP" % p_cores) if p_cores is not None else ("%dC / %s" % (logical_cpus, gb_str))
        recs.append({"key": "govFocusBoost", "value": False, "status": "off",
                     "reason_code": "probeFocusBoostThermalGuard", "reason_arg": arg})
    elif not has_cpu_ctrl:
        recs.append({"key": "govFocusBoost", "value": False, "status": "needs_dropin",
                     "reason_code": "probeNeedsCpuDropin", "reason_arg": "+cpu"})
    else:
        recs.append({"key": "govFocusBoost", "value": True, "status": "on",
                     "reason_code": "probeFocusBoostOn", "reason_arg": "cpu.weight 500"})

    if (0 < mem_total_mb <= 4096) or gpu_class == "legacy_or_sw":
        recs.append({"key": "smoothGraphs", "value": False, "status": "off",
                     "reason_code": "probeSmoothGraphsOff", "reason_arg": gpu_driver})
    else:
        recs.append({"key": "smoothGraphs", "value": True, "status": "on",
                     "reason_code": "probeSmoothGraphsOn", "reason_arg": ""})

    out({
        "hardware": {
            "mem_total_mb": mem_total_mb, "page_size_kb": page_size_kb,
            "logical_cpus": logical_cpus, "p_cores": p_cores,
            "ecore_uclamp_pct": ecore_pct, "sched_ext_ops": scx_ops,
            "root_io_sched": rsched, "root_rotational": rot, "btrfs_root": btrfs,
            "gpu_driver": gpu_driver, "gpu_class": gpu_class,
            "zram_mb": zram_mb, "zram_algo": zram_algo, "has_swap": has_swap,
            "has_battery": has_battery, "has_cpu_ctrl": has_cpu_ctrl,
            "has_rlimit_nice": has_rlimit_nice,
        },
        "caps": {
            "uclamp": cap_uclamp, "eevdf_slice": cap_eevdf,
            "timerslack": cap_timerslack, "ioprio": cap_ioprio, "nice_20": cap_nice_20,
        },
        "recommendations": recs,
    })


def cmd_rule(comm_name, mode):
    """Set or clear a per-app memory rule (`pin` | `eager` | `smart`)."""
    if not valid_rule_comm(comm_name) or mode not in ("pin", "eager", "smart", "clear", "none"):
        return
    d = state_dir()
    if not d:
        return
    fd = None
    try:
        deadline = time.monotonic() + 2.0
        while fd is None:
            fd = d.try_lock("prefs.lock")
            if fd is None:
                if time.monotonic() >= deadline:
                    warn("preferences lock timed out")
                    return
                time.sleep(.01)
        v = read_prefs()
        rules = dict(v.get("memRules", {})) if isinstance(v.get("memRules"), dict) else {}
        if mode in ("pin", "eager"):
            rules[comm_name] = mode
        else:
            rules.pop(comm_name, None)
        if rules:
            v["memRules"] = rules
        else:
            v.pop("memRules", None)
        d.write_atomic(PREFS, json.dumps(v, separators=(",", ":")).encode())
    except OSError:
        warn("preferences lock unavailable")
    finally:
        if fd is not None:
            os.close(fd)


def cmd_history():
    v = read_json(runtime(), HISTORY)
    sys.stdout.write((json.dumps(v, separators=(",", ":")) if isinstance(v, dict)
                      else EMPTY_HISTORY) + "\n")


def cmd_popup(arg):
    d = runtime()
    if not d:
        sys.exit(1)
    if arg is None:
        b = d.read_kernel("popup", 16)
        print(1 if b and b[:1] == b"1" else 0)
    elif arg in ("0", "1"):
        if not d.write_atomic("popup", arg.encode()):
            sys.exit(1)
    else:
        usage()


def cmd_binds():
    r = hypr_request("j/binds", 2 * 1024 * 1024)
    try:
        arr = json.loads(r) if r else []
    except ValueError:
        arr = []
    descs = {b.get("description") for b in arr if isinstance(b, dict)} if isinstance(arr, list) else set()
    out({"show": "Task Manager" in descs, "reset": "Force reset shell" in descs})


# Socket2 events that can change a veil's geometry, workspace, visibility or
# stacking (the card runs veil-sync on each).
FOLLOW_EVENTS = ("activewindowv2>>", "movewindowv2>>", "closewindow>>", "openwindow>>",
                 "workspace>>", "workspacev2>>", "focusedmon>>", "focusedmonv2>>",
                 "changefloatingmode>>", "fullscreen>>", "activespecial>>", "pin>>")


def cmd_follow():
    s = _socket(".socket2.sock")
    if not s:
        warn("follow: cannot connect to the Hyprland event socket")
        sys.exit(1)
    s.settimeout(None)
    keep = FOLLOW_EVENTS
    line, overflow = bytearray(), False
    while True:
        try:
            b = s.recv(8192)
        except OSError:
            return
        if not b:
            return
        for ch in b:
            if ch == 10:
                if not overflow:
                    try:
                        l = line.decode("utf-8")
                    except UnicodeDecodeError:
                        l = ""
                    if l.startswith(keep):
                        try:
                            sys.stdout.write(l + "\n")
                            sys.stdout.flush()
                        except OSError:
                            return
                line.clear()
                overflow = False
            elif not overflow:
                if len(line) >= EVENT_LINE_CAP:
                    overflow = True
                    line.clear()
                else:
                    line.append(ch)


def wait_stdin_eof():
    while True:
        try:
            if not os.read(0, 256):
                return
        except OSError:
            return


def cmd_veil_lock():
    d = runtime()
    try:
        fd = d.try_lock("veil.lock") if d else -1
    except OSError:
        fd = -1
    if fd is None:
        print("busy")
        return
    if fd < 0:
        print("error")
        sys.exit(1)
    print("owned", flush=True)
    wait_stdin_eof()


# ---------- veil-sync ----------
# Same as bin/task-manager-rs/src/veil.rs: glue every veil window
# (tm-veil:<addr>) to its frozen window in ONE [[BATCH]] request: geometry
# both ways, workspace and pin, and the exact Z-order per visible workspace
# (re-sent only when the stacking signature changed, or with --force-z).
# Only addresses and plain integers ever reach the Lua dispatches. A client
# is a veil only when it is ALSO owned by our own shell process (quickshell,
# same uid), and it is only glued to a window this engine froze.

VEIL_PREFIX = "tm-veil:"
VEIL_MAX_COMMANDS = 512
VEIL_MAX = 256
I64_MAX = 2 ** 63 - 1


def _veil_target(c):
    t = c["initial_title"]
    if t.startswith(VEIL_PREFIX) and valid_address(t[len(VEIL_PREFIX):]):
        return t[len(VEIL_PREFIX):]
    return None


def _veil_for(c, shell):
    """The target when `c` is a REAL veil (owned by our shell)."""
    return _veil_target(c) if c.get("pid") in shell else None


def _vvisible(c):
    return c["mapped"] and not c["hidden"]


def _rect(c):
    return [c["x"], c["y"], c["w"], c["h"]]


_SPECIAL_CHARS = set("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-")


def valid_special_ws(name):
    """A special workspace name as Hyprland prints it ("special:magic"): the
    only workspace name ever interpolated into a dispatch."""
    return (isinstance(name, str) and len(name) <= 72 and name.startswith("special:")
            and len(name) > len("special:") and all(c in _SPECIAL_CHARS for c in name[len("special:"):]))


def parse_veil_clients(arr):
    """j/clients, validated: entries without a well-formed address dropped."""
    out = []
    for c in (arr if isinstance(arr, list) else [])[:MAX_CLIENTS]:
        if not isinstance(c, dict) or not valid_address(c.get("address")):
            continue
        at = c.get("at") if isinstance(c.get("at"), list) else []
        size = c.get("size") if isinstance(c.get("size"), list) else []
        ws = c.get("workspace")
        title = c.get("initialTitle") if isinstance(c.get("initialTitle"), str) else ""
        fh = c.get("focusHistoryID")
        pid = c.get("pid")
        out.append({
            "address": c["address"], "initial_title": title[:64],
            "pid": pid if isinstance(pid, int) and not isinstance(pid, bool) and pid > 0 else 0,
            "x": _i(at[0]) if at else 0, "y": _i(at[1]) if len(at) > 1 else 0,
            "w": _i(size[0]) if size else 0, "h": _i(size[1]) if len(size) > 1 else 0,
            "ws": _i(ws.get("id")) if isinstance(ws, dict) else 0,
            "ws_name": ws["name"] if isinstance(ws, dict) and valid_special_ws(ws.get("name")) else "",
            "floating": _flag(c.get("floating")), "pinned": _flag(c.get("pinned")),
            "mapped": c.get("mapped") if isinstance(c.get("mapped"), bool) else True,
            "hidden": _flag(c.get("hidden")),
            "fhid": fh if isinstance(fh, int) and not isinstance(fh, bool) else I64_MAX,
            "fullscreen": fs_covering(c.get("fullscreen")),
        })
    return out


def parse_visible_ws(arr):
    out = []
    for m in (arr if isinstance(arr, list) else [])[:64]:
        if not isinstance(m, dict):
            continue
        for key in ("activeWorkspace", "specialWorkspace"):
            w = m.get(key)
            wid = w.get("id") if isinstance(w, dict) else None
            if isinstance(wid, int) and not isinstance(wid, bool) and wid != 0 and wid not in out:
                out.append(wid)
    return out


def _int(n):
    return isinstance(n, int) and not isinstance(n, bool)


def veil_state_from_json(v):
    """geo: target -> {"veil", "ws", "rect"}; legacy bare rects are dropped
    (the first sync after an upgrade never drags anything)."""
    st_ = {"geo": {}, "zsig": {}}
    if not isinstance(v, dict):
        return st_
    geo = v.get("geo")
    if isinstance(geo, dict):
        for k, g in list(geo.items())[:VEIL_MAX]:
            if not valid_address(k) or not isinstance(g, dict):
                continue
            r = g.get("rect")
            if (valid_address(g.get("veil")) and _int(g.get("ws")) and isinstance(r, list)
                    and len(r) == 4 and all(_int(n) for n in r)):
                st_["geo"][k] = {"veil": g["veil"], "ws": g["ws"], "rect": list(r)}
    z = v.get("zsig")
    if isinstance(z, dict):
        for k, sig in list(z.items())[:VEIL_MAX]:
            try:
                ws = int(k)
            except ValueError:
                continue
            if isinstance(sig, str) and len(sig) <= 16 * 1024 and str(ws) == k:
                st_["zsig"][ws] = sig
    return st_


def veil_state_to_json(st_):
    return {"geo": {k: {"veil": g["veil"], "ws": g["ws"], "rect": list(g["rect"])}
                    for k, g in st_["geo"].items()},
            "zsig": {str(k): s for k, s in st_["zsig"].items()}}


def _lua_int(n):
    return min(max(n, -1000000), 1000000)


def veil_cmd_move(addr, x, y):
    return 'dispatch hl.dsp.window.move({ x = %d, y = %d, window = "address:%s" })' % (
        _lua_int(x), _lua_int(y), addr)


def veil_cmd_resize(addr, w, h):
    return 'dispatch hl.dsp.window.resize({ window = "address:%s", x = %d, y = %d })' % (
        addr, _lua_int(max(w, 1)), _lua_int(max(h, 1)))


def veil_cmd_workspace(addr, ws):
    return 'dispatch hl.dsp.window.move({ workspace = "%d", follow = false, window = "address:%s" })' % (
        _lua_int(ws), addr)


def veil_cmd_workspace_named(addr, name):
    """Move to a special workspace (name validated); None when invalid."""
    if not valid_special_ws(name):
        return None
    return 'dispatch hl.dsp.window.move({ workspace = "%s", follow = false, window = "address:%s" })' % (
        name, addr)


def veil_cmd_pin(addr):
    return 'dispatch hl.dsp.window.pin({ window = "address:%s" })' % addr


def veil_cmd_z(addr, mode):
    return 'dispatch hl.dsp.window.alter_zorder({ mode = "%s", window = "address:%s" })' % (
        "top" if mode == "top" else "bottom", addr)


def _differs(a, b, px):
    return any(abs(x - y) >= px for x, y in zip(a, b))


def _same_place(v, rw):
    return (rw["pinned"] and v["pinned"]) or (not rw["pinned"] and not v["pinned"] and v["ws"] == rw["ws"])


def _veil_z_in_place(clients_, pos, v, rw, shell):
    """True when `v` sits in its proper compositor Z-order slot relative to
    `rw` and sibling real windows (`clients_` is in Hyprland's bottom-to-top
    `m_windows` order)."""
    vp = pos.get(v["address"])
    rp = pos.get(rw["address"])
    if vp is None or rp is None:
        return False
    if rw["fullscreen"]:
        return vp > rp
    if not rw["floating"]:
        return not any(
            _veil_for(c, shell) is None and _vvisible(c) and c["ws"] == rw["ws"]
            and c["floating"] and not c["fullscreen"] and not c["pinned"] and i < vp
            for i, c in enumerate(clients_)
        )
    if vp <= rp:
        return False
    return not any(
        c["address"] != rw["address"] and _veil_for(c, shell) is None and _vvisible(c)
        and c["ws"] == rw["ws"] and c["floating"] and not c["fullscreen"]
        and c["pinned"] == rw["pinned"] and rp < i < vp
        for i, c in enumerate(clients_)
    )


def placed_veils(clients_, shell, frozen):
    """target -> veil for real veils (our shell's) over a window we froze and
    that is still frozen (`frozen`), covering it: rect within 4 px, same
    workspace / pin state, and proper Z-order. Unauthenticated veils or
    unfrozen targets never appear."""
    pos = {c["address"]: i for i, c in enumerate(clients_)}
    out = {}
    for v in clients_:
        t = _veil_for(v, shell) if _vvisible(v) else None
        if t is None or t in out or t not in frozen:
            continue
        rw = next((c for c in clients_ if c["address"] == t and _veil_for(c, shell) is None), None)
        if (rw is not None and not _differs(_rect(v), _rect(rw), 4)
                and _same_place(v, rw) and _veil_z_in_place(clients_, pos, v, rw, shell)):
            out[t] = v["address"]
    return out


def plan_veil_sync(clients_, visible_ws, prev, force_z, shell, frozen):
    """Pure planner: (commands, next state, placed target -> veil). `shell`:
    pids of our own shell (the only veil owners); `frozen`: addresses of the
    windows this engine froze (the only veil targets)."""
    p = plan_veil_sync_full(clients_, visible_ws, prev, force_z, shell, frozen)
    return p["cmds"], p["next"], p["placed"]


def state_after_failed_batch(prev, restacked):
    """After a FAILED batch: the previous glue points, minus the stacking
    signature of every workspace a restack was attempted on (so even a
    failed --force-z restack is retried by the very next normal sync)."""
    return {"geo": dict(prev["geo"]),
            "zsig": {ws: sig for ws, sig in prev["zsig"].items() if ws not in restacked}}


def plan_veil_sync_full(clients_, visible_ws, prev, force_z, shell, frozen):
    """The plan plus `restacked`: workspaces whose restack is in the commands."""
    cmds, nxt = [], {"geo": {}, "zsig": {}}
    real = {c["address"]: c for c in clients_ if _veil_for(c, shell) is None}
    pairs = []
    for v in clients_:
        t = _veil_for(v, shell) if _vvisible(v) else None
        rw = real.get(t) if t and t in frozen else None
        if rw is None or not _vvisible(rw):
            continue
        if len(pairs) < VEIL_MAX and all(r["address"] != rw["address"] for _, r in pairs):
            pairs.append((v, rw))
    for vw, rw in pairs:
        # Workspace and pin first (a workspace move can reposition a floating
        # window on the destination monitor, so resize+move follow it).
        # Regular workspaces by id, special ones by their validated name.
        if not rw["pinned"] and rw["ws"] != vw["ws"]:
            if rw["ws"] >= 1:
                cmds.append(veil_cmd_workspace(vw["address"], rw["ws"]))
            elif rw["ws"] < 0:
                c = veil_cmd_workspace_named(vw["address"], rw.get("ws_name", ""))
                if c:
                    cmds.append(c)
        if rw["pinned"] != vw["pinned"]:
            cmds.append(veil_cmd_pin(vw["address"]))
        rr, vr = _rect(rw), _rect(vw)
        last = prev["geo"].get(rw["address"])
        # A drag only for the SAME veil instance on the same workspace: a
        # recreated veil or a migration never moves the real window.
        if (last is not None and rw["floating"] and last["veil"] == vw["address"]
                and last["ws"] == rw["ws"] and vw["ws"] == rw["ws"]
                and _differs(vr, last["rect"], 3) and not _differs(rr, last["rect"], 3)):
            # The user moved/resized the VEIL: glue the floating window to it.
            cmds += [veil_cmd_resize(rw["address"], vr[2], vr[3]), veil_cmd_move(rw["address"], vr[0], vr[1])]
            glued = vr
        else:
            if _differs(vr, rr, 2):
                cmds += [veil_cmd_resize(vw["address"], rr[2], rr[3]),
                         veil_cmd_move(vw["address"], rr[0], rr[1])]
            glued = rr
        nxt["geo"][rw["address"]] = {"veil": vw["address"], "ws": rw["ws"], "rect": glued}
    pos = {c["address"]: i for i, c in enumerate(clients_)}
    veil_of = {r["address"]: v["address"] for v, r in pairs}
    moved_or_pinned = {
        vw["address"] for vw, rw in pairs
        if (not rw["pinned"] and rw["ws"] != vw["ws"]) or rw["pinned"] != vw["pinned"]
    }
    ws_end = []
    for ws in sorted({r["ws"] for _, r in pairs if r["ws"] in visible_ws}):
        # Keep `on_ws` in exact `clients` (`m_windows`) bottom-to-top Z-order.
        # Never sort by `focusHistoryID`: under `follow_mouse` or `hl.dsp.focus`,
        # a buried window can hold fhid=0 while remaining behind another floating
        # window, which would otherwise raise its veil above the front window.
        on_ws = [c for c in clients_ if _veil_for(c, shell) is None and _vvisible(c) and c["ws"] == ws]
        # A non-frozen fullscreen window covers the workspace: nothing to stack.
        if any(c["fullscreen"] and c["address"] not in veil_of for c in on_ws):
            continue
        fs_frozen = sorted(v["address"] for v, r in pairs if r["ws"] == ws and r["fullscreen"])
        tiled = sorted(v["address"] for v, r in pairs if r["ws"] == ws and not r["floating"] and not r["fullscreen"])
        unpinned_stack = [c for c in on_ws if c["floating"] and not c["fullscreen"] and not c["pinned"]]
        pinned_stack = [c for c in on_ws if c["floating"] and not c["fullscreen"] and c["pinned"]]

        min_unpinned = pos.get(unpinned_stack[0]["address"]) if unpinned_stack else None
        tiled_ok = all(
            v not in moved_or_pinned and v in pos and (min_unpinned is None or pos[v] < min_unpinned)
            for v in tiled
        )

        def _stack_ok(stk):
            for i, c in enumerate(stk):
                v = veil_of.get(c["address"])
                if v is None:
                    continue
                if v in moved_or_pinned or c["address"] not in pos or v not in pos:
                    return False
                cp, vp = pos[c["address"]], pos[v]
                if vp <= cp:
                    return False
                if i + 1 < len(stk):
                    np = pos.get(stk[i + 1]["address"])
                    if np is None or vp >= np:
                        return False
            return True

        max_real = pos.get(on_ws[-1]["address"]) if on_ws else None
        fs_ok = all(
            v not in moved_or_pinned and v in pos and (max_real is None or pos[v] > max_real)
            for v in fs_frozen
        )
        z_ok = tiled_ok and _stack_ok(unpinned_stack) and _stack_ok(pinned_stack) and fs_ok

        sig = "fs:%s|t:%s|u:" % (",".join(fs_frozen), ",".join(tiled))
        for c in unpinned_stack:
            sig += c["address"]
            if c["address"] in veil_of:
                sig += "=" + veil_of[c["address"]]
            sig += ","
        sig += "|p:"
        for c in pinned_stack:
            sig += c["address"]
            if c["address"] in veil_of:
                sig += "=" + veil_of[c["address"]]
            sig += ","
        nxt["zsig"][ws] = sig
        if z_ok and not force_z:
            continue
        cmds += [veil_cmd_z(v, "bottom") for v in tiled]
        for stk in (unpinned_stack, pinned_stack):
            i0 = next((i for i, c in enumerate(stk) if c["address"] in veil_of), None)
            if i0 is not None:
                for k, c in enumerate(stk[i0:]):
                    if k > 0:
                        cmds.append(veil_cmd_z(c["address"], "top"))
                    if c["address"] in veil_of:
                        cmds.append(veil_cmd_z(veil_of[c["address"]], "top"))
        cmds += [veil_cmd_z(v, "top") for v in fs_frozen]
        ws_end.append((ws, len(cmds)))
    if len(cmds) > VEIL_MAX_COMMANDS:
        # A restack that did not fit is NOT recorded as enforced: the next
        # sync sees it as changed and sends it again.
        for ws, end in ws_end:
            if end > VEIL_MAX_COMMANDS:
                nxt["zsig"].pop(ws, None)
        cmds = cmds[:VEIL_MAX_COMMANDS]
    # Placement only from authenticated pairs (shell veil, frozen target).
    return {"cmds": cmds, "next": nxt, "placed": placed_veils(clients_, shell, frozen),
            "restacked": [ws for ws, _ in ws_end]}


def is_shell_veil_owner(pid):
    """Our own shell: a quickshell/qs process of ours (comm or executable)."""
    return isinstance(pid, int) and pid > 1 and owned_by_us(pid) and is_shell_process(pid)


def shell_pids(clients_):
    return {p for p in {c["pid"] for c in clients_ if _veil_target(c)} if is_shell_veil_owner(p)}


def frozen_targets(clients_, shell):
    wanted = {_veil_for(c, shell) for c in clients_} - {None}
    return frozen_window_addrs([(c["pid"], c["address"]) for c in clients_
                                if _veil_for(c, shell) is None and c["address"] in wanted])


def _veil_result(placed, n):
    return {"placed": sorted(placed), "placed_veils": dict(sorted(placed.items())), "commands": n}


def cmd_veil_sync(force_z):
    raw = hypr_query("clients")
    visible = parse_visible_ws(hypr_query("monitors"))
    if raw is None:
        out(_veil_result({}, 0))
        return
    clients_ = parse_veil_clients(raw)
    shell = shell_pids(clients_)
    frozen = frozen_targets(clients_, shell)
    prev = veil_state_from_json(read_json(runtime(), VEIL_STATE))
    plan = plan_veil_sync_full(clients_, visible, prev, force_z, shell, frozen)
    cmds, nxt, placed = plan["cmds"], plan["next"], plan["placed"]
    if cmds:
        if not hypr_batch(cmds):
            # Nothing is known to have taken: keep the previous glue points
            # and invalidate every attempted restack so it is retried.
            nxt = state_after_failed_batch(prev, plan["restacked"])
        # Confirm what the compositor now shows after ANY non-empty batch
        # (geometry OR restack-only), recomputing shell owners and live
        # frozen targets from the confirmation snapshot.
        again = hypr_query("clients")
        if again is not None:
            after = parse_veil_clients(again)
            after_shell = shell_pids(after)
            after_frozen = frozen_targets(after, after_shell)
            placed = placed_veils(after, after_shell, after_frozen)
        else:
            placed = {}
    if nxt != prev:
        d = runtime()
        if d:
            d.write_atomic(VEIL_STATE, json.dumps(veil_state_to_json(nxt), separators=(",", ":")).encode())
    out(_veil_result(placed, len(cmds)))


# ---------- ANR guard ----------
# Same as bin/task-manager-rs/src/anr.rs: Hyprland's "Application Not
# Responding" dialog is switched off at runtime (eval hl.config, nothing
# written to the user's files) BEFORE anything is frozen, kept off while
# pressure is high, something is frozen or for a grace period after, and the
# user's own values (saved first in anr.json, tagged with the compositor
# instance signature) are put back afterwards. anr.json is only the saved
# original, never proof that the option is off: every suppression re-checks
# the live option. Transitions run under the shared state.lock.

ANR_GRACE = 30.0
OPT_DIALOG = "misc:enable_anr_dialog"
OPT_PINGS = "misc:anr_missed_pings"
PINGS_SUPPRESSED = 99999


def _valid_pings(n):
    return isinstance(n, int) and not isinstance(n, bool) and 1 <= n < PINGS_SUPPRESSED


def anr_saved_from_json(v):
    """Re-validated originals; a pings value of ours is not the user's and a
    malformed signature is ignored."""
    if not isinstance(v, dict):
        return None
    sig = v.get("sig") if valid_signature(v.get("sig")) else None
    dialog = v.get("dialog") if isinstance(v.get("dialog"), bool) else None
    pings = v.get("pings") if _valid_pings(v.get("pings")) else None
    if dialog is None and pings is None:
        return None
    return {"sig": sig, "dialog": dialog, "pings": pings}


def dialog_lua(on):
    return "hl.config({ misc = { enable_anr_dialog = %s } })" % ("true" if on else "false")


def pings_lua(n):
    return "hl.config({ misc = { anr_missed_pings = %d } })" % min(max(n, 1), PINGS_SUPPRESSED)


class LiveAnr:
    def get_bool(self, opt):
        return hypr_get_option_bool(opt)

    def get_int(self, opt):
        return hypr_get_option_int(opt)

    def eval(self, lua):
        return hypr_eval(lua)

    def load(self):
        return anr_saved_from_json(read_json(runtime(), ANR_STATE))

    def save(self, saved):
        d = runtime()
        return bool(d) and d.write_atomic(ANR_STATE, json.dumps(saved, separators=(",", ":")).encode())

    def clear(self):
        d = runtime()
        if d:
            d.remove(ANR_STATE)

    def sig(self):
        return instance_signature()

    def lock(self):
        return state_lock()


class _NoLock:
    def __enter__(self):
        return self

    def __exit__(self, *_):
        return False


class AnrGuard:
    def __init__(self, backend):
        self.b = backend
        # Last VERIFIED state of the live option (not "anr.json exists").
        self._suppressed = False

    def _lock(self):
        """The backend's lock context; entering it raises LockUnavailable
        when it cannot be taken (the transition is then aborted)."""
        lk = getattr(self.b, "lock", None)
        return (lk() if lk else None) or _NoLock()

    def _sig(self):
        f = getattr(self.b, "sig", None)
        return f() if f else None

    def suppressed(self):
        return self._suppressed

    def has_saved(self):
        return self._load_current() is not None

    def _load_current(self):
        """anr.json for THIS compositor instance; a previous session's is
        stale and discarded, never restored."""
        s = self.b.load()
        if s is None:
            return None
        old, cur = s.get("sig"), self._sig()
        if old is not None and cur is not None and old != cur:
            self.b.clear()
            return None
        return s

    def is_live_suppressed(self, saved):
        if saved.get("dialog") is not None:
            on = self.b.get_bool(OPT_DIALOG)
            return None if on is None else not on
        if saved.get("pings") is not None:
            n = self.b.get_int(OPT_PINGS)
            return None if n is None else n >= PINGS_SUPPRESSED
        return None

    def resync(self):
        s = self._load_current()
        if s is None:
            self._suppressed = False
            return
        off = self.is_live_suppressed(s)
        if off is not None:
            self._suppressed = off

    def suppress(self):
        try:
            with self._lock():
                return self._suppress_locked()
        except LockUnavailable:
            return False

    def _suppress_locked(self):
        saved = self._load_current()
        if saved is not None:
            if self.is_live_suppressed(saved) is True:
                self._suppressed = True
                return True
        else:
            pings = self.b.get_int(OPT_PINGS)
            saved = {"sig": self._sig(), "dialog": self.b.get_bool(OPT_DIALOG),
                     "pings": pings if _valid_pings(pings) else None}
            if saved["dialog"] is None and saved["pings"] is None:
                self._suppressed = False
                return False
            if not self.b.save(saved):
                self._suppressed = False
                return False        # never change what we could not record
        if saved["dialog"] is not None:
            ok = self.b.eval(dialog_lua(False))
        elif saved["pings"] is not None:
            ok = self.b.eval(pings_lua(PINGS_SUPPRESSED))
        else:
            ok = False
        # Only an affirmative live read counts: an "ok" that did not
        # take (a racing reload) or no answer afterwards is not success.
        self._suppressed = bool(ok) and self.is_live_suppressed(saved) is True
        return self._suppressed

    def restore(self):
        try:
            with self._lock():
                return self._restore_locked()
        except LockUnavailable:
            return False

    def restore_if(self, idle):
        """Restore only when idle() (checked under the state lock) says
        nothing is frozen any more."""
        try:
            with self._lock():
                if not idle():
                    return False
                return self._restore_locked()
        except LockUnavailable:
            return False

    def tolerate_if(self, min_pings, idle):
        """Raise anr_missed_pings to min_pings in calm state (saving the
        user's true originals in anr.json first so shutdown/mode switches
        restore them). Checks idle() under lock before re-enabling dialog."""
        try:
            with self._lock():
                if not idle():
                    return False
                saved = self._load_current()
                if saved is not None:
                    if saved.get("dialog") is False or saved.get("pings") is None or saved["pings"] >= min_pings:
                        return self._restore_locked()
                else:
                    dialog = self.b.get_bool(OPT_DIALOG)
                    pings = self.b.get_int(OPT_PINGS)
                    pings = pings if _valid_pings(pings) else None
                    if dialog is False or pings is None or pings >= min_pings:
                        self._suppressed = False
                        return True
                    saved = {"sig": self._sig(), "dialog": dialog, "pings": pings}
                    if not self.b.save(saved):
                        return False
                live_d = self.b.get_bool(OPT_DIALOG)
                live_p = self.b.get_int(OPT_PINGS)
                if live_d == saved.get("dialog") and live_p == min_pings:
                    self._suppressed = False
                    return True
                ok = True
                if live_p != min_pings:
                    ok = bool(self.b.eval(pings_lua(min_pings)))
                if ok and saved.get("dialog") is not None and live_d != saved["dialog"]:
                    ok = bool(self.b.eval(dialog_lua(saved["dialog"])))
                verified = (ok and self.b.get_int(OPT_PINGS) == min_pings
                            and (saved.get("dialog") is None or self.b.get_bool(OPT_DIALOG) == saved["dialog"]))
                if verified:
                    self._suppressed = False
                return verified
        except LockUnavailable:
            return False

    def _restore_locked(self):
        saved = self._load_current()
        if saved is None:
            self._suppressed = False
            return True
        ok = True
        if saved["dialog"] is not None:
            ok = bool(self.b.eval(dialog_lua(saved["dialog"])))
        if ok and saved.get("pings") is not None:
            if saved["dialog"] is None or self.b.get_int(OPT_PINGS) != saved["pings"]:
                ok = bool(self.b.eval(pings_lua(saved["pings"])))
        verified = (bool(ok)
                    and (saved["dialog"] is None or self.b.get_bool(OPT_DIALOG) == saved["dialog"])
                    and (saved.get("pings") is None or self.b.get_int(OPT_PINGS) == saved["pings"]))
        if verified:
            self.b.clear()
            self._suppressed = False
        return verified


IDLE_TOLERANT_PINGS = 6


def anr_idle_pings(mode, total_mb):
    return IDLE_TOLERANT_PINGS if (mode == "auto" and total_mb > 0 and total_mb <= 20480) else None


def anr_want_suppress(mode, policy_want):
    return mode == "off" or bool(policy_want)


def anr_suppress_once():
    return AnrGuard(LiveAnr()).suppress()


def anr_restore_if_unwatched():
    """Restore now when no watch daemon (holder of watch.lock) will do it
    later and nothing is left frozen (re-checked under the state lock)."""
    d = runtime()
    try:
        lock = d.try_lock("watch.lock") if d else None
    except OSError:
        lock = None
    if lock is None:
        return
    try:
        AnrGuard(LiveAnr()).restore_if(nothing_frozen)
    finally:
        os.close(lock)


def anr_busy(level, crit, frozen_any):
    return level != "calm" or bool(crit) or bool(frozen_any)


class AnrPolicy:
    """Busy now, or busy within the last ANR_GRACE seconds."""
    def __init__(self):
        self.last_busy = None

    def want(self, busy, now):
        if busy:
            self.last_busy = now
            return True
        return self.last_busy is not None and now - self.last_busy < ANR_GRACE


DIALOG_COMM = "hyprland-dialog"
DIALOG_RSS_KILL_KB = 128 * 1024
DIALOG_TERM_GRACE = 2.0


def select_dialogs(rows, uid):
    """Our own hyprland-dialog processes among (pid, start, comm, uid, rss_kb)
    rows, as (pid, start, rss_kb)."""
    return [(p, s, r) for p, s, c, u, r in rows if p > 1 and s and c == DIALOG_COMM and u == uid]


class DialogReaper:
    def __init__(self):
        self.termed = {}

    def plan(self, dialogs, now):
        """(dialog, signal) to send now: TERM first, KILL once TERM was
        ignored for DIALOG_TERM_GRACE or at once over the RSS limit."""
        keys = {(p, s) for p, s, _ in dialogs}
        self.termed = {k: t for k, t in self.termed.items() if k in keys}
        out = []
        for d in dialogs:
            key = (d[0], d[1])
            if d[2] > DIALOG_RSS_KILL_KB:
                out.append((d, signal.SIGKILL))
            elif key not in self.termed:
                self.termed[key] = now
                out.append((d, signal.SIGTERM))
            elif now - self.termed[key] >= DIALOG_TERM_GRACE:
                out.append((d, signal.SIGKILL))
        return out

    def sweep(self):
        """Only positively identified ANR dialogs of this compositor session
        are candidates: a permission prompt or any other hyprland-dialog is
        left alone whatever its size."""
        rows = []
        for p in user_comms().get(DIALOG_COMM, []):
            if not is_anr_dialog(p):
                continue
            st_ = start_time(p)
            if st_ is not None:
                rows.append((p, st_, DIALOG_COMM, UID, rss_kb(p)))
        n = 0
        for d, sig in self.plan(select_dialogs(rows, UID), time.monotonic()):
            if signal_dialog(d, sig):
                n += 1
                sys.stderr.write("watch: dismissed hyprland-dialog %d (%d MB) with %s\n"
                                 % (d[0], d[2] // 1024, "SIGKILL" if sig == signal.SIGKILL else "SIGTERM"))
        return n


def parse_cmdline(raw):
    """argv as the kernel stores it (NUL-separated)."""
    v = [a.decode("utf-8", "replace") for a in (raw or b"").split(b"\0")]
    if v and v[-1] == "":
        v.pop()
    return v


ANR_TITLE = "Application Not Responding"


def _flag_values(args, flag):
    """All values for `flag` in `--flag value` or `--flag=value` form; None on
    a dangling trailing flag (ambiguous)."""
    prefix = flag + "="
    out, i = [], 0
    while i < len(args):
        a = args[i]
        if a == flag:
            if i + 1 >= len(args):
                return None
            out.append(args[i + 1])
            i += 2
        elif a.startswith(prefix):
            out.append(a[len(prefix):])
            i += 1
        else:
            i += 1
    return out


def is_anr_dialog_cmdline(args):
    """Hyprland's ANR dialog exactly as the compositor launches it: EVERY
    supplied title (--title or --apptitle) EXACTLY "Application Not
    Responding", EVERY --text containing "is not responding." and EVERY
    --buttons equal to Wait + Terminate (no conflicting duplicate flags)."""
    t1 = _flag_values(args, "--title")
    t2 = _flag_values(args, "--apptitle")
    texts = _flag_values(args, "--text")
    btns = _flag_values(args, "--buttons")
    if t1 is None or t2 is None or texts is None or btns is None:
        return False
    titles = t1 + t2
    return (bool(titles) and all(t == ANR_TITLE for t in titles)
            and bool(texts) and all("is not responding." in t for t in texts) and len(set(texts)) == 1
            and bool(btns) and all(sorted(b.split(";")) == ["Terminate", "Wait"] for b in btns))


def environ_has_sig(environ, sig):
    want = ("HYPRLAND_INSTANCE_SIGNATURE=%s" % sig).encode()
    return any(kv == want for kv in (environ or b"").split(b"\0"))


def dialog_session_ok(environ, cur_sig):
    """The session proof: the dialog's environment (None: unreadable) carries
    the signature of the compositor we talk to (None: none live). A parent
    named Hyprland proves nothing (two compositors of one user would
    collide) and an unreadable environment is never enough."""
    return environ is not None and valid_signature(cur_sig) and environ_has_sig(environ, cur_sig)


def dialog_in_session(pid):
    """Spawned by the compositor we talk to (its signature in the dialog's
    environment)."""
    return dialog_session_ok(read_kernel("/proc/%d/environ" % pid, CAP_CMDLINE), instance_signature())


def is_anr_dialog(pid):
    """A hyprland-dialog of ours that is positively this session's ANR dialog."""
    if read_trim("/proc/%d/comm" % pid) != DIALOG_COMM or not owned_by_us(pid):
        return False
    raw = read_kernel_exact("/proc/%d/cmdline" % pid, CAP_CMDLINE)
    return raw is not None and is_anr_dialog_cmdline(parse_cmdline(raw)) and dialog_in_session(pid)


def signal_dialog(d, sig):
    """Pin, then re-verify start time, comm, owner, the ANR command line and
    the session on the pinned process before signalling."""
    fd = pin(d[0])
    if not fd:
        return False
    try:
        if start_time(d[0]) != d[1] or not is_anr_dialog(d[0]):
            return False
        return fd.signal(sig)
    finally:
        fd.close()


# ---------- memory governor ----------
# Same policy as bin/task-manager-rs/src/governor.rs (kept in step with it):
# squeeze windowless batch work early with memory.high so the desktop stays
# fluid, hand cold pages of long-idle windowed apps to zram in small
# memory.reclaim chunks, never touch the session, the focused app or
# anything we froze. Every limit is recorded in governor.json with the value
# it replaced and restored when pressure clears, at start, on
# `governor-release` and when the shell goes away. One difference: while
# memory is calm and nothing is limited it does not walk the cgroup tree at
# all, only notes which app has the focus.

MIB = 1024 * 1024
SELF_PSI_HOLD = 25.0
SELF_PSI_NO_RECLAIM = 10.0
SELF_PSI_NO_RECLAIM_ELEVATED = 3.0
RECLAIM_CHUNK_CALM = 32 * MIB
RECLAIM_CHUNK_ELEVATED = 64 * MIB
RECLAIM_CHUNK_CRITICAL = 128 * MIB
BUDGET_CALM_FILECACHE = 128 * MIB
# File refault rate (MiB/s of evicted cache read back) that turns the calm
# guard on and off, per governorProfile.
REFAULT_ON_AUTO = 4.0
REFAULT_OFF_AUTO = 1.0
REFAULT_ON_PROACTIVE = 2.0
REFAULT_OFF_PROACTIVE = 0.5
REFAULT_SMOOTHING = 0.4
# CPU pressure (`some avg10`) that opens the CPU QoS gate without memory
# pressure, per governorProfile.
CPU_BUSY_ON_AUTO = 20.0
CPU_BUSY_OFF_AUTO = 10.0
CPU_BUSY_ON_PROACTIVE = 10.0
CPU_BUSY_OFF_PROACTIVE = 5.0
# Ticks without any QoS target before a cpu controller we enabled is released.
QOS_IDLE_TICKS = 15
CPU_WEIGHT_FOREGROUND = 300
CPU_WEIGHT_FOREGROUND_BOOST = 500
CPU_WEIGHT_NAPPED = 20
CPU_WEIGHT_BATCH_ELEVATED = 25
CPU_WEIGHT_BATCH_CRITICAL = 10
# v0.6 Performance Lab constants (100% rootless, runtime-only).
IOPRIO_WHO_PROCESS = 1
IOPRIO_CLASS_IDLE = 3 << 13
IO_HAMMER_MB_S = 4.0
IO_PSI_THRESHOLD = 2.0
IOPRIO_MAX_PIDS_PER_SCOPE = 32
IOPRIO_MAX_SAVED = 1024
VALID_IO_PRIO_CLASSES = ("no-change", "promote-to-rt", "restrict-to-be", "idle", "none-to-rt")
FRAME_GUARD_SCANOUT_OPT = "render:direct_scanout"
FRAME_GUARD_LOAD_OPTS = ("decoration:blur:enabled", "decoration:shadow:enabled")
FRAME_GUARD_ALLOWED_OPTS = (FRAME_GUARD_SCANOUT_OPT,) + FRAME_GUARD_LOAD_OPTS
FRAME_GUARD_IO_PSI_THRESHOLD = 5.0
FRAME_GUARD_CALM_RESTORE_S = 10.0
FOCUS_BOOST_CALM_RESTORE_S = 15.0
POWER_RECHECK_S = 30.0
# v0.7 Performance Lab: adaptive cgroup v2 `io.max` write caps on the root
# disk (`none`, `kyber`, and `mq-deadline` do not isolate buffered writeback
# via idle I/O priority; only `bfq` does).
IO_MAX_WBPS = 32 * MIB
IO_MAX_WBPS_MB = IO_MAX_WBPS // MIB
IO_MAX_TRIGGER_PSI = 5.0        # victim io psi some avg10 that marks contention
IO_MAX_SEVERE_PSI = 15.0        # caps even on bfq
IO_MAX_RELEASE_PSI = 2.0        # below this for IO_MAX_CALM_TICKS ticks: lift every cap
IO_MAX_CALM_TICKS = 2
IO_MAX_PROBE_TICKS = 15         # ticks held below severe before a probe lift
IO_MAX_PROBE_COOLDOWN_TICKS = 6 # cooldown ticks (~12s > avg10 10s window) after probe lift
IO_WRITE_HOT_TICKS = 2          # ticks writing >= IO_HAMMER_MB_S before a scope can be capped
ROOT_BLOCK_MAX_DEPTH = 4        # dm-crypt / LVM slave levels walked down to the disk
# v0.7 Frame-Guard: sustained GPU / CPU saturation triggers.
FRAME_GUARD_GPU_BUSY_PCT = 80.0
FRAME_GUARD_GPU_TICKS = 2
FRAME_GUARD_CPU_PCT = 85.0
FRAME_GUARD_CPU_TICKS = 3
VALID_POWER_PROFILES = ("power-saver", "balanced", "performance")
PEAK_WINDOW = 120.0
SWEEP_CHUNK = 256 * MIB
SWEEP_DEADLINE = 1.5
# Proactive reclaim compresses cold heaps and leaves file cache alone
# (anonymous only); the critical paths take whatever the kernel gives.
SWAPPINESS_ELEVATED = SWAPPINESS_ANON_ONLY
SWAPPINESS_CRITICAL = 200
GENERIC_COMMS = {"bash", "sh", "dash", "zsh", "fish", "env", "nice", "timeout", "make",
                 "python", "python3", "node", "bun", "deno", "perl", "ruby", "java", "uwsm"}
PROTECT_COMMS = {"Hyprland", "quickshell", "qs", "pipewire", "pipewire-pulse", "wireplumber",
                 "hyprlock", "hypridle", "uwsm", "dbus-broker", "dbus-daemon",
                 "task-manager", "hyprland-dialog", "omarchy-ambient", "hyprpaper",
                 "swww-daemon", "waybar", "walker"}
# Compilers, linkers, bundlers and coding agents: a windowless leaf running
# one is batch work even when it shares a name with some window.
BUILD_COMMS = {"rustc", "cargo", "cc1", "cc1plus", "clang", "clang++", "ld", "lld", "mold",
               "cmake", "ninja", "javac", "gradle", "tsc", "esbuild", "webpack", "vite",
               "claude", "codex", "gemini"}


class MemProfile:
    """Thresholds and budgets scaled to the machine's RAM (the same table as
    governor.rs MemProfile::for_total_mb)."""
    FIELDS = ("default_max_ram_pct", "elevated_enter", "elevated_exit", "critical_enter",
              "critical_exit", "min_leaf_mb", "floor_mb", "idle_elevated_s", "idle_critical_s",
              "budget_elevated_mb", "budget_critical_mb", "idle_cap_pct_elevated",
              "idle_cap_pct_critical", "freeze_floor_mb")
    TIERS = (
        (8192, (91, 20.0, 26.0, 11.0, 15.0, 96, 128, 90, 25, 128, 256, 40, 75, 32), max, 384),
        (20480, (90, 25.0, 30.0, 14.0, 18.0, 128, 192, 60, 20, 384, 768, 50, 80, 48), max, 1024),
        (40960, (92, 20.0, 25.0, 11.0, 15.0, 256, 256, 90, 30, 512, 1024, 45, 75, 64), max, 2048),
        (None, (94, 15.0, 20.0, 8.0, 11.0, 384, 256, 120, 45, 768, 1536, 40, 70, 96), min, 12288),
    )
    _current = None

    def __init__(self, total_mb):
        self.total_mb = total_mb
        for limit, values, pick, sweep in self.TIERS:
            if limit is None or total_mb <= limit:
                break
        for k, v in zip(self.FIELDS, values):
            setattr(self, k, v)
        self.sweep_budget_mb = pick(sweep, total_mb // 4)

    @classmethod
    def for_total_mb(cls, total_mb):
        return cls(total_mb)

    @classmethod
    def current(cls):
        if cls._current is None:
            cls._current = cls(mem_info()[0])
        return cls._current

    def min_leaf_bytes(self):
        return self.min_leaf_mb * MIB

    def floor_bytes(self):
        return self.floor_mb * MIB

    def freeze_floor_bytes(self):
        return self.freeze_floor_mb * MIB

    def sweep_budget_bytes(self):
        return self.sweep_budget_mb * MIB

    def budget(self, level):
        return {"calm": 0, "elevated": self.budget_elevated_mb * MIB,
                "critical": self.budget_critical_mb * MIB}[level]

    def idle_cap(self, cur, level):
        pct = self.idle_cap_pct_critical if level == "critical" else self.idle_cap_pct_elevated
        lo = self.min_leaf_bytes()
        hi = max(self.sweep_budget_bytes(), lo)
        return min(max(cur // 100 * pct, lo), hi)

    def tuned(self, profile, swappiness, free_swap_mb):
        """Adapt this RAM profile for governorProfile + kernel swappiness/swap."""
        p = MemProfile(self.total_mb)
        if profile == "proactive":
            p.elevated_enter = min(p.elevated_enter + 8.0, 38.0)
            p.elevated_exit = min(p.elevated_exit + 8.0, 44.0)
            p.idle_elevated_s = max(p.idle_elevated_s // 2, 15)
            p.idle_critical_s = max(p.idle_critical_s // 2, 10)
            p.budget_elevated_mb = p.budget_elevated_mb * 3 // 2
            p.budget_critical_mb = p.budget_critical_mb * 3 // 2
        elif profile == "conservative":
            p.elevated_enter = max(p.elevated_enter - 6.0, p.critical_enter + 3.0)
            p.elevated_exit = max(p.elevated_exit - 6.0, p.elevated_enter + 4.0)
            p.idle_elevated_s = min(p.idle_elevated_s * 2, 240)
            p.idle_critical_s = min(p.idle_critical_s * 2, 90)
            p.budget_elevated_mb = max(p.budget_elevated_mb // 2, 128)
            p.budget_critical_mb = max(p.budget_critical_mb // 2, 256)
        else:
            if 8192 < p.total_mb <= 20480 and swappiness is not None and 0 <= swappiness <= 10 and free_swap_mb >= 1024:
                p.elevated_enter = min(p.elevated_enter + 4.0, 36.0)
                p.elevated_exit = min(p.elevated_exit + 4.0, 42.0)
                p.idle_elevated_s = max(p.idle_elevated_s * 2 // 3, 20)
        return p

    def summary(self):
        return ("profile: %d MB RAM, watchdog default %d%% used, elevated <%g%% (exit %g%%), "
                "critical <%g%% (exit %g%%), leaf>=%d MB, floor %d MB, idle %ds/%ds, budget %d/%d MB, "
                "idle cap %d%%/%d%%, freeze floor %d MB, sweep %d MB"
                % (self.total_mb, self.default_max_ram_pct, self.elevated_enter, self.elevated_exit,
                   self.critical_enter, self.critical_exit, self.min_leaf_mb, self.floor_mb,
                   self.idle_elevated_s, self.idle_critical_s, self.budget_elevated_mb,
                   self.budget_critical_mb, self.idle_cap_pct_elevated, self.idle_cap_pct_critical,
                   self.freeze_floor_mb, self.sweep_budget_mb))


def gov_level(p, avail_pct, psi_some, prev):
    """Pressure level with hysteresis on the profile's thresholds; stalls
    count only within 8 points of the elevated threshold."""
    if avail_pct < (p.critical_exit if prev == "critical" else p.critical_enter):
        return "critical"
    if prev == "calm":
        elevated = avail_pct < p.elevated_enter or (avail_pct < p.elevated_enter + 8.0 and psi_some >= 20.0)
    else:
        elevated = avail_pct < p.elevated_exit or (avail_pct < p.elevated_exit + 8.0 and psi_some >= 10.0)
    return "elevated" if elevated else "calm"


def _worker_unit(unit):
    return "-acp-" in unit or "-agent" in unit or "worker" in unit


def gov_classify(path, comms, focus_pid, win_pid, win_comm):
    """focus_pid: the leaf holds the focused window's pid; win_pid: some
    window's pid; win_comm: it shares a non-generic comm with a window
    elsewhere (a browser's renderers)."""
    unit = path.rsplit("/", 1)[-1]
    if ("/session.slice/" in path or path.endswith("/init.scope")
            or "omarchy-task-manager" in path
            or (unit.startswith("omarchy-ambient-web-") and unit.endswith(".scope"))
            or any(c in PROTECT_COMMS for c in comms)):
        return "protected"
    if focus_pid:
        return "foreground"
    if win_pid:
        return "interactive"
    if unit.endswith(".service"):
        if win_comm and "browser-prewarm" in unit:
            return "helper"
        return "service"
    if not win_comm or _worker_unit(unit) or any(c in BUILD_COMMS for c in comms):
        return "batch"
    return "helper"


def _rp(swappiness, min_idle_s, gentle, per_idle_cap, prio):
    return {"swappiness": swappiness, "min_idle_s": min_idle_s, "gentle": gentle,
            "per_idle_cap": per_idle_cap, "prio": prio}


def gov_policy(cls, level, app_focused, p):
    """(squeeze, reclaim policy or None) for a leaf of `cls` at `level`."""
    if level == "calm" or cls in ("protected", "foreground"):
        return False, None
    crit = level == "critical"
    swp = SWAPPINESS_CRITICAL if crit else SWAPPINESS_ELEVATED
    if cls == "batch":
        return True, _rp(SWAPPINESS_ELEVATED, 0, False, False, 0)
    if cls == "service":
        if app_focused:
            return False, (_rp(swp, 0, True, True, 1) if crit else None)
        return crit, _rp(SWAPPINESS_ELEVATED, 0 if crit else p.idle_elevated_s // 2, True, True, 1)
    if cls == "helper":
        if app_focused:
            return False, (_rp(swp, 0, True, True, 0) if crit else None)
        return False, _rp(swp, 0 if crit else p.idle_elevated_s // 2, False, True, 0)
    # interactive
    return False, _rp(swp, p.idle_critical_s if crit else p.idle_elevated_s, False, True, 2)


BROWSER_ELECTRON_COMMS = {
    "chrome", "chromium", "brave", "vivaldi-bin", "vivaldi", "msedge",
    "firefox", "firefox-bin", "zen-bin", "zen", "librewolf", "opera",
    "thorium", "helium", "web content", "isolated web co", "webextensions",
    "electron", "discord", "vesktop", "slack", "signal-desktop",
    "code", "cursor", "windsurf", "obsidian", "spotify", "t3code",
    "element-desktop", "notion", "teams", "claude-desktop",
}
TIMERSLACK_ELEVATED_NS = 50_000_000
TIMERSLACK_NAPPED_NS = 100_000_000
RECLAIM_ALLOWANCE_MIN = 8 * MIB
RECLAIM_ALLOWANCE_STEP = 16 * MIB
INCOMPRESSIBLE_COOLDOWN = 300.0
REFAULT_BACKOFF_COOLDOWN = 20.0
EVENT_RING_MAX = 12


def parse_memory_stat(text):
    s = {
        "anon": 0, "inactive_anon": 0, "active_anon": 0,
        "file": 0, "inactive_file": 0,
        "refault_anon": 0, "restore_anon": 0,
        "pgscan_proactive": 0, "pgsteal_proactive": 0,
    }
    for line in (text or "").splitlines():
        k, sep, v = line.partition(" ")
        if not sep:
            continue
        try:
            n = int(v.strip())
        except ValueError:
            continue
        if k in ("anon", "inactive_anon", "active_anon", "file", "inactive_file",
                 "pgscan_proactive", "pgsteal_proactive"):
            s[k] = n
        elif k == "workingset_refault_anon":
            s["refault_anon"] = n
        elif k == "workingset_restore_anon":
            s["restore_anon"] = n
    return s


def read_scope_stat(rel):
    return parse_memory_stat(read_trim(CGROOT + rel + "/memory.stat") or "")


def is_browser_or_electron(comms, unit):
    ul = (unit or "").lower()
    if any(tok in ul for tok in ("browser-prewarm", "chrome", "chromium", "firefox",
                                 "electron", "discord", "slack", "obsidian", "t3code",
                                 "signal", "spotify")):
        return True
    for c in comms:
        cl = c.lower()
        if cl in BROWSER_ELECTRON_COMMS or c.startswith(("Chrome_", "Web Content", "Isolated Web")):
            return True
    return False


def leaf_rule(comms, rules):
    if not rules:
        return None
    found = None
    for c in comms:
        r = rules.get(c)
        if r == "pin":
            return "pin"
        if r == "eager":
            found = "eager"
    return found


def gov_policy_v2(cls, level, app_focused, app_visible, browser_electron, rule, inactive_anon, p):
    if rule == "pin" or cls == "protected" or level == "calm":
        return False, None
    crit = level == "critical"
    eager = rule == "eager"
    swp = SWAPPINESS_CRITICAL if crit else SWAPPINESS_ELEVATED
    focused_cold_min = 256 * MIB if p.total_mb <= 8192 else 384 * MIB
    if cls == "foreground":
        if browser_electron and inactive_anon >= focused_cold_min:
            return False, _rp(SWAPPINESS_ELEVATED, 0, True, True, 1)
        return False, None
    if cls == "batch":
        return True, _rp(SWAPPINESS_ELEVATED, 0, False, False, 0)
    if cls == "service":
        if app_focused:
            return False, (_rp(swp, 0, True, True, 1) if crit else None)
        idle = 0 if crit else (min(p.idle_elevated_s // 4, 15) if eager else p.idle_elevated_s // 2)
        return crit, _rp(SWAPPINESS_ELEVATED, idle, True, True, 1)
    if cls == "helper":
        if app_focused:
            if crit or (browser_electron and inactive_anon >= focused_cold_min):
                return False, _rp(SWAPPINESS_ELEVATED, 0, True, True, 1)
            return False, None
        if app_visible and not crit and not eager:
            return False, None
        if crit:
            return False, _rp(swp, 0, app_visible and not eager, True, 0)
        if eager:
            idle = min(p.idle_elevated_s // 4, 15)
        elif browser_electron:
            idle = min(p.idle_elevated_s // 3, 20)
        else:
            idle = p.idle_elevated_s // 2
        return False, _rp(swp, idle, app_visible, True, 0)
    # interactive
    if app_focused:
        return False, None
    if app_visible and not crit and not eager:
        return False, None
    if crit:
        idle = min(p.idle_critical_s // 2, 10) if browser_electron else p.idle_critical_s
    elif browser_electron:
        idle = min(p.idle_elevated_s // 2, 30)
    else:
        idle = p.idle_elevated_s
    if eager:
        idle = 0 if crit else min(idle // 2, 15)
    return False, _rp(swp, idle, app_visible and not eager, True, 2)


def gov_next_high_v2(cur, high, level, squeeze, self_psi, peak, stat, p):
    act = gov_next_high(cur, high, level, squeeze, self_psi, peak, p)
    if not squeeze or self_psi >= SELF_PSI_HOLD or act[0] != "set":
        return act
    if stat["anon"] == 0 and stat["file"] == 0:
        return act
    cold = (stat["inactive_anon"] // 2) + stat["inactive_file"]
    ws_floor = max(0, cur - cold)
    clamped = max(act[1], ws_floor)
    if high is not None and clamped >= high:
        return ("keep",)
    if high is None and clamped >= cur:
        return ("keep",)
    return ("set", clamped)


class ScopeLoopState:
    __slots__ = ("prev_refault_anon", "prev_restore_anon", "prev_pgscan", "prev_pgsteal",
                 "last_sample", "refault_ewma_fast", "refault_ewma_slow", "allowance_bytes",
                 "backoff_until", "incomp_until", "working_set_bytes")

    def __init__(self):
        self.prev_refault_anon = 0
        self.prev_restore_anon = 0
        self.prev_pgscan = 0
        self.prev_pgsteal = 0
        self.last_sample = None
        self.refault_ewma_fast = 0.0
        self.refault_ewma_slow = 0.0
        self.allowance_bytes = RECLAIM_CHUNK_ELEVATED
        self.backoff_until = 0.0
        self.incomp_until = 0.0
        self.working_set_bytes = 0

    def observe(self, stat, now):
        if self.last_sample is not None:
            dt = max(now - self.last_sample, 0.25)
            d_ref = max(0, stat["refault_anon"] - self.prev_refault_anon)
            d_res = max(0, stat["restore_anon"] - self.prev_restore_anon)
            rate = (d_ref + d_res) / dt
            self.refault_ewma_fast = self.refault_ewma_fast * 0.6 + rate * 0.4
            self.refault_ewma_slow = self.refault_ewma_slow * 0.94 + rate * 0.06
            if self.refault_ewma_fast >= 4.0 or d_ref > 64 or d_res > 64:
                self.allowance_bytes = max(self.allowance_bytes // 2, RECLAIM_ALLOWANCE_MIN)
                self.backoff_until = now + REFAULT_BACKOFF_COOLDOWN
        self.prev_refault_anon = stat["refault_anon"]
        self.prev_restore_anon = stat["restore_anon"]
        self.prev_pgscan = stat["pgscan_proactive"]
        self.prev_pgsteal = stat["pgsteal_proactive"]
        self.last_sample = now

    def on_reclaim_result(self, before_stat, after_stat, z_before, z_after, swapped, now):
        d_scan = max(0, after_stat["pgscan_proactive"] - before_stat["pgscan_proactive"])
        d_steal = max(0, after_stat["pgsteal_proactive"] - before_stat["pgsteal_proactive"])
        d_ref = max(0, after_stat["refault_anon"] - before_stat["refault_anon"])
        eff = (d_steal / d_scan) if d_scan >= 64 else 1.0
        if d_ref > 32 or eff < 0.20 or swapped == 0:
            self.allowance_bytes = max(self.allowance_bytes // 2, RECLAIM_ALLOWANCE_MIN)
            if d_ref > 32:
                self.backoff_until = now + REFAULT_BACKOFF_COOLDOWN
        elif eff >= 0.25 and self.refault_ewma_fast < 1.0:
            self.allowance_bytes = min(self.allowance_bytes + RECLAIM_ALLOWANCE_STEP, RECLAIM_CHUNK_CRITICAL)
        if z_before and z_after:
            d_orig = max(0, z_after[0] - z_before[0])
            d_used = max(0, z_after[1] - z_before[1])
            if d_orig >= 8 * MIB and d_used > 0 and (d_orig / d_used) < 1.15:
                self.incomp_until = now + INCOMPRESSIBLE_COOLDOWN
                self.allowance_bytes = RECLAIM_ALLOWANCE_MIN

    def bound_chunk(self, base_chunk, stat, lvl, focused_browser, budget_left):
        if base_chunk <= 0 or budget_left <= 0:
            return 0
        if focused_browser and (self.refault_ewma_fast >= 0.5 or self.refault_ewma_slow >= 1.0):
            return 0
        if stat["anon"] == 0 and stat["inactive_anon"] == 0:
            return min(base_chunk, self.allowance_bytes, budget_left)
        gamma = 0.35 if focused_browser else (0.80 if lvl == "critical" else 0.50)
        cold_cap = int(stat["inactive_anon"] * gamma)
        if cold_cap < 4 * MIB:
            return 0
        ws_cap = (1 << 62) if (lvl == "critical" or self.working_set_bytes == 0) else max(0, stat["anon"] - self.working_set_bytes)
        return min(base_chunk, self.allowance_bytes, cold_cap, ws_cap, budget_left)


class HoltTracker:
    def __init__(self):
        self.level_mb = 0.0
        self.trend_mb_s = 0.0
        self.samples = 0
        self.last_sample = None
        self.prev_psi_us = None
        self.inst_psi_some_pct = 0.0
        self.ring = []
        self.total_mb = 0

    def sample(self, now, total_mb, avail_mb, psi_some_us, psi_full_us):
        self.total_mb = total_mb
        x = float(avail_mb)
        if self.last_sample is not None:
            dt = now - self.last_sample
            if dt >= 0.1:
                prev_l = self.level_mb
                if self.samples <= 1:
                    self.level_mb = x
                    self.trend_mb_s = (x - prev_l) / dt
                else:
                    new_l = 0.5 * x + 0.5 * (prev_l + self.trend_mb_s * dt)
                    slope = (new_l - prev_l) / dt
                    self.trend_mb_s = 0.35 * slope + 0.65 * self.trend_mb_s
                    self.level_mb = new_l
                self.samples += 1
                if self.prev_psi_us is not None:
                    ds = max(0, psi_some_us - self.prev_psi_us[0])
                    df = max(0, psi_full_us - self.prev_psi_us[1])
                    self.inst_psi_some_pct = min(max(ds / (dt * 1e6) * 100.0, 0.0), 100.0)
                    self.ring.append((now, ds, df))
        else:
            self.level_mb = x
            self.trend_mb_s = 0.0
            self.samples = 1
        self.last_sample = now
        self.prev_psi_us = (psi_some_us, psi_full_us)
        cutoff = now - 300.0
        while self.ring and self.ring[0][0] < cutoff:
            self.ring.pop(0)

    def tte_critical_s(self, p):
        if self.total_mb <= 0 or self.trend_mb_s >= -32.0:
            return None
        crit_mb = self.total_mb * (p.critical_enter / 100.0)
        if self.level_mb <= crit_mb:
            return 0.0
        return (self.level_mb - crit_mb) / (-self.trend_mb_s)

    def predictive_level(self, p):
        if self.trend_mb_s > -256.0:
            return None
        tte = self.tte_critical_s(p)
        if tte is None:
            return None
        if tte < 2.0:
            return "critical"
        if tte < 4.0:
            return "elevated"
        return None

    def stall_ms_5m(self):
        s_us = sum(x[1] for x in self.ring)
        f_us = sum(x[2] for x in self.ring)
        return s_us // 1000, f_us // 1000


def push_gov_event(ring, kind, app, mb, reason):
    ts = int(time.time())
    if kind in ("compress", "filecache") and ring:
        last = ring[-1]
        if last["kind"] == kind and last["app"] == app and (ts - last["ts"]) <= 60:
            last["mb"] += int(mb)
            last["ts"] = ts
            if reason:
                last["reason"] = cap_str(reason)
            return
    ring.append({"ts": ts, "kind": cap_str(kind), "app": cap_str(app),
                 "mb": int(mb), "reason": cap_str(reason)})
    if len(ring) > EVENT_RING_MAX:
        del ring[:-EVENT_RING_MAX]


def sweep_eligible(cls, aggressive):
    if cls in ("protected", "foreground"):
        return False
    return aggressive if cls == "helper" else True


def gov_next_high(cur, high, level, squeeze, self_psi, peak, p):
    """("keep",) | ("set", bytes) | ("release",). high None = unlimited."""
    if not squeeze:
        if high is None:
            return ("keep",)
        nxt = high + max(high // 4, 64 * MIB)
        return ("release",) if nxt >= cur + 512 * MIB else ("set", nxt)
    if high is None and cur < p.min_leaf_bytes():
        return ("keep",)
    if self_psi >= SELF_PSI_HOLD:
        return ("set", high + high // 16) if high is not None else ("keep",)
    if high is not None and cur < high // 10 * 9:
        return ("keep",)
    factor = 0.92 if level == "critical" else 0.97
    base = high if high is not None else cur
    target = max(int(base * factor), max(p.floor_bytes(), max(peak, cur) // 2))
    if high is not None and target >= high:
        return ("keep",)
    if high is None and target >= cur:
        return ("keep",)
    return ("set", target)


def gov_reclaim_chunk(cur, self_psi, budget_left, level, gentle, p):
    psi_cap = SELF_PSI_NO_RECLAIM if level == "critical" else SELF_PSI_NO_RECLAIM_ELEVATED
    if cur < p.min_leaf_bytes() or self_psi >= psi_cap:
        return 0
    if level == "critical":
        mx = RECLAIM_CHUNK_CRITICAL
    elif level == "elevated":
        mx = RECLAIM_CHUNK_CALM if p.total_mb <= 8192 else RECLAIM_CHUNK_ELEVATED
    else:
        mx = RECLAIM_CHUNK_CALM
    if gentle:
        mx //= 2
    return min(cur // 20, mx, budget_left)


# ---------- refault guard and CPU QoS (App Nap) ----------

def refault_thresholds(mode):
    """(on, off) file-refault thresholds in MiB/s for this governorProfile;
    None when the calm guard never runs (conservative, off)."""
    if mode == "proactive":
        return REFAULT_ON_PROACTIVE, REFAULT_OFF_PROACTIVE
    if mode == "auto":
        return REFAULT_ON_AUTO, REFAULT_OFF_AUTO
    return None


def refault_rate_mb_s(prev_pages, cur_pages, dt_s, page_bytes):
    """File refault rate in MiB/s between two readings of
    `workingset_refault_file`; 0 when the counter went backwards or no time
    passed."""
    if dt_s <= 0 or cur_pages < prev_pages:
        return 0.0
    return (cur_pages - prev_pages) * page_bytes / MIB / dt_s


def refault_smooth(prev, sample):
    return prev + (sample - prev) * REFAULT_SMOOTHING


def refault_guard(prev, rate_mb_s, mode, swappiness, free_swap_mb):
    """Calm-mode guard: True while the kernel keeps re-reading file cache it
    just evicted and there is room in swap/zram to compress cold heaps into
    instead. Low vm.swappiness is what makes the kernel drop cache first, so
    the guard only runs under it. Hysteresis on the profile's thresholds."""
    th = refault_thresholds(mode)
    if th is None:
        return False
    if free_swap_mb < 1024 or swappiness is None or not 0 <= swappiness <= 10:
        return False
    return rate_mb_s >= (th[1] if prev else th[0])


def calm_filecache_reclaim(cls, app_focused, p):
    if app_focused:
        return None
    if cls == "batch":
        return _rp(SWAPPINESS_ELEVATED, 30, True, True, 0)
    if cls == "helper":
        return _rp(SWAPPINESS_ELEVATED, p.idle_elevated_s, True, True, 1)
    if cls in ("interactive", "service"):
        return _rp(SWAPPINESS_ELEVATED, p.idle_elevated_s * 2, True, True, 2)
    return None


def session_uclamp_min_from_ecore(ecore_pct):
    """Minimum `sched_util_min` percentage for session.slice threads on
    heterogeneous P+E CPUs. Sitting just above efficiency-core capacity steers
    Linux EAS to place Hyprland / Quickshell on performance cores without pinning."""
    if ecore_pct is None:
        return None
    return max(35, min(75, int(ecore_pct) + 5))


def session_uclamp_min_units(ecore_pct):
    pct = session_uclamp_min_from_ecore(ecore_pct)
    if pct is None:
        return None
    return min(1024, (pct * 1024 + 50) // 100)


def _sched_attr_syscalls():
    import platform
    m = platform.machine()
    if m == "aarch64":
        return 274, 275
    if m == "x86_64":
        return 314, 315
    return None, None


import ctypes

try:
    _LIBC = ctypes.CDLL(None)
except OSError:
    _LIBC = None


class _SchedAttr(ctypes.Structure):
    _fields_ = [
        ("size", ctypes.c_uint32),
        ("sched_policy", ctypes.c_uint32),
        ("sched_flags", ctypes.c_uint64),
        ("sched_nice", ctypes.c_int32),
        ("sched_priority", ctypes.c_uint32),
        ("sched_runtime", ctypes.c_uint64),
        ("sched_deadline", ctypes.c_uint64),
        ("sched_period", ctypes.c_uint64),
        ("sched_util_min", ctypes.c_uint32),
        ("sched_util_max", ctypes.c_uint32),
    ]


def _get_task_uclamp_min(tid):
    _, nr_get = _sched_attr_syscalls()
    if nr_get is None or _LIBC is None:
        return None
    attr = _SchedAttr()
    rc = _LIBC.syscall(nr_get, ctypes.c_int(tid), ctypes.byref(attr), ctypes.c_uint(ctypes.sizeof(attr)), ctypes.c_uint(0))
    return int(attr.sched_util_min) if rc == 0 else None


def _set_task_uclamp_min(tid, util_min):
    nr_set, _ = _sched_attr_syscalls()
    if nr_set is None or _LIBC is None:
        return False
    attr = _SchedAttr()
    attr.size = ctypes.sizeof(attr)
    attr.sched_flags = 0x08 | 0x10 | 0x20  # KEEP_POLICY | KEEP_PARAMS | UTIL_CLAMP_MIN
    attr.sched_util_min = max(0, min(1024, int(util_min)))
    rc = _LIBC.syscall(nr_set, ctypes.c_int(tid), ctypes.byref(attr), ctypes.c_uint(0))
    return rc == 0


def _parse_stat_starttime(stat):
    rp = stat.rfind(")")
    if rp < 0:
        return None
    parts = stat[rp + 1:].split()
    if len(parts) <= 19:
        return None
    try:
        return int(parts[19])
    except ValueError:
        return None


def _thread_start_time(pid, tid):
    s = read_trim("/proc/%d/task/%d/stat" % (pid, tid))
    return _parse_stat_starttime(s) if s else None


def _parse_tid_key(k):
    if not isinstance(k, str):
        return None
    parts = k.split(":")
    if len(parts) != 3 or not all(p.isdigit() for p in parts):
        return None
    pid, tid, start = int(parts[0]), int(parts[1]), int(parts[2])
    if pid <= 0 or tid <= 0:
        return None
    return pid, tid, start


def _session_slice_threads():
    root = CGROOT + user_root() + "/session.slice"
    stack = [(root, 0)]
    pids, visited = [], 0
    while stack and visited < 256:
        d, depth = stack.pop()
        visited += 1
        try:
            with open(os.path.join(d, "cgroup.procs")) as f:
                for line in f:
                    line = line.strip()
                    if line.isdigit():
                        pids.append(int(line))
        except OSError:
            pass
        if depth < 3:
            try:
                for ent in os.scandir(d):
                    if ent.is_dir(follow_symlinks=False):
                        stack.append((ent.path, depth + 1))
            except OSError:
                pass
    threads = []
    for pid in pids:
        if len(threads) >= 2048:
            break
        try:
            for ent in os.scandir("/proc/%d/task" % pid):
                if len(threads) >= 2048:
                    break
                if ent.name.isdigit():
                    tid = int(ent.name)
                    st = _thread_start_time(pid, tid)
                    if st is not None:
                        threads.append((pid, tid, st))
        except OSError:
            pass
    return threads


def _load_saved_session_tids(v):
    out = {}
    obj = v.get("saved_session_uclamp_tids")
    if not isinstance(obj, dict):
        return out
    for k, entry in list(obj.items())[:2048]:
        if _parse_tid_key(k) is None or not isinstance(entry, dict):
            continue
        w = entry.get("wrote")
        if not isinstance(w, int) or isinstance(w, bool) or not (0 < w <= 1024):
            continue
        o = entry.get("orig", 0)
        if not isinstance(o, int) or isinstance(o, bool) or not (0 <= o <= 1024):
            o = 0
        out[k] = (o, w)
    return out


def _release_session_tids_with(saved, start_of, get_fn, set_fn):
    """Restore ONLY the exact `(pid, tid, starttime)` thread identities recorded
    in `saved` whose current clamp still matches what we wrote. Pre-existing
    threads with matching clamps we never wrote, and recycled TIDs, are never
    touched. Entries whose restoration fails are returned in `rem` for retry."""
    n = 0
    rem = {}
    for k, (orig, wrote) in saved.items():
        parsed = _parse_tid_key(k)
        if parsed is None:
            continue
        pid, tid, start = parsed
        if start_of(pid, tid) != start:
            continue  # thread exited or TID was recycled
        if get_fn(tid) != wrote:
            continue  # changed externally since we wrote it
        if set_fn(tid, orig):
            n += 1
        else:
            rem[k] = (orig, wrote)
    return n, rem


def _release_session_task_uclamp(saved):
    return _release_session_tids_with(
        saved, _thread_start_time, _get_task_uclamp_min, _set_task_uclamp_min
    )


def session_uclamp_target(mode, topo):
    """Resolve session.slice P-core boost from pref (`auto`|`on`|`off`) and
    hybrid CPU topology `(ecore_pct, p_cores)`. Auto skips <= 2 P-core chips
    (e.g. MacBook Neo / A18 Pro 2P+4E) to avoid contention and fanless throttling."""
    if topo is None:
        return None
    ecore_pct, p_cores = topo
    if mode == "off":
        return None
    if mode == "on":
        return session_uclamp_min_units(ecore_pct)
    return session_uclamp_min_units(ecore_pct) if p_cores >= 4 else None


def cpu_topology_from_caps(caps):
    """Return `(ecore_uclamp_pct, p_cores)` from per-CPU `cpu_capacity` readings;
    None when all CPUs are homogeneous."""
    pos = [c for c in caps if c > 0]
    if not pos:
        return None
    lo, hi = min(pos), max(pos)
    if lo >= hi:
        return None
    pct = max(25, min(65, (lo * 100) // hi))
    p_cores = sum(1 for c in pos if c * 100 >= hi * 85)
    return pct, p_cores


def parse_cpulist_count(text):
    n = 0
    for part in (text or "").strip().split(","):
        p = part.strip()
        if not p:
            continue
        if "-" in p:
            a, b = p.split("-", 1)
            if a.strip().isdigit() and b.strip().isdigit():
                lo, hi = int(a.strip()), int(b.strip())
                if hi >= lo:
                    n += hi - lo + 1
        elif p.isdigit():
            n += 1
    return n


def ecore_uclamp_from_caps(caps):
    t = cpu_topology_from_caps(caps)
    return t[0] if t is not None else None


_CPU_TOPO = False  # sentinel: False = uncomputed


def cpu_topology():
    global _CPU_TOPO
    if _CPU_TOPO is not False:
        return _CPU_TOPO
    caps = []
    for cpu in range(256):
        s = read_trim("/sys/devices/system/cpu/cpu%d/cpu_capacity" % cpu)
        if not s:
            if cpu > 0 and not caps:
                break
            continue
        try:
            caps.append(int(s))
        except ValueError:
            pass
    topo = cpu_topology_from_caps(caps)
    if topo is None:
        has_atom = bool(read_trim("/sys/devices/cpu_atom/cpus"))
        core_list = read_trim("/sys/devices/cpu_core/cpus") or ""
        if has_atom and core_list:
            topo = (45, parse_cpulist_count(core_list))
    _CPU_TOPO = topo
    return topo


def ecore_uclamp_pct():
    t = cpu_topology()
    return t[0] if t is not None else None


def cpu_busy_next(prev, cpu_psi_some_, mode):
    """CPU QoS gate without memory pressure: hysteresis on CPU pressure
    (`some avg10`). Conservative and off never open it."""
    if mode == "proactive":
        on, off = CPU_BUSY_ON_PROACTIVE, CPU_BUSY_OFF_PROACTIVE
    elif mode == "auto":
        on, off = CPU_BUSY_ON_AUTO, CPU_BUSY_OFF_AUTO
    else:
        return False
    return cpu_psi_some_ >= (off if prev else on)


def window_shown(ws, pinned, active):
    """A window is on screen when it is pinned or its workspace is the
    active (or open special) workspace of some monitor. `active` holds
    (active workspace id, special workspace id or 0) per monitor."""
    return pinned or any(a == ws or (special != 0 and special == ws) for a, special in active)


def qos_facts(app_focused, app_visible, exempt_from_nap, idle_s):
    """What the desktop says about a leaf, for gov_qos_policy: the leaf or
    its app (same comm) holds the focus; its app has a window on screen;
    terminals and the audio stack are never napped; seconds since it last
    had the focus."""
    return {"app_focused": app_focused, "app_visible": app_visible,
            "exempt_from_nap": exempt_from_nap, "idle_s": idle_s}


QOS_NONE = (None, None)


def gov_qos_policy(cls, level, cpu_busy, f, p, mode, ecore_uclamp, focus_boost=False):
    """CPU QoS for one leaf, in the spirit of macOS App Nap: the target
    (cpu_weight or None, uclamp_max_pct or None).
    - The focused app is boosted (never clamped) while memory is under
      pressure OR the CPUs are contended (`cpu_busy`): a parallel build with
      plenty of free RAM is the common case.
    - Batch work yields CPU in the same two cases. Under CPU contention
      alone it yields by weight only: a weight costs a build nothing while
      nobody else wants the CPU, whereas the clamp would slow it down
      regardless.
    - Interactive/helper apps are napped under memory pressure (or, in
      `proactive`, after a long idle) and only with no window on screen: on
      a tiling desktop an unfocused window is often still in use (a video
      next to the editor), and macOS only naps occluded apps too.
    - Services are never demoted: an input method or a desktop portal is a
      `.service` as well, and nothing tells those from a batch daemon."""
    if mode == "off":
        return QOS_NONE
    pressured = level != "calm"
    if cls == "foreground":
        fg_w = CPU_WEIGHT_FOREGROUND_BOOST if focus_boost else CPU_WEIGHT_FOREGROUND
        return (fg_w, None) if (pressured or cpu_busy) else QOS_NONE
    if cls == "batch":
        if level == "critical":
            return CPU_WEIGHT_BATCH_CRITICAL, ecore_uclamp
        if level == "elevated":
            return CPU_WEIGHT_BATCH_ELEVATED, ecore_uclamp
        return (CPU_WEIGHT_BATCH_ELEVATED, None) if cpu_busy else QOS_NONE
    if cls in ("interactive", "helper"):
        if f["app_focused"] or f["exempt_from_nap"] or f["app_visible"]:
            return QOS_NONE
        if level == "critical":
            min_idle = p.idle_critical_s
        elif level == "elevated":
            min_idle = p.idle_elevated_s
        elif mode == "proactive":
            min_idle = p.idle_elevated_s * 2
        else:
            return QOS_NONE
        return (CPU_WEIGHT_NAPPED, ecore_uclamp) if f["idle_s"] >= min_idle else QOS_NONE
    return QOS_NONE     # service, protected


def _parent_of(rel):
    return rel.rsplit("/", 1)[0] if "/" in rel else ""


def plan_cpu_weights(targets, app_slice):
    """Where each CPU target goes: {cgroup: (weight, uclamp)}. A weight only
    ranks a cgroup among its siblings, so a leaf nested in a slice (Omarchy
    puts launcher apps in app-graphical.slice, T3 Code its agents three
    slices deep) must be weighted where its group meets the other apps:
    * a slice whose leaves all want the same target gets it once, at the
      highest such slice below `app_slice`;
    * a boosted leaf (the focused app) also boosts every mixed slice above
      it, so its group outweighs the other top-level apps.

    `targets` holds every live leaf (QOS_NONE = leave alone); leaves outside
    `app_slice` are weighted in place."""
    prefix = app_slice + "/"

    def uniform(node, t):
        under = node + "/"
        return all(x == t for k, x in targets.items() if k.startswith(under))

    plan = {}
    for leaf, t in sorted(targets.items()):
        w = t[0]
        if w is None:
            continue
        if not leaf.startswith(prefix):
            plan[leaf] = t
            continue
        node = leaf
        while True:
            parent = _parent_of(node)
            if parent == app_slice or not parent.startswith(prefix) or not uniform(parent, t):
                break
            node = parent
        plan[node] = t
        if w > 100:
            anc = _parent_of(node)
            while anc != app_slice and anc.startswith(prefix):
                plan.setdefault(anc, t)
                anc = _parent_of(anc)
    return plan


def _valid_uclamp_val(s):
    if s == "max":
        return True
    if not isinstance(s, str) or not s or len(s) > 16:
        return False
    if not all(c.isdigit() or c == "." for c in s):
        return False
    try:
        n = float(s)
    except ValueError:
        return False
    return 0.0 <= n <= 100.0


def _uclamp_eq(live, wrote):
    if not live:
        return False
    if live == wrote:
        return True
    try:
        return abs(float(live) - float(wrote)) <= 0.15
    except ValueError:
        return False


def gov_leaves():
    out = []

    def walk(rel, depth):
        if len(out) >= 4096:
            return
        try:
            it = os.scandir(CGROOT + rel)
        except OSError:
            return
        child = False
        with it:
            for e in it:
                try:
                    isdir = e.is_dir(follow_symlinks=False)
                except OSError:
                    isdir = False
                if isdir and depth < 8:
                    child = True
                    walk(rel + "/" + e.name, depth + 1)
        if not child:
            out.append(rel)

    walk(user_root(), 0)
    return out


def cg_int(rel, name):
    try:
        return int(read_trim("%s%s/%s" % (CGROOT, rel, name)) or "")
    except ValueError:
        return None


def psi_some_avg10(text):
    """`some avg10` of a pressure file (PSI format), or None."""
    for line in (text or "").splitlines():
        if line.startswith("some"):
            for tok in line.split():
                if tok.startswith("avg10="):
                    try:
                        return float(tok[6:])
                    except ValueError:
                        return None
            return None
    return None


def cg_self_psi(rel):
    return psi_some_avg10(read_trim(CGROOT + rel + "/memory.pressure")) or 0.0


def cpu_psi_some():
    """System CPU pressure (0 when PSI is unavailable)."""
    return psi_some_avg10(read_trim("/proc/pressure/cpu")) or 0.0


def io_psi_some():
    """System I/O pressure `some avg10` (0.0 when PSI is unavailable)."""
    return psi_some_avg10(read_trim("/proc/pressure/io")) or 0.0


def io_delegated():
    """True when the cgroup v2 `io` controller is delegated to user@UID.service."""
    return has_controller(user_root(), "cgroup.controllers", "io")


def parse_btrfs_root(mounts_text):
    """True when the root `/` mount in `/proc/mounts` has fstype `btrfs`."""
    found = False
    for line in (mounts_text or "").splitlines():
        parts = line.split()
        if len(parts) >= 3 and parts[1] == "/":
            found = (parts[2] == "btrfs")
    return found


def is_btrfs_root():
    return parse_btrfs_root(read_trim("/proc/self/mounts") or read_trim("/proc/mounts"))


def parse_io_stat(text):
    """Sum of `rbytes` + `wbytes` across all devices in cgroup v2 `io.stat`, or None."""
    if not text:
        return None
    total = 0
    found = False
    for line in text.splitlines():
        for tok in line.split():
            if tok.startswith("rbytes=") or tok.startswith("wbytes="):
                v = tok.split("=", 1)[1]
                if v.isascii() and v.isdigit():
                    total += int(v)
                    found = True
    return total if found else None


def parse_proc_io(text):
    """Sum of `read_bytes` + `write_bytes` from `/proc/<pid>/io`, or None."""
    if not text:
        return None
    total = 0
    found = False
    for line in text.splitlines():
        if line.startswith("read_bytes:") or line.startswith("write_bytes:"):
            parts = line.split(":", 1)[1].split()
            if parts and parts[0].isascii() and parts[0].isdigit():
                total += int(parts[0])
                found = True
    return total if found else None


def parse_io_stat_wbytes(text):
    """Sum of `wbytes` across all devices in cgroup v2 `io.stat`, or None."""
    if not text:
        return None
    total = 0
    found = False
    for line in text.splitlines():
        for tok in line.split():
            if tok.startswith("wbytes="):
                v = tok[7:]
                if v.isascii() and v.isdigit():
                    total += int(v)
                    found = True
    return total if found else None


def parse_proc_io_wbytes(text):
    """`write_bytes` from `/proc/<pid>/io`, or None."""
    for line in (text or "").splitlines():
        if line.startswith("write_bytes:"):
            parts = line.split(":", 1)[1].split()
            if parts and parts[0].isascii() and parts[0].isdigit():
                return int(parts[0])
    return None


def scope_io_rw_bytes(rel, pids):
    """(total disk bytes, written bytes) of a scope: `io.stat` rbytes+wbytes /
    wbytes, else `/proc/<pid>/io` across up to 32 own-UID PIDs; None for
    whatever is unreadable."""
    raw = read_trim(CGROOT + rel + "/io.stat")
    if raw is not None:
        if not raw:
            return 0, 0
        val = parse_io_stat(raw)
        if val is not None:
            return val, parse_io_stat_wbytes(raw) or 0
    total = wtotal = 0
    found = False
    checked = 0
    for p in pids:
        if checked >= IOPRIO_MAX_PIDS_PER_SCOPE:
            break
        if not owned_by_us(p):
            continue
        checked += 1
        text = read_trim("/proc/%d/io" % p, CAP_STATUS)
        b = parse_proc_io(text)
        if b is not None:
            total += b
            wtotal += parse_proc_io_wbytes(text) or 0
            found = True
    return (total, wtotal) if found else (None, None)


def scope_io_bytes(rel, pids):
    """Total disk bytes (`io.stat` rbytes+wbytes, else `/proc/<pid>/io` delta
    across up to 32 own-UID PIDs), or None when unreadable."""
    return scope_io_rw_bytes(rel, pids)[0]


def io_rate_mb_s(prev_bytes, cur_bytes, dt_s):
    if dt_s <= 0 or cur_bytes < prev_bytes:
        return 0.0
    return (cur_bytes - prev_bytes) / MIB / dt_s


def io_qos_should_idle(cls, level, app_focused, app_visible, exempt, io_mb_s, io_psi_some10):
    """Return Explain reason string if an idle/background scope should be put
    in idle I/O priority, else None."""
    if app_focused or exempt or cls in ("foreground", "protected"):
        return None
    if cls != "batch" and app_visible:
        return None
    if io_mb_s >= IO_HAMMER_MB_S:
        return "%.1f MB/s" % io_mb_s
    if io_psi_some10 >= IO_PSI_THRESHOLD and cls in ("batch", "interactive", "helper"):
        return "io psi %.1f%%" % io_psi_some10
    if level != "calm" and cls in ("batch", "interactive", "helper"):
        return level
    return None


def _ioprio_syscalls():
    import platform
    m = platform.machine()
    if m == "x86_64":
        return 251, 252
    if m == "aarch64":
        return 30, 31
    return None, None


def ioprio_get(pid):
    _, nr_get = _ioprio_syscalls()
    if nr_get is None or _LIBC is None or not isinstance(pid, int) or pid <= 0:
        return None
    rc = _LIBC.syscall(nr_get, ctypes.c_int(IOPRIO_WHO_PROCESS), ctypes.c_int(pid))
    return int(rc) if rc >= 0 else None


def ioprio_set(pid, val):
    nr_set, _ = _ioprio_syscalls()
    if nr_set is None or _LIBC is None or not isinstance(pid, int) or pid <= 0:
        return False
    rc = _LIBC.syscall(nr_set, ctypes.c_int(IOPRIO_WHO_PROCESS), ctypes.c_int(pid), ctypes.c_int(int(val)))
    return rc == 0


def _parse_pid_start_key(k):
    if not isinstance(k, str):
        return None
    parts = k.split(":")
    if len(parts) != 2 or not all(p.isascii() and p.isdigit() for p in parts):
        return None
    pid, start = int(parts[0]), int(parts[1])
    if pid <= 0 or start < 0:
        return None
    return pid, start


def _load_saved_io_prio(v):
    out_m = {}
    obj = v.get("saved_io_prio")
    if not isinstance(obj, dict):
        return out_m
    for rel, rec in list(obj.items())[:1024]:
        if not cg_path_ok(rel) or not isinstance(rec, dict):
            continue
        orig = rec.get("orig")
        wrote = rec.get("wrote")
        if orig not in VALID_IO_PRIO_CLASSES or wrote not in VALID_IO_PRIO_CLASSES:
            continue
        out_m[rel] = (orig, wrote)
    return out_m


def _load_saved_ioprio_pids(v):
    out_m = {}
    obj = v.get("saved_ioprio_pids")
    if not isinstance(obj, dict):
        return out_m
    for k, entry in list(obj.items())[:1024]:
        if _parse_pid_start_key(k) is None or not isinstance(entry, dict):
            continue
        w = entry.get("wrote")
        o = entry.get("orig", 0)
        if not (isinstance(w, int) and not isinstance(w, bool) and 0 <= w <= 65535):
            continue
        if not (isinstance(o, int) and not isinstance(o, bool) and 0 <= o <= 65535):
            o = 0
        out_m[k] = (o, w)
    return out_m


def _release_ioprio_pids_with(saved, start_of, get_fn, set_fn):
    n = 0
    rem = {}
    for k, (orig, wrote) in saved.items():
        parsed = _parse_pid_start_key(k)
        if parsed is None:
            continue
        pid, start = parsed
        if start_of(pid) != start:
            continue
        if get_fn(pid) != wrote:
            continue
        if set_fn(pid, orig):
            n += 1
        else:
            rem[k] = (orig, wrote)
    return n, rem


def _release_ioprio_pids(saved):
    return _release_ioprio_pids_with(saved, start_time, ioprio_get, ioprio_set)


def _load_saved_hypr_opts(v):
    out_m = {}
    obj = v.get("saved_hypr_opts")
    if not isinstance(obj, dict):
        return out_m
    for opt, rec in list(obj.items())[:32]:
        if opt not in FRAME_GUARD_ALLOWED_OPTS:
            continue
        if isinstance(rec, dict):
            orig = rec.get("orig")
            wrote = rec.get("wrote")
            if isinstance(orig, str) and safe_command(orig) and isinstance(wrote, str) and safe_command(wrote):
                out_m[opt] = (orig, wrote)
        elif isinstance(rec, int) and not isinstance(rec, bool):
            # Cross-engine compatibility with Rust's compact `{opt: orig_int}` format.
            wrote = "1" if opt == FRAME_GUARD_SCANOUT_OPT else "0"
            out_m[opt] = (str(rec), wrote)
    return out_m


def _release_hypr_opts_with(saved, get_fn, set_fn):
    n = 0
    rem = {}
    for opt, (orig, wrote) in saved.items():
        if opt not in FRAME_GUARD_ALLOWED_OPTS:
            continue
        live = get_fn(opt)
        if live is None:
            rem[opt] = (orig, wrote)
            continue
        if live != wrote:
            continue
        if set_fn(opt, orig):
            n += 1
        else:
            rem[opt] = (orig, wrote)
    return n, rem


def _release_hypr_opts(saved):
    return _release_hypr_opts_with(saved, hypr_get_option_str, hypr_keyword)


def is_ac_power_from(entries):
    """On AC power: a system (non-`Device`) Mains/USB supply is online, or the
    machine has no system Battery at all (a desktop). Accepts `(kind, online)`
    or `(kind, scope, online)` tuples for parity with Rust `on_ac_from`."""
    norm = []
    for e in entries:
        if len(e) == 3:
            norm.append(e)
        else:
            norm.append((e[0], None, e[1]))
    system = [e for e in norm if e[1] != "Device"]
    for kind, _, online in system:
        if kind and (kind == "Mains" or kind.startswith("USB")) and online == "1":
            return True
    return not any(kind == "Battery" for kind, _, _ in system)


def is_ac_power(base="/sys/class/power_supply"):
    """Read `/sys/class/power_supply/*` and decide AC state via `is_ac_power_from`."""
    try:
        names = os.listdir(base)
    except OSError:
        return True
    entries = []
    for name in names[:32]:
        if name in ("", ".", "..") or "/" in name:
            continue
        p = base + "/" + name
        kind = read_trim(p + "/type", 64)
        scope = read_trim(p + "/scope", 64)
        online = read_trim(p + "/online", 16)
        entries.append((kind, scope, online))
    return is_ac_power_from(entries)


def power_profile_get():
    """Current profile from `powerprofilesctl get`, or None."""
    bin_p = _find_bin("powerprofilesctl")
    if not bin_p:
        return None
    raw = _run_cmd_capture([bin_p, "get"], secs=2.0, cap=256)
    if not raw:
        return None
    val = raw.strip()
    return val if val in VALID_POWER_PROFILES else None


def power_profile_set(profile):
    """Set power profile via `powerprofilesctl set <profile>`."""
    if profile not in VALID_POWER_PROFILES:
        return False
    bin_p = _find_bin("powerprofilesctl")
    if not bin_p:
        return False
    return _run_cmd_capture([bin_p, "set", profile], secs=2.0, cap=256) is not None


POWER_ORIG_FILE = "focus-boost-orig"


def _read_persistent_power_orig():
    d = state_dir()
    if not d:
        return None
    val = (d.read_string(POWER_ORIG_FILE) or "").strip()
    return val if val in ("balanced", "power-saver") else None


def _write_persistent_power_orig(orig):
    if orig not in ("balanced", "power-saver"):
        return
    d = state_dir()
    if d:
        d.write_atomic(POWER_ORIG_FILE, orig.encode("ascii"))


def _clear_persistent_power_orig():
    d = state_dir()
    if d:
        d.remove(POWER_ORIG_FILE)


def _load_saved_power_profile(v):
    rec = v.get("saved_power_profile")
    if isinstance(rec, str) and rec in ("balanced", "power-saver"):
        # Cross-engine compatibility with Rust's compact `"balanced"` format.
        return (rec, "performance")
    if isinstance(rec, dict):
        orig = rec.get("orig")
        wrote = rec.get("wrote")
        if orig in ("balanced", "power-saver") and wrote in VALID_POWER_PROFILES:
            return (orig, wrote)
        return None
    if rec is None:
        persisted = _read_persistent_power_orig()
        if persisted:
            return (persisted, "performance")
    return None


def _release_power_profile_with(saved, get_fn, set_fn):
    if saved is None:
        return 0, None
    orig, wrote = saved
    cur = get_fn()
    if cur is None:
        return 0, saved
    if cur != wrote:
        return 0, None
    if set_fn(orig):
        return 1, None
    return 0, saved


def _release_power_profile(saved):
    n, rem = _release_power_profile_with(saved, power_profile_get, power_profile_set)
    if rem is None:
        _clear_persistent_power_orig()
    return n, rem


def parse_refault_file(vmstat):
    """Cumulative `workingset_refault_file` of /proc/vmstat, in pages."""
    for line in (vmstat or "").splitlines():
        if line.startswith("workingset_refault_file "):
            v = line[len("workingset_refault_file "):].strip()
            return int(v) if v.isascii() and v.isdigit() else None
    return None


def refault_file_pages():
    return parse_refault_file(read_trim("/proc/vmstat"))


def page_size():
    try:
        n = os.sysconf("SC_PAGE_SIZE")
    except (ValueError, OSError):
        n = 0
    return n if n > 0 else 4096


def has_controller(rel, name, controller):
    return controller in (read_trim("%s%s/%s" % (CGROOT, rel, name)) or "").split()


def cg_children(rel):
    """Names of the child cgroups of `rel`; None when it cannot be listed."""
    try:
        it = os.scandir(CGROOT + rel)
    except OSError:
        return None
    names = []
    with it:
        for e in it:
            try:
                if e.is_dir(follow_symlinks=False):
                    names.append(e.name)
            except OSError:
                pass
    return names


def sched_ext_active():
    return read_trim("/sys/kernel/sched_ext/state") == "enabled"


def _clean_token(v, cap=64):
    """A short printable identifier (scheduler / scx ops name), else None."""
    if not isinstance(v, str):
        return None
    v = v.strip()
    if not v or len(v) > cap or not all(c.isascii() and (c.isalnum() or c in "-_.+:") for c in v):
        return None
    return v


def read_sched_ext_ops():
    """Name of the live sched_ext BPF scheduler (e.g. `rusty_1.0.4_x86_64`)
    when `/sys/kernel/sched_ext/state` is `enabled`, else None."""
    if read_trim("/sys/kernel/sched_ext/state") != "enabled":
        return None
    return _clean_token(read_trim("/sys/kernel/sched_ext/root/ops"))


def parse_block_scheduler(text):
    """Active `[bracketed]` entry of `queue/scheduler` (`none`, `kyber`,
    `bfq`, `mq-deadline`, ...), or "" when no scheduler is selectable."""
    for tok in (text or "").split():
        if len(tok) > 2 and tok.startswith("[") and tok.endswith("]"):
            return _clean_token(tok[1:-1], 32) or ""
    return ""


def _valid_devnum(v):
    if not isinstance(v, str):
        return False
    parts = v.split(":")
    return (len(parts) == 2 and all(p.isascii() and p.isdigit() and 1 <= len(p) <= 7 for p in parts))


def parse_root_mount(mountinfo_text):
    """(`maj:min`, fstype, source) of the `/` mount in /proc/self/mountinfo
    (the last one wins: it is the visible one), or None."""
    found = None
    for line in (mountinfo_text or "").splitlines():
        left, sep, right = line.partition(" - ")
        if not sep:
            continue
        a = left.split()
        b = right.split()
        if len(a) < 5 or len(b) < 2 or a[4] != "/":
            continue
        found = (a[2], b[0], b[1].replace("\\040", " "))
    return found


def resolve_root_block_io(mountinfo_text, read, listdir, stat_rdev, sys_root="/sys"):
    """(`maj:min` of the physical whole disk behind `/`, its active I/O
    scheduler). Partitions go up to their disk (`<dev>/../dev`); device-mapper
    nodes (dm-crypt, LVM) go down through `slaves/` up to ROOT_BLOCK_MAX_DEPTH
    levels. Btrfs / anonymous `0:N` mounts resolve through the mount source.
    `read(path)` -> str|None, `listdir(path)` -> list|None, `stat_rdev(path)`
    -> `maj:min`|None. (None, "") when nothing resolves."""
    m = parse_root_mount(mountinfo_text)
    if m is None:
        return None, ""
    devnum, _fstype, source = m
    if not _valid_devnum(devnum) or devnum.startswith("0:"):
        devnum = stat_rdev(source) if source.startswith("/dev/") else None
        if not _valid_devnum(devnum) or devnum.startswith("0:"):
            return None, ""
    blk = sys_root + "/dev/block/"
    for _ in range(ROOT_BLOCK_MAX_DEPTH + 1):
        base = blk + devnum
        if read(base + "/partition") is not None:
            parent = (read(base + "/../dev") or "").strip()
            if not _valid_devnum(parent):
                return None, ""
            devnum = parent
            continue
        slaves = sorted(listdir(base + "/slaves") or [])
        if not slaves:
            return devnum, parse_block_scheduler(read(base + "/queue/scheduler"))
        name = slaves[0]
        if "/" in name or name in (".", ".."):
            return None, ""
        nxt = (read(sys_root + "/class/block/" + name + "/dev") or "").strip()
        if not _valid_devnum(nxt):
            return None, ""
        devnum = nxt
    return None, ""


def _stat_rdev(path):
    try:
        s = os.stat(path)
    except (OSError, ValueError):
        return None
    if not st.S_ISBLK(s.st_mode):
        return None
    return "%d:%d" % (os.major(s.st_rdev), os.minor(s.st_rdev))


def _listdir_opt(path):
    try:
        return os.listdir(path)
    except OSError:
        return None


def read_root_block_io():
    """(`maj:min` of the root filesystem's physical disk or None, active
    `queue/scheduler` entry or "")."""
    raw = read_kernel("/proc/self/mountinfo", 1 << 20)
    try:
        return resolve_root_block_io(raw.decode("utf-8", "replace") if raw else "",
                                     lambda path: read_trim(path), _listdir_opt, _stat_rdev)
    except (OSError, ValueError):
        return None, ""


def parse_io_max_wbps(text, dev):
    """`wbps` limit of `dev` in a cgroup `io.max` (int bytes/s), None when
    unlimited / no line for that device."""
    for line in (text or "").splitlines():
        parts = line.split()
        if not parts or parts[0] != dev:
            continue
        for tok in parts[1:]:
            if tok.startswith("wbps="):
                v = tok[5:]
                return int(v) if v.isascii() and v.isdigit() else None
        return None
    return None


def cg_io_psi(rel):
    """Read `io.pressure` (`some avg10`, %) for a cgroup, or None if unavailable."""
    if not rel or not rel.startswith("/") or ".." in rel or "\x00" in rel:
        return None
    txt = read_trim(CGROOT + rel + "/io.pressure")
    if not txt:
        return None
    for line in txt.splitlines():
        if line.startswith("some "):
            for tok in line.split()[1:]:
                if tok.startswith("avg10="):
                    try:
                        return float(tok[6:])
                    except ValueError:
                        return None
    return None


def victim_io_psi(session_psi, focus_psi, sys_psi):
    """Desktop victim I/O contention (`session.slice` + focused app), excluding
    a solitary background writer's own dirty-page iowait."""
    vals = [x for x in (session_psi, focus_psi) if x is not None]
    return max(vals) if vals else sys_psi


def io_max_want(root_io_sched, io_psi_some10, level, writes_hot):
    """Whether a background writer (already an I/O QoS target) gets the
    `io.max` wbps cap. `none` and `kyber` have no `IOPRIO_CLASS_IDLE` support,
    and `mq-deadline` (Apple Silicon ANS NVMe) does not isolate buffered
    writeback from `kworker` flush threads; only `bfq` enforces idle-class
    write throttling reliably. So on `none`/`kyber`/`mq-deadline` a sustained
    writer is capped once contended (io psi >= 5, or memory pressure with
    io psi >= 2); on `bfq` only in a severe storm (io psi >= 15)."""
    if not writes_hot:
        return False
    if io_psi_some10 >= IO_MAX_SEVERE_PSI:
        return True
    return root_io_sched in ("none", "kyber", "mq-deadline") and (
        io_psi_some10 >= IO_MAX_TRIGGER_PSI
        or (level in ("elevated", "critical") and io_psi_some10 >= IO_MAX_RELEASE_PSI))


def io_max_reason(root_io_sched, io_psi_some10):
    """Explain reason of a cap, e.g. `none io psi 17%`."""
    return ("%s io psi %.0f%%" % (root_io_sched or "", io_psi_some10)).strip()


def io_max_should_cap(cls, level, app_focused, shell, io_psi_some10, writes_hot, root_io_sched):
    """Explain reason when a background disk writer gets a `wbps` cap in
    `io.max`, else None (never the focused app, the compositor / shell, or a
    protected / foreground leaf)."""
    if app_focused or shell or cls in ("foreground", "protected"):
        return None
    if not io_max_want(root_io_sched, io_psi_some10, level, writes_hot):
        return None
    return io_max_reason(root_io_sched, io_psi_some10)


def _load_saved_io_max(v):
    """{scope cgroup: `maj:min`} of the `io.max` wbps caps we wrote."""
    out_m = {}
    obj = v.get("saved_io_max")
    if not isinstance(obj, dict):
        return out_m
    for rel, dev in list(obj.items())[:1024]:
        if cg_path_ok(rel) and _valid_devnum(dev):
            out_m[rel] = dev
    return out_m


def _release_io_max_one(rel, dev):
    """Lift our cap on `rel`: True when ownership is over (restored, or the
    limit is no longer ours / the scope is gone), False to retry later."""
    live = read_trim(CGROOT + rel + "/io.max")
    if live is None or parse_io_max_wbps(live, dev) != IO_MAX_WBPS:
        return True
    return cg_write(rel, "io.max", "%s wbps=max" % dev)


def gov_gpu_busy_pct(drm="/sys/class/drm", read=None, listdir=None):
    """Busiest GPU's instant utilisation (amdgpu `gpu_busy_percent`, Apple
    AGX `agx_stats` util), or None when no GPU reports one."""
    read = read or (lambda path: read_trim(path))
    names = (listdir or _listdir_opt)(drm)
    if not names:
        return None
    cards = sorted(c for c in names if c.startswith("card") and c[4:].isdigit())
    best = None
    for card in cards[:16]:
        dev = drm + "/" + card + "/device/"
        v = _opt_float(read(dev + "gpu_busy_percent") or "")
        if v is None:
            t = read(dev + "agx_stats")
            if t:
                v = parse_agx_stats(t)["util_max"]
        if v is not None and v == v:
            v = max(0.0, min(100.0, float(v)))
            best = v if best is None else max(best, v)
    return best


def frame_guard_trigger(level, io_psi_some10, cpu_busy, cpu_psi, gpu_pct, gpu_ticks, cpu_pct, cpu_ticks):
    """Frame-Guard load reason (str) or None: memory pressure, I/O storm,
    sustained GPU (>= 80% for 2 ticks) or CPU (>= 85% for 3 ticks) saturation,
    or CPU pressure (the CPU QoS gate)."""
    if level in ("elevated", "critical"):
        return level
    if io_psi_some10 >= FRAME_GUARD_IO_PSI_THRESHOLD:
        return "io psi %.0f%%" % io_psi_some10
    if gpu_ticks >= FRAME_GUARD_GPU_TICKS and gpu_pct is not None:
        return "gpu %.0f%%" % gpu_pct
    if cpu_ticks >= FRAME_GUARD_CPU_TICKS and cpu_pct is not None:
        return "cpu %.0f%%" % cpu_pct
    if cpu_busy:
        return "cpu pressure %.0f%%" % cpu_psi
    return None


def frame_guard_calm(level, io_psi_some10, cpu_busy, gpu_ticks, cpu_ticks):
    """Calm enough to count towards the 10 s restore: no load at all, I/O
    pressure under IO_MAX_RELEASE_PSI and neither the GPU nor the CPU over
    its line right now (in between, the restore timer starts over)."""
    return (not cpu_busy and level == "calm" and io_psi_some10 < IO_MAX_RELEASE_PSI
            and gpu_ticks == 0 and cpu_ticks == 0)


def _is_audio_thread_comm(name):
    low = (name or "").lower()
    return any(p in low for p in (
        "audio", "webrtc", "media", "pipewire", "pw-",
        "pulse", "alsa", "jack", "voice", "cubeb", "alsoft",
    ))


def _read_timerslack_ns(pid, tid):
    # Linux procfs exposes timerslack_ns on `/proc/<tid>/timerslack_ns`
    # (tgid_base_stuff), not under `/proc/<pid>/task/<tid>/timerslack_ns`.
    s = read_trim("/proc/%d/timerslack_ns" % tid)
    return int(s) if s and s.isdigit() else None


def _write_timerslack_ns(pid, tid, ns):
    try:
        write_kernel_io("/proc/%d/timerslack_ns" % tid, str(ns))
        return True
    except OSError:
        return False


def _load_saved_timerslack_tids(v):
    out_m = {}
    obj = v.get("saved_timerslack_tids")
    if not isinstance(obj, dict):
        return out_m
    for k, entry in list(obj.items())[:1024]:
        if _parse_tid_key(k) is None or not isinstance(entry, dict):
            continue
        w = entry.get("wrote")
        o = entry.get("orig", 50_000)
        if not (isinstance(w, int) and not isinstance(w, bool) and 1_000_000 <= w <= 1_000_000_000):
            continue
        if not (isinstance(o, int) and not isinstance(o, bool) and 0 < o <= 1_000_000_000):
            o = 50_000
        out_m[k] = (o, w)
    return out_m


def _release_timerslack_tids_with(saved, start_of, get_fn, set_fn):
    n = 0
    rem = {}
    for k, (orig, wrote) in saved.items():
        parsed = _parse_tid_key(k)
        if parsed is None:
            continue
        pid, tid, start = parsed
        if start_of(pid, tid) != start:
            continue
        if get_fn(pid, tid) != wrote:
            continue
        if set_fn(pid, tid, orig):
            n += 1
        else:
            rem[k] = (orig, wrote)
    return n, rem


def _release_timerslack_tids(saved):
    return _release_timerslack_tids_with(saved, _thread_start_time, _read_timerslack_ns, _write_timerslack_ns)


def children_cpu_default(rel):
    """True when no child of `rel` carries a CPU setting (weight, quota,
    clamp, idle) other than the defaults: switching the controller off would
    drop it."""
    names = cg_children(rel)
    if names is None:
        return False
    for name in names:
        child = rel + "/" + name
        w = cg_int(child, "cpu.weight")
        ci = cg_int(child, "cpu.idle")
        u = read_trim(CGROOT + child + "/cpu.uclamp.max")
        m = read_trim(CGROOT + child + "/cpu.max")
        if ((w is not None and w != 100) or (ci is not None and ci != 0)
                or (u and u != "max") or (m is not None and not m.startswith("max"))):
            return False
    return True


def cg_frozen(rel):
    ev = read_trim(CGROOT + rel + "/cgroup.events") or ""
    return "frozen 1" in ev.splitlines() or read_trim(CGROOT + rel + "/cgroup.freeze") == "1"


def gov_label(rel, pids):
    return comm(max(pids, key=rss_kb)) if pids else unit_of(rel)


def desktop(focus=None, fcomm=None, have_focus=False):
    """Window pids, their non-generic comms, the ones with a window on
    screen, MRU focusHistoryID ranks, and the focus (queried unless given):
    blind = no compositor answer."""
    mons = monitors()
    wins = clients(mons)
    windowed = {w["_pid"] for w in wins}
    active = [(m["active_ws"], m["special_ws"]) for m in mons]
    visible = {w["_pid"] for w in wins if window_shown(w["ws"], w["pinned"], active)}
    comm_of = {p: comm(p) for p in windowed}
    focus_rank = {}
    focus_rank_comm = {}
    for w in wins:
        p = w["_pid"]
        r = w.get("_fhid", 1 << 60)
        if p not in focus_rank or r < focus_rank[p]:
            focus_rank[p] = r
        c = comm_of.get(p, "")
        if c and c not in GENERIC_COMMS:
            if c not in focus_rank_comm or r < focus_rank_comm[c]:
                focus_rank_comm[c] = r
    if not have_focus:
        fstate = focus_state()
        focus = fstate or None
        fcomm = comm(focus) if focus else None
    else:
        fstate = focus if focus else FOCUS_UNKNOWN
    if fcomm in GENERIC_COMMS:
        fcomm = None
    return {"blind": not mons or not windowed, "windowed": windowed,
            "windowed_comms": set(comm_of.values()) - GENERIC_COMMS,
            "visible": visible,
            "visible_comms": {comm_of[p] for p in visible} - GENERIC_COMMS,
            "focus_rank": focus_rank, "focus_rank_comm": focus_rank_comm,
            "focus": focus, "fcomm": fcomm, "fstate": fstate}


def mru_rank(desk, pids, comms):
    best = 1 << 60
    fr = desk.get("focus_rank", {})
    frc = desk.get("focus_rank_comm", {})
    for p in pids:
        r = fr.get(p)
        if r is not None and r < best:
            best = r
    for c in comms:
        r = frc.get(c)
        if r is not None and r < best:
            best = r
    return best


def app_visible(desk, pids, comms):
    """The leaf, or its app (same comm), has a window on screen."""
    return any(p in desk["visible"] for p in pids) or any(c in desk["visible_comms"] for c in comms)


def leaf_facts(desk, rel, pids, comms):
    """(class, focus pid here, app focused) of a leaf."""
    focus_pid = desk["focus"] in pids
    app_focused = focus_pid or (desk["fcomm"] is not None and desk["fcomm"] in comms)
    win_pid = any(p in desk["windowed"] for p in pids)
    win_comm = any(c in desk["windowed_comms"] for c in comms)
    return gov_classify(rel, comms, focus_pid, win_pid, win_comm), focus_pid, app_focused


def gov_state():
    v = read_json(runtime(), GOV_STATE)
    return v if isinstance(v, dict) else {}


def gov_write_state(v):
    d = runtime()
    return bool(d and d.write_atomic(GOV_STATE, json.dumps(v, separators=(",", ":")).encode()))


def _gov_load_saved_u64(v, key, default_orig):
    saved = v.get(key)
    out = {}
    if isinstance(saved, dict):
        for rel, rec in list(saved.items())[:4096]:
            if not cg_path_ok(rel) or not isinstance(rec, dict):
                continue
            orig = rec.get("orig")
            if not (orig == "max" or (isinstance(orig, str) and orig.isdigit() and len(orig) <= 20)):
                orig = default_orig
            wrote = rec.get("wrote")
            out[rel] = (orig, wrote if isinstance(wrote, int) and not isinstance(wrote, bool) else 0)
    return out


def _gov_load_saved_str(v, key, default_orig="max"):
    saved = v.get(key)
    out = {}
    if isinstance(saved, dict):
        for rel, rec in list(saved.items())[:4096]:
            if not cg_path_ok(rel) or not isinstance(rec, dict):
                continue
            orig = rec.get("orig")
            if not _valid_uclamp_val(orig):
                orig = default_orig
            wrote = rec.get("wrote")
            if not _valid_uclamp_val(wrote):
                continue
            out[rel] = (orig, wrote)
    return out


def _gov_load_saved_ctrl(v):
    """Slices whose cpu controller we switched on."""
    a = v.get("saved_ctrl")
    return {k for k in (a if isinstance(a, list) else [])[:256] if isinstance(k, str) and cg_path_ok(k)}


def _io_ctrl_path_ok(rel):
    """A cgroup whose `cgroup.subtree_control` the io controller propagation
    may write: one of ours, or `user@UID.service` itself (the delegation root)."""
    return isinstance(rel, str) and (rel == user_root() or cg_path_ok(rel))


def io_ctrl_chain(root, scope):
    """Where `+io` has to be switched on for the leaf `scope` to get `io.max` /
    `io.prio.class`: `user@UID.service` down to the scope's parent slice
    (`user@UID.service` -> `app.slice` -> `app-graphical.slice`), top-down.
    Empty for anything not under `app.slice`."""
    app = root + "/app.slice"
    if not isinstance(scope, str) or not scope.startswith(app + "/") or "\0" in scope:
        return []
    if any(c in ("", ".", "..") for c in scope[len(root):].split("/")[1:]):
        return []
    parent = scope.rsplit("/", 1)[0]
    out, cur = [root], root
    for comp in parent[len(root) + 1:].split("/"):
        cur = cur + "/" + comp
        out.append(cur)
    return out


def _load_saved_io_ctrl(v):
    """Cgroups whose io controller we switched on (missing key: none, so older
    governor.json files load unchanged)."""
    a = v.get("saved_io_ctrl")
    return {k for k in (a if isinstance(a, list) else [])[:256] if _io_ctrl_path_ok(k)}


def io_subtree_write(rel, value):
    """Write `+io` / `-io` to `rel`'s `cgroup.subtree_control`: 0 or the errno."""
    if not _io_ctrl_path_ok(rel) or value not in ("+io", "-io"):
        return errno.EINVAL
    try:
        write_kernel_io(CGROOT + rel + "/cgroup.subtree_control", value)
        return 0
    except OSError as e:
        return e.errno or errno.EIO


def _release_io_ctrl(saved):
    """Write `-io` where we wrote `+io`, deepest cgroup first
    (`app-graphical.slice` -> `app.slice` -> `user@UID.service`). EBUSY (a
    child still uses io: someone else's now) and ENOENT (the slice is gone)
    end ownership quietly; any other error keeps it for a retry.
    Returns (switched off, still owned)."""
    n, rem = 0, set()
    for rel in sorted(saved, key=lambda r: (r.count("/"), r), reverse=True):
        if not has_controller(rel, "cgroup.subtree_control", "io"):
            continue                # already off, or gone
        e = io_subtree_write(rel, "-io")
        if e == 0:
            n += 1
            sys.stderr.write("governor: io controller off again in %s\n" % unit_of(rel))
        elif e not in (errno.EBUSY, errno.ENOENT):
            rem.add(rel)
    return n, rem


def gov_load_saved():
    return _gov_load_saved_u64(gov_state(), "saved", "max")


def governor_release():
    """Restore every limit/QoS knob we set that still holds the value we wrote
    (anything else was changed since, by a thaw or the user, and is theirs).
    Any entry whose restoration fails keeps its ownership in governor.json."""
    v = gov_state()
    skip = set(marker_units())
    rem_saved, rem_cpu, rem_cpu_idle, rem_uclamp, rem_uclamp_min, rem_low, rem_ctrl = {}, {}, {}, {}, {}, {}, []
    n = 0
    for rel, (orig, wrote) in _gov_load_saved_u64(v, "saved", "max").items():
        if unit_of(rel) in skip or cg_int(rel, "memory.high") != wrote:
            continue
        if cg_write(rel, "memory.high", orig):
            n += 1
        else:
            rem_saved[rel] = {"orig": orig, "wrote": wrote}
    for rel, (orig, wrote) in _gov_load_saved_u64(v, "saved_cpu", "100").items():
        if cg_int(rel, "cpu.weight") != wrote:
            continue
        if cg_write(rel, "cpu.weight", orig):
            n += 1
        else:
            rem_cpu[rel] = {"orig": orig, "wrote": wrote}
    for rel, (orig, wrote) in _gov_load_saved_u64(v, "saved_cpu_idle", "0").items():
        if cg_int(rel, "cpu.idle") != wrote:
            continue
        if cg_write(rel, "cpu.idle", orig):
            n += 1
        else:
            rem_cpu_idle[rel] = {"orig": orig, "wrote": wrote}
    for rel, (orig, wrote) in _gov_load_saved_str(v, "saved_uclamp").items():
        live = read_trim(CGROOT + rel + "/cpu.uclamp.max")
        if not _uclamp_eq(live, wrote):
            continue
        if cg_write(rel, "cpu.uclamp.max", orig):
            n += 1
        else:
            rem_uclamp[rel] = {"orig": orig, "wrote": wrote}
    for rel, (orig, wrote) in _gov_load_saved_str(v, "saved_uclamp_min", "0.00").items():
        live = read_trim(CGROOT + rel + "/cpu.uclamp.min")
        if not _uclamp_eq(live, wrote):
            continue
        if cg_write(rel, "cpu.uclamp.min", orig):
            n += 1
        else:
            rem_uclamp_min[rel] = {"orig": orig, "wrote": wrote}
    saved_sess_tids = _load_saved_session_tids(v)
    rem_sess_tids = {}
    if saved_sess_tids:
        dn, rem_sess_tids = _release_session_task_uclamp(saved_sess_tids)
        n += dn
    saved_focus_uclamp = _load_saved_session_tids({"saved_session_uclamp_tids": v.get("saved_focus_uclamp_tids")})
    rem_focus_uclamp = {}
    if saved_focus_uclamp:
        dn, rem_focus_uclamp = _release_session_task_uclamp(saved_focus_uclamp)
        n += dn
    # Preserve any Rust-owned EEVDF focus slice map if light engine falls back
    # after a Rust crash so the next Rust start can still restore them cleanly.
    rem_focus_slice = v.get("saved_focus_slice_tids") if isinstance(v.get("saved_focus_slice_tids"), dict) else {}
    saved_slack_tids = _load_saved_timerslack_tids(v)
    rem_slack_tids = {}
    if saved_slack_tids:
        dn, rem_slack_tids = _release_timerslack_tids(saved_slack_tids)
        n += dn
    rem_io_prio = {}
    for rel, (orig, wrote) in _load_saved_io_prio(v).items():
        live = read_trim(CGROOT + rel + "/io.prio.class")
        if live != wrote:
            continue
        if cg_write(rel, "io.prio.class", orig):
            n += 1
        else:
            rem_io_prio[rel] = {"orig": orig, "wrote": wrote}
    saved_ioprio = _load_saved_ioprio_pids(v)
    rem_ioprio = {}
    if saved_ioprio:
        dn, rem_ioprio = _release_ioprio_pids(saved_ioprio)
        n += dn
    rem_io_max = {}
    for rel, dev in _load_saved_io_max(v).items():
        live = read_trim(CGROOT + rel + "/io.max")
        if live is None or parse_io_max_wbps(live, dev) != IO_MAX_WBPS:
            continue        # scope gone, or the limit is no longer ours
        if cg_write(rel, "io.max", "%s wbps=max" % dev):
            n += 1
        else:
            rem_io_max[rel] = dev
    # After io.prio.class / io.max: they live in files the io controller provides.
    dn, rem_io_ctrl = _release_io_ctrl(_load_saved_io_ctrl(v))
    n += dn
    saved_hypr = _load_saved_hypr_opts(v)
    saved_hypr_sig = v.get("saved_hypr_sig")
    cur_hypr_sig = os.environ.get("HYPRLAND_INSTANCE_SIGNATURE")
    rem_hypr = {}
    if saved_hypr and not (cur_hypr_sig and isinstance(saved_hypr_sig, str) and saved_hypr_sig != cur_hypr_sig):
        dn, rem_hypr = _release_hypr_opts(saved_hypr)
        n += dn
    saved_pp = _load_saved_power_profile(v)
    rem_pp = None
    if saved_pp is not None:
        dn, rem_pp = _release_power_profile(saved_pp)
        n += dn
    # memory.low written by an earlier version (the focused-app protection,
    # since removed): still restored so an upgrade leaves nothing behind.
    for rel, (orig, wrote) in _gov_load_saved_u64(v, "saved_low", "0").items():
        if cg_int(rel, "memory.low") != wrote:
            continue
        if cg_write(rel, "memory.low", orig):
            n += 1
        else:
            rem_low[rel] = {"orig": orig, "wrote": wrote}
    # Last: the weights above live in files the controller provides.
    for rel in sorted(_gov_load_saved_ctrl(v)):
        if not has_controller(rel, "cgroup.subtree_control", "cpu") or not children_cpu_default(rel):
            continue
        if cg_write(rel, "cgroup.subtree_control", "-cpu"):
            n += 1
        else:
            rem_ctrl.append(rel)
    out = {"level": "calm", "enabled": True, "saved": rem_saved, "saved_cpu": rem_cpu,
           "saved_cpu_idle": rem_cpu_idle,
           "saved_uclamp": rem_uclamp, "saved_uclamp_min": rem_uclamp_min,
           "saved_session_uclamp_tids": {k: {"orig": o, "wrote": w} for k, (o, w) in rem_sess_tids.items()},
           "saved_focus_uclamp_tids": {k: {"orig": o, "wrote": w} for k, (o, w) in rem_focus_uclamp.items()},
           "saved_focus_slice_tids": rem_focus_slice,
           "saved_timerslack_tids": {k: {"orig": o, "wrote": w} for k, (o, w) in rem_slack_tids.items()},
           "saved_io_prio": rem_io_prio,
           "saved_ioprio_pids": {k: {"orig": o, "wrote": w} for k, (o, w) in rem_ioprio.items()},
           "saved_io_max": rem_io_max,
           "saved_io_ctrl": sorted(rem_io_ctrl),
           "saved_hypr_opts": {k: {"orig": o, "wrote": w} for k, (o, w) in rem_hypr.items()},
           "saved_hypr_sig": (cur_hypr_sig if rem_hypr else None),
           "saved_power_profile": ({"orig": rem_pp[0], "wrote": rem_pp[1]} if rem_pp is not None else None),
           "saved_ctrl": rem_ctrl,
           "limited": [], "napped": [], "events": [],
           "stall_ms_5m": {"some": 0, "full": 0}, "nudge": None,
           "io_qos_count": 0, "io_psi_some10": 0.0,
           "frame_guard_active": False, "focus_boost_active": False,
           "io_delegated": False, "btrfs_root": is_btrfs_root(),
           "root_io_sched": read_root_block_io()[1], "io_max_count": len(rem_io_max),
           "sched_ext_ops": read_sched_ext_ops(), "frame_guard_reason": None,
           "filecache_guard": False, "refault_mb_s": 0.0, "cpu_busy": False,
           "reclaimed_mb": 0}
    if rem_low:
        out["saved_low"] = rem_low
    gov_write_state(out)
    return n


def governor_status():
    """Governor status for `state`, re-validated (only what the UI shows)."""
    v = gov_state()
    if not v:
        return None
    lim = []
    for e in (v.get("limited") if isinstance(v.get("limited"), list) else [])[:64]:
        if isinstance(e, dict):
            lim.append({"unit": cap_str(str(e.get("unit", ""))), "name": cap_str(str(e.get("name", ""))),
                        "cur_mb": _i(e.get("cur_mb")), "high_mb": _i(e.get("high_mb"))})
    nap = []
    for e in (v.get("napped") if isinstance(v.get("napped"), list) else [])[:64]:
        if isinstance(e, dict):
            uc = e.get("uclamp")
            nap.append({"unit": cap_str(str(e.get("unit", ""))), "name": cap_str(str(e.get("name", ""))),
                        "weight": _i(e.get("weight")),
                        "uclamp": uc if isinstance(uc, int) and not isinstance(uc, bool) else None})
    evs = []
    for e in (v.get("events") if isinstance(v.get("events"), list) else [])[:EVENT_RING_MAX]:
        if isinstance(e, dict):
            evs.append({"ts": _i(e.get("ts")), "kind": cap_str(str(e.get("kind", ""))),
                        "app": cap_str(str(e.get("app", ""))), "mb": _i(e.get("mb")),
                        "reason": cap_str(str(e.get("reason", "")))})
    st = v.get("stall_ms_5m") if isinstance(v.get("stall_ms_5m"), dict) else {}
    raw_nudge = v.get("nudge")
    nudge = None
    if isinstance(raw_nudge, dict) and raw_nudge.get("kind") in ("zram_full", "runway"):
        kind = raw_nudge["kind"]
        app = cap_str(str(raw_nudge.get("app", "")))
        nudge = ({"kind": kind, "mb": _i(raw_nudge.get("mb")), "app": app} if kind == "zram_full"
                 else {"kind": kind, "secs": _i(raw_nudge.get("secs")), "app": app})
    level = v.get("level") if v.get("level") in ("calm", "elevated", "critical") else "calm"
    rate = v.get("refault_mb_s")
    if (isinstance(rate, bool) or not isinstance(rate, (int, float)) or rate != rate
            or rate in (float("inf"), float("-inf"))):
        rate = 0.0
    io_psi = v.get("io_psi_some10")
    if (isinstance(io_psi, bool) or not isinstance(io_psi, (int, float)) or io_psi != io_psi
            or io_psi in (float("inf"), float("-inf"))):
        io_psi = 0.0
    return {"level": level, "enabled": v.get("enabled") is not False, "limited": lim, "napped": nap,
            "events": evs,
            "stall_ms_5m": {"some": _i(st.get("some")), "full": _i(st.get("full"))},
            "nudge": nudge,
            "timerslack_count": _i(v.get("timerslack_count")),
            "cpu_idle_count": _i(v.get("cpu_idle_count")),
            "io_qos_count": min(max(_i(v.get("io_qos_count")), 0), 4096),
            "io_psi_some10": round(min(max(float(io_psi), 0.0), 100.0), 2),
            "frame_guard_active": v.get("frame_guard_active") is True,
            "focus_boost_active": v.get("focus_boost_active") is True,
            "io_delegated": v.get("io_delegated") is True,
            "btrfs_root": v.get("btrfs_root") is True,
            "sched_ext": v.get("sched_ext") is True,
            "root_io_sched": _clean_token(v.get("root_io_sched"), 32) or "",
            "io_max_count": min(max(_i(v.get("io_max_count")), 0), 4096),
            "sched_ext_ops": _clean_token(v.get("sched_ext_ops")),
            "frame_guard_reason": (cap_str(v["frame_guard_reason"])[:64]
                                   if isinstance(v.get("frame_guard_reason"), str) and v["frame_guard_reason"]
                                   else None),
            "filecache_guard": v.get("filecache_guard") is True,
            "refault_mb_s": min(max(float(rate), 0.0), 1e6),
            "cpu_busy": v.get("cpu_busy") is True,
            "reclaimed_mb": _i(v.get("reclaimed_mb"))}


class Governor:
    def __init__(self):
        n = governor_release()
        if n:
            sys.stderr.write("governor: restored %d cgroup limit(s) left by a previous run\n" % n)
        rem = gov_state()
        self.profile = MemProfile.current()
        sys.stderr.write("governor: %s\n" % self.profile.summary())
        self.level = "calm"
        self.saved = _gov_load_saved_u64(rem, "saved", "max")
        self.saved_cpu = _gov_load_saved_u64(rem, "saved_cpu", "100")
        self.saved_cpu_idle = _gov_load_saved_u64(rem, "saved_cpu_idle", "0")
        self.saved_uclamp = _gov_load_saved_str(rem, "saved_uclamp")
        self.saved_uclamp_min = _gov_load_saved_str(rem, "saved_uclamp_min", "0.00")
        self.saved_session_tids = _load_saved_session_tids(rem)
        self.saved_timerslack_tids = _load_saved_timerslack_tids(rem)
        self.saved_io_prio = _load_saved_io_prio(rem)
        self.saved_ioprio_pids = _load_saved_ioprio_pids(rem)
        self.saved_io_max = _load_saved_io_max(rem)  # scope -> `maj:min` we capped in io.max
        self.saved_hypr_opts = _load_saved_hypr_opts(rem)
        self.saved_power_profile = _load_saved_power_profile(rem)
        self.saved_ctrl = _gov_load_saved_ctrl(rem)  # slices whose cpu controller we switched on
        self.saved_io_ctrl = _load_saved_io_ctrl(rem)  # cgroups whose io controller we switched on
        self.last_focus = {}        # leaf -> time it (or its app) last held the focus
        self.focus_comm = {}        # comm -> time it last held the focus
        self.idle_reclaimed = {}
        self.recent_peak = {}
        self.scope_loop = {}        # leaf -> ScopeLoopState
        self.io_bytes_prev = {}     # leaf -> (bytes, when, written bytes)
        self.io_whot_ticks = {}     # leaf -> consecutive ticks writing >= IO_HAMMER_MB_S
        self.io_idle_scopes = set(self.saved_io_prio.keys())
        self.io_psi_some10 = 0.0
        self.io_delegated = False
        self.btrfs_root = is_btrfs_root()
        self.frame_guard_active = False
        self.frame_guard_calm_since = None
        self.frame_guard_reason = None
        self.gpu_busy_pct = None    # busiest GPU, sampled only while Frame-Guard is on
        self.gpu_hot_ticks = 0
        self.cpu_pct = None         # system CPU %, from /proc/stat deltas
        self.cpu_hot_ticks = 0
        self.cpu_prev = None
        self.root_blk_dev, self.root_io_sched = read_root_block_io()
        self.io_calm_ticks = 0      # consecutive ticks with victim io psi < IO_MAX_RELEASE_PSI
        self.io_hold_ticks = 0      # consecutive ticks any io.max cap has been held
        self.io_probe_cooldown = 0  # post-probe cooldown ticks before non-severe re-cap
        self.cap_io_psi = 0.0       # desktop victim io psi used for io.max decisions
        self.sched_ext_ops = read_sched_ext_ops()
        self.focus_boost_active = False
        self.focus_boost_calm_since = None
        self.power_checked = None   # last monotonic timestamp of powerprofilesctl get
        self.holt = HoltTracker()
        self.events = []
        self.nudge = None
        self.started = time.monotonic()
        self.reclaimed = 0          # bytes that went to swap/zram through our requests
        self.cpu_busy = False       # CPU QoS gate without memory pressure
        self.refault_prev = None    # (workingset_refault_file pages, when)
        self.refault_rate = 0.0     # smoothed, MiB/s
        self.fc_guard = False       # calm refault guard
        self.qos_idle_ticks = 0     # consecutive ticks without any QoS target
        self.ctrl_failed = set()    # slices whose cpu controller could not be switched on
        self.io_ctrl_failed = set() # cgroups where `+io` was refused (not retried until a release)
        self.session_tid_failed = set()  # session tids where sched_setattr failed (EPERM/EINVAL)
        self.timerslack_failed = set()   # tids where timerslack_ns failed (EPERM)
        self.ioprio_failed = set()       # pid:start keys where ioprio_set failed
        self.io_max_failed = set()       # (scope, maj:min) where the io.max write failed
        self.status_level = None
        self.status_rate = None
        self.status_sig = None

    def sample_fast(self, total_mb, avail_mb, psi_some_us, psi_full_us):
        self.holt.sample(time.monotonic(), total_mb, avail_mb, psi_some_us, psi_full_us)

    def on_focus(self, pid):
        cg = proc_cgroup(pid)
        if not cg or not cg_path_ok(cg[0]):
            return
        rel = cg[0]
        now = time.monotonic()
        self.last_focus[rel] = now
        self.idle_reclaimed.pop(rel, None)
        stat = read_scope_stat(rel)
        if stat["active_anon"] > 0:
            self.scope_loop.setdefault(rel, ScopeLoopState()).working_set_bytes = stat["active_anon"]
        woke = False
        rec = self.saved.get(rel)
        if rec and cg_int(rel, "memory.high") == rec[1] and cg_write(rel, "memory.high", rec[0]):
            self.saved.pop(rel, None)
            woke = True
        app_slice = user_root() + "/app.slice"
        nodes = [rel]
        anc = _parent_of(rel)
        while anc and anc != app_slice and anc.startswith(app_slice + "/"):
            nodes.append(anc)
            anc = _parent_of(anc)
        for node in nodes:
            if node in self.saved_cpu_idle and self._apply_cpu_idle(node, False):
                woke = True
            if node in self.saved_uclamp:
                self._apply_uclamp_max(node, None)
                woke = True
            crec = self.saved_cpu.get(node)
            if crec and crec[1] < 100:
                self._apply_cpu_weight(node, None)
                woke = True
        focus_boost_on = pref_num("govFocusBoost", 0.0) > 0.0
        if (not sched_ext_active() and (self.level != "calm" or self.cpu_busy)
                and (pref_num("govAppNap", 1.0) > 0.0 or focus_boost_on)):
            fg_w = CPU_WEIGHT_FOREGROUND_BOOST if focus_boost_on else CPU_WEIGHT_FOREGROUND
            for node in nodes:
                if cg_int(node, "cpu.weight") is not None:
                    self._apply_cpu_weight(node, fg_w)
        pids = set(unit_procs(rel))
        if pids and self.saved_timerslack_tids:
            to_restore = {k: v for k, v in self.saved_timerslack_tids.items()
                          if (_parse_tid_key(k) or (0,))[0] in pids}
            if to_restore:
                restored, rem = _release_timerslack_tids(to_restore)
                for k in to_restore:
                    if k not in rem:
                        self.saved_timerslack_tids.pop(k, None)
                if restored:
                    woke = True
        iorec = self.saved_io_prio.get(rel)
        if iorec:
            live_io = read_trim(CGROOT + rel + "/io.prio.class")
            if live_io != iorec[1]:
                self.saved_io_prio.pop(rel, None)
            elif cg_write(rel, "io.prio.class", iorec[0]):
                self.saved_io_prio.pop(rel, None)
                woke = True
        if pids and self.saved_ioprio_pids:
            to_restore_io = {k: v for k, v in self.saved_ioprio_pids.items()
                             if (_parse_pid_start_key(k) or (0,))[0] in pids}
            if to_restore_io:
                restored_io, rem_io = _release_ioprio_pids(to_restore_io)
                for k in to_restore_io:
                    if k not in rem_io:
                        self.saved_ioprio_pids.pop(k, None)
                if restored_io:
                    woke = True
        self.io_idle_scopes.discard(rel)
        dev = self.saved_io_max.get(rel)
        if dev is not None and _release_io_max_one(rel, dev):
            self.saved_io_max.pop(rel, None)
            woke = True
        if woke:
            self.persist()
            app = comm(pid) or unit_of(rel)
            push_gov_event(self.events, "unnap", app, 0, "focused")

    def _io_qos_count(self):
        if self.io_idle_scopes:
            return len(self.io_idle_scopes)
        return max(len(self.saved_io_prio), 1 if self.saved_ioprio_pids else 0)

    def _owned(self):
        return {
            "saved": {k: {"orig": o, "wrote": w} for k, (o, w) in self.saved.items()},
            "saved_cpu": {k: {"orig": o, "wrote": w} for k, (o, w) in self.saved_cpu.items()},
            "saved_cpu_idle": {k: {"orig": o, "wrote": w} for k, (o, w) in self.saved_cpu_idle.items()},
            "saved_uclamp": {k: {"orig": o, "wrote": w} for k, (o, w) in self.saved_uclamp.items()},
            "saved_uclamp_min": {k: {"orig": o, "wrote": w} for k, (o, w) in self.saved_uclamp_min.items()},
            "saved_session_uclamp_tids": {k: {"orig": o, "wrote": w} for k, (o, w) in self.saved_session_tids.items()},
            "saved_timerslack_tids": {k: {"orig": o, "wrote": w} for k, (o, w) in self.saved_timerslack_tids.items()},
            "saved_io_prio": {k: {"orig": o, "wrote": w} for k, (o, w) in self.saved_io_prio.items()},
            "saved_ioprio_pids": {k: {"orig": o, "wrote": w} for k, (o, w) in self.saved_ioprio_pids.items()},
            "saved_io_max": dict(self.saved_io_max),
            "saved_hypr_opts": {k: {"orig": o, "wrote": w} for k, (o, w) in self.saved_hypr_opts.items()},
            "saved_hypr_sig": os.environ.get("HYPRLAND_INSTANCE_SIGNATURE") if self.saved_hypr_opts else None,
            "saved_power_profile": ({"orig": self.saved_power_profile[0], "wrote": self.saved_power_profile[1]}
                                    if self.saved_power_profile is not None else None),
            "saved_ctrl": sorted(self.saved_ctrl),
            "saved_io_ctrl": sorted(self.saved_io_ctrl),
        }

    def persist(self):
        """Ownership only (status untouched): called right before each write."""
        v = gov_state()
        v.update(self._owned())
        return gov_write_state(v)

    def _status_sig(self):
        return (self.level, round(self.refault_rate, 1), round(self.io_psi_some10, 2),
                self._io_qos_count(), len(self.saved_timerslack_tids),
                self.frame_guard_active, self.focus_boost_active,
                self.root_io_sched, len(self.saved_io_max), self.sched_ext_ops,
                self.frame_guard_reason)

    def write_status(self, limited, napped=None, enabled=True):
        prev = gov_state()
        v = {"level": self.level, "enabled": enabled}
        v.update(self._owned())
        if isinstance(prev.get("saved_low"), dict) and prev["saved_low"]:
            v["saved_low"] = prev["saved_low"]
        s_ms, f_ms = self.holt.stall_ms_5m()
        v.update({
            "limited": [{"unit": cap_str(u), "name": cap_str(n), "cur_mb": c // MIB, "high_mb": h // MIB}
                        for u, n, c, h in limited],
            "napped": [{"unit": cap_str(u), "name": cap_str(n), "weight": w, "uclamp": uc}
                       for u, n, w, uc in (napped or [])[:64]],
            "events": list(self.events),
            "stall_ms_5m": {"some": s_ms, "full": f_ms},
            "nudge": self.nudge,
            "timerslack_count": len(self.saved_timerslack_tids),
            "cpu_idle_count": len(self.saved_cpu_idle),
            "io_qos_count": self._io_qos_count(),
            "io_psi_some10": round(self.io_psi_some10, 2),
            "frame_guard_active": self.frame_guard_active,
            "focus_boost_active": self.focus_boost_active,
            "io_delegated": self.io_delegated,
            "btrfs_root": self.btrfs_root,
            "sched_ext": sched_ext_active(),
            "root_io_sched": self.root_io_sched or "",
            "io_max_count": len(self.saved_io_max),
            "sched_ext_ops": self.sched_ext_ops,
            "frame_guard_reason": self.frame_guard_reason if self.frame_guard_active else None,
            "filecache_guard": self.fc_guard,
            "refault_mb_s": round(self.refault_rate, 1),
            "cpu_busy": self.cpu_busy,
            "reclaimed_mb": self.reclaimed // MIB,
        })
        gov_write_state(v)
        self.status_level = self.level
        self.status_rate = round(self.refault_rate, 1)
        self.status_sig = self._status_sig()

    def peak(self, rel, cur, now):
        p = self.recent_peak.get(rel)
        if p is None or cur >= p[0] or now - p[1] > PEAK_WINDOW:
            p = self.recent_peak[rel] = (cur, now)
        return p[0]

    def note_focus(self, now):
        """Calm path: remember what has the focus, cheaply (no tree walk)."""
        f = focused_pid()
        if not f:
            return f, None
        c = read_trim("/proc/%d/comm" % f)
        if c and c not in GENERIC_COMMS:
            self.focus_comm[c] = now
        cg = proc_cgroup(f)
        if cg:
            self.last_focus[cg[0]] = now
            self.idle_reclaimed.pop(cg[0], None)
        return f, c

    def mode(self):
        if pref_num("disableOptimizations", 0.0) > 0 or pref_num("governor", 1.0) <= 0:
            return "off"
        m = pref_str("governorProfile", "auto")
        return m if m in ("auto", "proactive", "conservative", "off") else "auto"

    def tick(self, avail_pct, psi_some):
        m = self.mode()
        if m == "off":
            self.level = "calm"
            self.cpu_busy = False
            self.fc_guard = False
            self.nudge = None
            self.io_psi_some10 = 0.0
            self.frame_guard_active = False
            self.frame_guard_calm_since = None
            self.frame_guard_reason = None
            self.gpu_hot_ticks = self.cpu_hot_ticks = 0
            self.cpu_prev = None
            self.io_calm_ticks = 0
            self.focus_boost_active = False
            self.focus_boost_calm_since = None
            self.io_idle_scopes.clear()
            self.io_bytes_prev.clear()
            self.io_whot_ticks.clear()
            self.session_tid_failed.clear()
            self.timerslack_failed.clear()
            self.ioprio_failed.clear()
            self.io_max_failed.clear()
            if (self.saved or self.saved_cpu or self.saved_cpu_idle or self.saved_uclamp
                    or self.saved_uclamp_min or self.saved_session_tids
                    or self.saved_timerslack_tids or self.saved_io_prio
                    or self.saved_ioprio_pids or self.saved_io_max or self.saved_hypr_opts
                    or self.saved_power_profile is not None or self.saved_ctrl
                    or self.saved_io_ctrl):
                self.persist()
                governor_release()
                rem = gov_state()
                self.saved = _gov_load_saved_u64(rem, "saved", "max")
                self.saved_cpu = _gov_load_saved_u64(rem, "saved_cpu", "100")
                self.saved_cpu_idle = _gov_load_saved_u64(rem, "saved_cpu_idle", "0")
                self.saved_uclamp = _gov_load_saved_str(rem, "saved_uclamp")
                self.saved_uclamp_min = _gov_load_saved_str(rem, "saved_uclamp_min", "0.00")
                self.saved_session_tids = _load_saved_session_tids(rem)
                self.saved_timerslack_tids = _load_saved_timerslack_tids(rem)
                self.saved_io_prio = _load_saved_io_prio(rem)
                self.saved_ioprio_pids = _load_saved_ioprio_pids(rem)
                self.saved_io_max = _load_saved_io_max(rem)
                self.saved_hypr_opts = _load_saved_hypr_opts(rem)
                self.saved_power_profile = _load_saved_power_profile(rem)
                self.saved_ctrl = _gov_load_saved_ctrl(rem)
                self.saved_io_ctrl = _load_saved_io_ctrl(rem)
                self.io_ctrl_failed.clear()
                if not (self.saved or self.saved_cpu or self.saved_cpu_idle or self.saved_uclamp
                        or self.saved_uclamp_min or self.saved_session_tids
                        or self.saved_timerslack_tids or self.saved_io_prio
                        or self.saved_ioprio_pids or self.saved_io_max or self.saved_hypr_opts
                        or self.saved_power_profile is not None or self.saved_ctrl
                        or self.saved_io_ctrl):
                    sys.stderr.write("governor: disabled by pref, limits released\n")
            self.write_status([], [], False)
            return
        swp = vm_swappiness()
        zram_tot, zram_free = zram_stats()
        proactive_swp = proactive_swap_free_mb(self.profile.total_mb, zram_tot, zram_free)
        free_swp = swap_free_mb()
        reclaim_on = pref_num("govReclaim", 1.0) > 0.0
        app_nap_on = pref_num("govAppNap", 1.0) > 0.0
        io_qos_on = pref_num("govIoQos", 0.0) > 0.0
        timerslack_on = pref_num("govTimerslack", 1.0) > 0.0
        frame_guard_on = pref_num("govFrameGuard", 0.0) > 0.0
        focus_boost_on = pref_num("govFocusBoost", 0.0) > 0.0
        session_boost_mode = pref_str("govSessionBoost", "auto")
        scx_on = sched_ext_active()
        self.sched_ext_ops = read_sched_ext_ops() if scx_on else None
        if self.root_blk_dev:
            self.root_io_sched = parse_block_scheduler(
                read_trim("/sys/dev/block/%s/queue/scheduler" % self.root_blk_dev))
        p = self.profile.tuned(m, swp, proactive_swp)
        eff_psi = max(psi_some, self.holt.inst_psi_some_pct)
        forced = os.environ.get("TM_GOV_LEVEL")
        lvl = (forced if forced in ("calm", "elevated", "critical")
               else gov_level(p, avail_pct, eff_psi, self.level))
        if forced not in ("calm", "elevated", "critical"):
            pred = self.holt.predictive_level(p)
            if pred == "critical" and lvl != "critical":
                lvl = "critical"
            elif pred == "elevated" and lvl == "calm":
                lvl = "elevated"
        if lvl != self.level:
            sys.stderr.write("governor: %s -> %s (%.1f%% avail, psi_some %.1f)\n"
                             % (self.level, lvl, avail_pct, eff_psi))
            self.level = lvl
        now = time.monotonic()
        # File refault rate: how much evicted cache the kernel is reading back.
        pages = refault_file_pages()
        if pages is not None:
            if self.refault_prev is not None:
                prev, at = self.refault_prev
                self.refault_rate = refault_smooth(
                    self.refault_rate, refault_rate_mb_s(prev, pages, now - at, page_size()))
            self.refault_prev = (pages, now)
        fc_guard = reclaim_on and lvl == "calm" and refault_guard(self.fc_guard, self.refault_rate, m, swp, proactive_swp)
        if fc_guard != self.fc_guard:
            sys.stderr.write("governor: refault guard %s (%.1f MiB/s of file cache read back)\n"
                             % ("on" if fc_guard else "off", self.refault_rate))
            self.fc_guard = fc_guard
        self.io_psi_some10 = io_psi_some()
        sess_io_psi = cg_io_psi(user_root() + "/session.slice")
        fpid = focused_pid()
        fcg = proc_cgroup(fpid) if fpid else None
        foc_io_psi = cg_io_psi(fcg[0]) if fcg else None
        self.cap_io_psi = victim_io_psi(sess_io_psi, foc_io_psi, self.io_psi_some10)
        self.io_calm_ticks = self.io_calm_ticks + 1 if self.cap_io_psi < IO_MAX_RELEASE_PSI else 0
        if not self.saved_io_max:
            self.io_hold_ticks = 0
            if self.io_probe_cooldown > 0:
                self.io_probe_cooldown -= 1
        cpu_psi = cpu_psi_some()
        cpu_busy_needed = (app_nap_on and not scx_on) or frame_guard_on or focus_boost_on
        cpu_busy = cpu_busy_needed and cpu_busy_next(self.cpu_busy, cpu_psi, m)
        if cpu_busy != self.cpu_busy:
            sys.stderr.write("governor: cpu qos %s (cpu pressure %.0f%%)\n"
                             % ("on" if cpu_busy else "off", cpu_psi))
            self.cpu_busy = cpu_busy
        # Heterogeneous P+E CPUs: keep session.slice threads (compositor + shell)
        # above E-core capacity via sched_setattr(2) when permitted by pref and
        # topology (auto-skipped on <= 2 P-core SoCs such as MacBook Neo / A18 Pro).
        # A live sched_ext scheduler owns CPU placement: release session uclamp
        # instead of fighting it (cpu.idle / cpu.weight are skipped in full_tick).
        self._apply_session_task_uclamp(None if scx_on else session_uclamp_target(session_boost_mode, cpu_topology()))
        if not timerslack_on and self.saved_timerslack_tids:
            self._apply_timerslack({})
        if not io_qos_on and (self.saved_io_prio or self.saved_ioprio_pids or self.io_idle_scopes
                              or self.saved_io_max or self.saved_io_ctrl):
            self._apply_io_qos({})
            self._release_io_controller()
        if frame_guard_on:
            self._sample_frame_guard_load(gov_gpu_busy_pct(), self._cpu_pct_sample())
        else:
            self.gpu_hot_ticks = self.cpu_hot_ticks = 0
            self.cpu_prev = None
        fg_reason = frame_guard_trigger(lvl, self.io_psi_some10, cpu_busy, cpu_psi, self.gpu_busy_pct,
                                        self.gpu_hot_ticks, self.cpu_pct, self.cpu_hot_ticks)
        fg_calm = frame_guard_calm(lvl, self.io_psi_some10, cpu_busy, self.gpu_hot_ticks, self.cpu_hot_ticks)
        self._update_frame_guard(frame_guard_on, fg_reason is not None, now, fg_reason, fg_calm)
        self._update_focus_boost(focus_boost_on, cpu_busy, now)
        has_owned = bool(self.saved or self.saved_cpu or self.saved_cpu_idle
                         or self.saved_uclamp or self.saved_timerslack_tids or self.saved_ctrl
                         or self.saved_io_prio or self.saved_ioprio_pids or self.saved_io_max
                         or self.saved_io_ctrl)
        if (lvl == "calm" and not fc_guard and not cpu_busy and not has_owned
                and not io_qos_on and (m != "proactive" or not app_nap_on)):
            self.note_focus(now)
            self.nudge = None
            if self.status_sig != self._status_sig():
                self.write_status([])
            return
        self.full_tick(lvl, now, p, m, free_swp, proactive_swp, reclaim_on, app_nap_on,
                       io_qos_on=io_qos_on, timerslack_on=timerslack_on, focus_boost_on=focus_boost_on)

    def _cpu_pct_sample(self):
        """System CPU busy % since the previous sample (None on the first)."""
        busy, total, _ = cpu_times()
        prev, self.cpu_prev = self.cpu_prev, (busy, total)
        if prev is None or total <= prev[1] or busy < prev[0]:
            return None
        return max(0.0, min(100.0, (busy - prev[0]) * 100.0 / (total - prev[1])))

    def _sample_frame_guard_load(self, gpu_pct, cpu_pct):
        """Advance the sustained GPU / CPU saturation counters by one tick."""
        self.gpu_busy_pct = gpu_pct
        self.cpu_pct = cpu_pct
        self.gpu_hot_ticks = (self.gpu_hot_ticks + 1
                              if gpu_pct is not None and gpu_pct >= FRAME_GUARD_GPU_BUSY_PCT else 0)
        self.cpu_hot_ticks = (self.cpu_hot_ticks + 1
                              if cpu_pct is not None and cpu_pct >= FRAME_GUARD_CPU_PCT else 0)

    def _apply_qos_plan(self, plan, idle_targets=None):
        """Apply a CPU plan (cgroup -> (weight, uclamp)) and `cpu.idle` set."""
        idle_targets = idle_targets or set()
        for rel in [k for k in self.saved_cpu if k not in plan]:
            self._apply_cpu_weight(rel, None)
        for rel in [k for k in self.saved_cpu_idle if k not in idle_targets]:
            self._apply_cpu_idle(rel, False)
        for rel in [k for k in self.saved_uclamp if plan.get(k, QOS_NONE)[1] is None]:
            self._apply_uclamp_max(rel, None)
        app_slice = user_root() + "/app.slice"
        applied = {}
        for node, (w, uclamp) in sorted(plan.items()):
            if w is None:
                continue
            parent = _parent_of(node)
            if cg_int(node, "cpu.weight") is None and (parent == app_slice
                                                      or parent.startswith(app_slice + "/")):
                self._enable_cpu_controller(parent)
            weight = self._apply_cpu_weight(node, w)
            if weight is None:
                continue
            applied[node] = (weight, self._apply_uclamp_max(node, uclamp))
        for node in sorted(idle_targets):
            parent = _parent_of(node)
            if cg_int(node, "cpu.idle") is None and (parent == app_slice
                                                     or parent.startswith(app_slice + "/")):
                self._enable_cpu_controller(parent)
            self._apply_cpu_idle(node, True)
        if plan or idle_targets or self.saved_cpu or self.saved_cpu_idle or self.saved_uclamp:
            self.qos_idle_ticks = 0
        else:
            self.qos_idle_ticks += 1
            if self.qos_idle_ticks >= QOS_IDLE_TICKS and self.saved_ctrl:
                rem = set()
                for rel in sorted(self.saved_ctrl):
                    if not has_controller(rel, "cgroup.subtree_control", "cpu") or not children_cpu_default(rel):
                        continue
                    if cg_write(rel, "cgroup.subtree_control", "-cpu"):
                        sys.stderr.write("governor: cpu controller off again in %s\n" % unit_of(rel))
                    else:
                        rem.add(rel)
                self.saved_ctrl = rem
                self.persist()
        return applied

    def _apply_cpu_idle(self, rel, want_idle):
        live = cg_int(rel, "cpu.idle")
        if live is None:
            if self.saved_cpu_idle.pop(rel, None) is not None:
                self.persist()
            return False
        rec = self.saved_cpu_idle.get(rel)
        ours = rec is not None and live == rec[1]
        if not ours and self.saved_cpu_idle.pop(rel, None) is not None:
            self.persist()
        if not want_idle:
            if ours and cg_write(rel, "cpu.idle", rec[0]):
                self.saved_cpu_idle.pop(rel, None)
                self.persist()
                return True
            return False
        if ours and live == 1:
            return True
        if not ours and live != 0:
            return False
        prev = self.saved_cpu_idle.get(rel)
        orig = prev[0] if prev is not None else str(live)
        self.saved_cpu_idle[rel] = (orig, 1)
        if not self.persist():
            if prev is not None:
                self.saved_cpu_idle[rel] = prev
            else:
                self.saved_cpu_idle.pop(rel, None)
            return False
        if cg_write(rel, "cpu.idle", "1"):
            return True
        if prev is not None:
            self.saved_cpu_idle[rel] = prev
        else:
            self.saved_cpu_idle.pop(rel, None)
        self.persist()
        return False

    def _apply_timerslack(self, targets):
        stale = {}
        for k, v in list(self.saved_timerslack_tids.items()):
            parsed = _parse_tid_key(k)
            if parsed is None or parsed[0] not in targets:
                stale[k] = v
        if stale:
            _, rem = _release_timerslack_tids(stale)
            for k in stale:
                if k not in rem:
                    self.saved_timerslack_tids.pop(k, None)
            self.persist()
        if not targets:
            self.timerslack_failed.clear()
            return
        if len(self.timerslack_failed) > 2048:
            self.timerslack_failed = {
                k for k in self.timerslack_failed
                if (p := _parse_tid_key(k)) is not None and _thread_start_time(p[0], p[1]) == p[2]
            }
        # Two-pass order: probe process leaders first so the 512 cap never
        # starves later leaders behind multi-threaded renderers.
        pending = []
        readable = []
        for pid, want_ns in targets.items():
            if len(self.saved_timerslack_tids) + len(pending) >= 512:
                break
            st = _thread_start_time(pid, pid)
            if st is None:
                continue
            key = "%d:%d:%d" % (pid, pid, st)
            if key in self.timerslack_failed:
                continue
            cur = _read_timerslack_ns(pid, pid)
            if cur is None:
                self.timerslack_failed.add(key)
                continue
            readable.append((pid, want_ns))
            prev = self.saved_timerslack_tids.get(key)
            ours = prev is not None and cur == prev[1]
            if not ours and prev is not None:
                self.saved_timerslack_tids.pop(key, None)
            if not ((ours and cur == want_ns) or (not ours and cur >= want_ns)):
                rollback = prev if ours else None
                orig = rollback[0] if rollback is not None else cur
                pending.append((key, pid, pid, orig, want_ns, rollback))
        for pid, want_ns in readable:
            if len(self.saved_timerslack_tids) + len(pending) >= 512:
                break
            try:
                tids = [int(e.name) for e in os.scandir("/proc/%d/task" % pid) if e.name.isdigit() and int(e.name) != pid][:64]
            except OSError:
                continue
            added = 0
            for tid in tids:
                if added >= 24 or len(self.saved_timerslack_tids) + len(pending) >= 512:
                    break
                tcomm = read_trim("/proc/%d/task/%d/comm" % (pid, tid))
                if tcomm and _is_audio_thread_comm(tcomm):
                    continue
                st = _thread_start_time(pid, tid)
                if st is None:
                    continue
                key = "%d:%d:%d" % (pid, tid, st)
                if key in self.timerslack_failed:
                    continue
                cur = _read_timerslack_ns(pid, tid)
                if cur is None:
                    self.timerslack_failed.add(key)
                    continue
                added += 1
                prev = self.saved_timerslack_tids.get(key)
                ours = prev is not None and cur == prev[1]
                if not ours and prev is not None:
                    self.saved_timerslack_tids.pop(key, None)
                if (ours and cur == want_ns) or (not ours and cur >= want_ns):
                    continue
                rollback = prev if ours else None
                orig = rollback[0] if rollback is not None else cur
                pending.append((key, pid, tid, orig, want_ns, rollback))
        if not pending:
            return
        for key, _, _, orig, want_ns, _ in pending:
            self.saved_timerslack_tids[key] = (orig, want_ns)
        if not self.persist():
            for key, _, _, _, _, rollback in pending:
                if rollback is not None:
                    self.saved_timerslack_tids[key] = rollback
                else:
                    self.saved_timerslack_tids.pop(key, None)
            return
        any_failed = False
        for key, pid, tid, _, want_ns, rollback in pending:
            if not _write_timerslack_ns(pid, tid, want_ns):
                any_failed = True
                self.timerslack_failed.add(key)
                if rollback is not None:
                    self.saved_timerslack_tids[key] = rollback
                else:
                    self.saved_timerslack_tids.pop(key, None)
        if any_failed:
            self.persist()

    def _enable_cpu_controller(self, rel):
        """Make `rel`'s children weightable: switch the cpu controller on in
        its subtree when the slice has it available but nothing asked for it
        (Omarchy's app-graphical.slice, where launcher apps live). Recorded
        before the write, so it is switched back off on release."""
        if not cg_path_ok(rel) or rel in self.ctrl_failed:
            return False
        if has_controller(rel, "cgroup.subtree_control", "cpu"):
            return True
        if not has_controller(rel, "cgroup.controllers", "cpu"):
            return False
        self.saved_ctrl.add(rel)
        if not self.persist():
            self.saved_ctrl.discard(rel)
            return False
        if cg_write(rel, "cgroup.subtree_control", "+cpu"):
            sys.stderr.write("governor: cpu controller on in %s (its apps can now be weighted)\n"
                             % unit_of(rel))
            return True
        self.saved_ctrl.discard(rel)
        self.ctrl_failed.add(rel)
        self.persist()
        return False

    def _enable_io_controller(self, rel):
        """Mirror of `_enable_cpu_controller` for the io controller. With
        `Delegate=io` on `user@.service`, `io` reaches
        `user@UID.service/cgroup.controllers`, but a leaf scope only gets
        `io.max` / `io.prio.class` once every slice above it lists `io` in its
        `cgroup.subtree_control`. Writes `+io` top-down from `user@UID.service`
        to the scope's parent slice wherever it is missing, recording each
        cgroup before its write so release switches it back off. True when a
        `+io` was written."""
        root = user_root()
        if not has_controller(root, "cgroup.controllers", "io"):
            return False        # not delegated: per-process ioprio only
        if (read_trim(CGROOT + rel + "/io.max") is not None
                and read_trim(CGROOT + rel + "/io.prio.class") in VALID_IO_PRIO_CLASSES):
            return False
        wrote = False
        for node in io_ctrl_chain(root, rel):
            if has_controller(node, "cgroup.subtree_control", "io"):
                continue        # already on (ours or someone else's): untouched
            if node in self.io_ctrl_failed or not has_controller(node, "cgroup.controllers", "io"):
                break
            self.saved_io_ctrl.add(node)
            if not self.persist():
                self.saved_io_ctrl.discard(node)
                break
            e = io_subtree_write(node, "+io")
            if e == 0:
                wrote = True
                sys.stderr.write("governor: io controller on in %s (its apps get io.max / io.prio.class)\n"
                                 % unit_of(node))
                continue
            self.saved_io_ctrl.discard(node)
            self.io_ctrl_failed.add(node)
            self.persist()
            sys.stderr.write("governor: io controller refused in %s (errno %d)\n" % (unit_of(node), e))
            break
        return wrote

    def _release_io_controller(self):
        """`-io` where we wrote `+io`, deepest first (govIoQos off). Returns
        how many were switched off."""
        if not self.saved_io_ctrl:
            self.io_ctrl_failed.clear()
            return 0
        n, rem = _release_io_ctrl(self.saved_io_ctrl)
        self.saved_io_ctrl = rem
        self.io_ctrl_failed.clear()
        self.persist()
        return n

    def _apply_cpu_weight(self, rel, target):
        live = cg_int(rel, "cpu.weight")
        if live is None:
            # No cpu controller here (any more): nothing of ours is left.
            if self.saved_cpu.pop(rel, None) is not None:
                self.persist()
            return None
        rec = self.saved_cpu.get(rel)
        ours = rec is not None and live == rec[1]
        if not ours and self.saved_cpu.pop(rel, None) is not None:
            self.persist()
        if target is None:
            if ours:
                orig = rec[0]
                if cg_write(rel, "cpu.weight", orig):
                    self.saved_cpu.pop(rel, None)
                    self.persist()
            return None
        if ours and live == target:
            return target
        if not ours and live != 100:
            return None         # a weight the user or systemd set is theirs
        prev = self.saved_cpu.get(rel)
        orig = prev[0] if prev is not None else str(live)
        self.saved_cpu[rel] = (orig, target)
        if not self.persist():
            if prev is not None:
                self.saved_cpu[rel] = prev
            else:
                self.saved_cpu.pop(rel, None)
            return None
        if cg_write(rel, "cpu.weight", str(target)):
            return target
        if prev is not None:
            self.saved_cpu[rel] = prev
        else:
            self.saved_cpu.pop(rel, None)
        self.persist()
        return None

    def _apply_uclamp_max(self, rel, target):
        live = read_trim(CGROOT + rel + "/cpu.uclamp.max")
        if not live:
            if self.saved_uclamp.pop(rel, None) is not None:
                self.persist()
            return None
        rec = self.saved_uclamp.get(rel)
        ours = rec is not None and _uclamp_eq(live, rec[1])
        if not ours and self.saved_uclamp.pop(rel, None) is not None:
            self.persist()
        if target is None:
            if ours:
                orig = rec[0]
                if cg_write(rel, "cpu.uclamp.max", orig):
                    self.saved_uclamp.pop(rel, None)
                    self.persist()
            return None
        want = "%d.00" % target
        if ours and _uclamp_eq(live, want):
            return target
        if not ours and live != "max":
            return None
        prev = self.saved_uclamp.get(rel)
        orig = prev[0] if prev is not None else live
        self.saved_uclamp[rel] = (orig, want)
        if not self.persist():
            if prev is not None:
                self.saved_uclamp[rel] = prev
            else:
                self.saved_uclamp.pop(rel, None)
            return None
        if cg_write(rel, "cpu.uclamp.max", want):
            # The kernel's quantized read-back value, for exact ownership.
            actual = read_trim(CGROOT + rel + "/cpu.uclamp.max")
            if actual and _valid_uclamp_val(actual):
                self.saved_uclamp[rel] = (orig, actual)
                if not self.persist() and not _uclamp_eq(actual, want):
                    if cg_write(rel, "cpu.uclamp.max", orig):
                        if prev is not None:
                            self.saved_uclamp[rel] = prev
                        else:
                            self.saved_uclamp.pop(rel, None)
                        self.persist()
                        return None
            return target
        if prev is not None:
            self.saved_uclamp[rel] = prev
        else:
            self.saved_uclamp.pop(rel, None)
        self.persist()
        return None

    def _apply_session_task_uclamp(self, target):
        if target is None:
            self.session_tid_failed.clear()
            if self.saved_session_tids:
                _, rem = _release_session_task_uclamp(self.saved_session_tids)
                self.saved_session_tids = rem
                self.persist()
            return
        threads = _session_slice_threads()
        live_keys = {"%d:%d:%d" % (p, t, s) for p, t, s in threads}
        self.session_tid_failed.intersection_update(live_keys)
        stale_changed = False
        for k in list(self.saved_session_tids.keys()):
            if k in live_keys:
                continue
            parsed = _parse_tid_key(k)
            if parsed is None or _thread_start_time(parsed[0], parsed[1]) != parsed[2]:
                self.saved_session_tids.pop(k, None)
                stale_changed = True
        pending = []
        for pid, tid, start in threads:
            key = "%d:%d:%d" % (pid, tid, start)
            if key in self.session_tid_failed:
                continue
            cur = _get_task_uclamp_min(tid)
            if cur is None:
                continue
            prev = self.saved_session_tids.get(key)
            ours = prev is not None and cur == prev[1]
            if not ours and prev is not None:
                # Modified externally since we wrote it: drop ownership and leave alone.
                self.saved_session_tids.pop(key, None)
                stale_changed = True
            if ours and cur == target:
                continue
            # Respect any pre-existing non-zero scheduler clamp we did not write.
            if not ours and cur != 0:
                continue
            rollback = prev if ours else None
            orig = rollback[0] if rollback is not None else cur
            pending.append((key, tid, orig, rollback))
        if not pending:
            if stale_changed:
                self.persist()
            return
        # Record ownership BEFORE applying sched_setattr; refuse writes if persist fails.
        for key, _, orig, _ in pending:
            self.saved_session_tids[key] = (orig, target)
        if not self.persist():
            for key, _, _, rollback in pending:
                if rollback is not None:
                    self.saved_session_tids[key] = rollback
                else:
                    self.saved_session_tids.pop(key, None)
            return
        any_failed = False
        for key, tid, _, rollback in pending:
            if not _set_task_uclamp_min(tid, target):
                any_failed = True
                self.session_tid_failed.add(key)
                if rollback is not None:
                    self.saved_session_tids[key] = rollback
                else:
                    self.saved_session_tids.pop(key, None)
        if any_failed:
            self.persist()

    def _apply_io_qos(self, scope_targets, cap_targets=None):
        """Apply/restore rootless `ioprio_set` on up to 32 own-UID PIDs per
        scope (when the root scheduler honors IOPRIO_CLASS_IDLE). Retired
        v0.9.0-v0.9.3 cgroup `+io` / `io.prio.class` / `io.max` writes are
        never engaged anymore; any leftover state is released cleanly."""
        if self.saved_io_max:
            self._apply_io_max({}, {})
        if self.saved_io_ctrl:
            self._release_io_controller()
        changed = False
        # 1. Release any retired cgroup io.prio.class state left across upgrade.
        for rel in list(self.saved_io_prio):
            orig, wrote = self.saved_io_prio[rel]
            live = read_trim(CGROOT + rel + "/io.prio.class")
            if live != wrote:
                self.saved_io_prio.pop(rel, None)
                changed = True
            elif cg_write(rel, "io.prio.class", orig):
                self.saved_io_prio.pop(rel, None)
                changed = True
        # 2. Restore per-PID ioprio for PIDs no longer targeted (or when the
        #    active root disk scheduler ignores IOPRIO_CLASS_IDLE, e.g. kyber).
        sched_ok = not self.root_io_sched or self.root_io_sched in ("bfq", "mq-deadline")
        want_pids = set()
        scope_own_pids = {}
        if sched_ok:
            for rel, (_, pids, _, _) in scope_targets.items():
                own = []
                for p in pids:
                    if len(own) >= IOPRIO_MAX_PIDS_PER_SCOPE:
                        break
                    if owned_by_us(p):
                        own.append(p)
                        want_pids.add(p)
                scope_own_pids[rel] = own
        stale_ioprio = {}
        for k, v in list(self.saved_ioprio_pids.items()):
            parsed = _parse_pid_start_key(k)
            if parsed is None or parsed[0] not in want_pids:
                stale_ioprio[k] = v
        if stale_ioprio:
            _, rem = _release_ioprio_pids(stale_ioprio)
            for k in stale_ioprio:
                if k not in rem:
                    self.saved_ioprio_pids.pop(k, None)
                    changed = True
        self.io_idle_scopes.intersection_update((set(scope_targets.keys()) if sched_ok else set()) | set(self.saved_io_prio.keys()))
        if changed:
            self.persist()
        if not scope_targets or not sched_ok:
            self.ioprio_failed.clear()
            return
        if len(self.ioprio_failed) > 2048:
            self.ioprio_failed = {
                k for k in self.ioprio_failed
                if (p := _parse_pid_start_key(k)) is not None and start_time(p[0]) == p[1]
            }
        for rel, (lbl, _, io_mb_s, reason) in sorted(scope_targets.items()):
            applied_any = False
            # Rootless `ioprio_set(pid, IOPRIO_CLASS_IDLE)` on up to 32 own-UID PIDs.
            pending = []
            for pid in scope_own_pids.get(rel, ()):
                if len(self.saved_ioprio_pids) + len(pending) >= IOPRIO_MAX_SAVED:
                    break
                st = start_time(pid)
                if st is None:
                    continue
                key = "%d:%d" % (pid, st)
                if key in self.ioprio_failed:
                    continue
                cur = ioprio_get(pid)
                if cur is None:
                    self.ioprio_failed.add(key)
                    continue
                prev = self.saved_ioprio_pids.get(key)
                ours = prev is not None and cur == prev[1]
                if not ours and prev is not None:
                    self.saved_ioprio_pids.pop(key, None)
                if ours and cur == IOPRIO_CLASS_IDLE:
                    applied_any = True
                    continue
                # Never touch already-idle (class 3) or RT-class (class 1;
                # unprivileged restore would EPERM) tasks.
                if not ours and (cur >> 13) in (1, 3):
                    continue
                rollback = prev if ours else None
                orig = rollback[0] if rollback is not None else cur
                pending.append((key, pid, orig, rollback))
            if pending:
                for key, _, orig, _ in pending:
                    self.saved_ioprio_pids[key] = (orig, IOPRIO_CLASS_IDLE)
                if self.persist():
                    any_failed = False
                    for key, pid, _, rollback in pending:
                        if ioprio_set(pid, IOPRIO_CLASS_IDLE):
                            applied_any = True
                        else:
                            any_failed = True
                            self.ioprio_failed.add(key)
                            if rollback is not None:
                                self.saved_ioprio_pids[key] = rollback
                            else:
                                self.saved_ioprio_pids.pop(key, None)
                    if any_failed:
                        self.persist()
                else:
                    for key, _, _, rollback in pending:
                        if rollback is not None:
                            self.saved_ioprio_pids[key] = rollback
                        else:
                            self.saved_ioprio_pids.pop(key, None)
            if applied_any and rel not in self.io_idle_scopes:
                self.io_idle_scopes.add(rel)
                mb = int(round(io_mb_s)) if io_mb_s >= IO_HAMMER_MB_S else 0
                push_gov_event(self.events, "io_idle", lbl, mb, reason)

    def _apply_io_max(self, keep, cap_targets):
        """Release-only shim for legacy v0.9.0-v0.9.3 `io.max` caps; new caps
        are never engaged (upstream closed #22833)."""
        changed = False
        for rel, dev in list(self.saved_io_max.items()):
            if _release_io_max_one(rel, dev):
                self.saved_io_max.pop(rel, None)
                changed = True
        if changed:
            self.persist()
        self.io_max_failed.clear()
        return

    def _apply_hypr_opt(self, opt, want):
        if opt not in FRAME_GUARD_ALLOWED_OPTS:
            return False
        live = hypr_get_option_str(opt)
        if live is None:
            return False
        rec = self.saved_hypr_opts.get(opt)
        ours = rec is not None and live == rec[1]
        if not ours and rec is not None:
            self.saved_hypr_opts.pop(opt, None)
            self.persist()
        if ours and live == want:
            return True
        if not ours and live == want:
            return True
        prev = self.saved_hypr_opts.get(opt)
        orig = prev[0] if prev is not None else live
        self.saved_hypr_opts[opt] = (orig, want)
        if not self.persist():
            if prev is not None:
                self.saved_hypr_opts[opt] = prev
            else:
                self.saved_hypr_opts.pop(opt, None)
            return False
        if hypr_keyword(opt, want):
            return True
        if prev is not None:
            self.saved_hypr_opts[opt] = prev
        else:
            self.saved_hypr_opts.pop(opt, None)
        self.persist()
        return False

    def _restore_hypr_opts(self, opts):
        subset = {k: self.saved_hypr_opts[k] for k in opts if k in self.saved_hypr_opts}
        if not subset:
            return True
        _, rem = _release_hypr_opts(subset)
        changed = False
        for k in subset:
            if k not in rem:
                self.saved_hypr_opts.pop(k, None)
                changed = True
        if changed:
            self.persist()
        return not rem

    def _update_frame_guard(self, enabled, under_load, now, reason=None, calm=True):
        if not enabled:
            self.frame_guard_active = False
            self.frame_guard_calm_since = None
            self.frame_guard_reason = None
            if self.saved_hypr_opts:
                self._restore_hypr_opts(list(self.saved_hypr_opts.keys()))
            return
        self._apply_hypr_opt(FRAME_GUARD_SCANOUT_OPT, "1")
        if under_load:
            self.frame_guard_calm_since = None
            any_ok = False
            for opt in FRAME_GUARD_LOAD_OPTS:
                if self._apply_hypr_opt(opt, "0"):
                    any_ok = True
            if reason is None:
                reason = ("cpu busy" if self.cpu_busy
                          else (self.level if self.level != "calm"
                                else "io psi %.0f%%" % self.io_psi_some10))
            if any_ok and not self.frame_guard_active:
                self.frame_guard_active = True
                self.frame_guard_reason = reason    # why it switched on, kept until released
                push_gov_event(self.events, "frame_guard", "Hyprland", 0, reason)
            elif self.frame_guard_active and self.frame_guard_reason is None:
                self.frame_guard_reason = reason
        else:
            if not calm:
                self.frame_guard_calm_since = None  # not loaded, not calm either: hold
            elif self.frame_guard_active or any(o in self.saved_hypr_opts for o in FRAME_GUARD_LOAD_OPTS):
                if self.frame_guard_calm_since is None:
                    self.frame_guard_calm_since = now
                elif now - self.frame_guard_calm_since >= FRAME_GUARD_CALM_RESTORE_S:
                    if self._restore_hypr_opts(FRAME_GUARD_LOAD_OPTS):
                        self.frame_guard_active = False
                        self.frame_guard_calm_since = None
                        self.frame_guard_reason = None
            elif not self.frame_guard_active:
                self.frame_guard_reason = None

    def _restore_power_profile(self):
        if self.saved_power_profile is None:
            self.focus_boost_active = False
            self.focus_boost_calm_since = None
            return True
        _, rem = _release_power_profile(self.saved_power_profile)
        if rem is None:
            self.saved_power_profile = None
            self.focus_boost_active = False
            self.focus_boost_calm_since = None
            self.power_checked = None
            self.persist()
            return True
        return False

    def _update_focus_boost(self, enabled, cpu_busy, now):
        if not enabled:
            self._restore_power_profile()
            self.focus_boost_calm_since = None
            return
        if not is_ac_power():
            self._restore_power_profile()
            self.focus_boost_calm_since = None
            return
        if cpu_busy:
            self.focus_boost_calm_since = None
            if self.saved_power_profile is not None:
                self.focus_boost_active = True
            elif self.power_checked is None or (now - self.power_checked) >= POWER_RECHECK_S:
                self.power_checked = now
                cur = power_profile_get()
                if cur == "balanced":
                    self.saved_power_profile = ("balanced", "performance")
                    if self.persist():
                        _write_persistent_power_orig("balanced")
                        if power_profile_set("performance"):
                            self.focus_boost_active = True
                            push_gov_event(self.events, "focus_boost", "system", 0, "AC + cpu busy")
                        else:
                            self.saved_power_profile = None
                            _clear_persistent_power_orig()
                            self.persist()
                    else:
                        self.saved_power_profile = None
        else:
            if self.saved_power_profile is not None or self.focus_boost_active:
                if self.focus_boost_calm_since is None:
                    self.focus_boost_calm_since = now
                elif now - self.focus_boost_calm_since >= FOCUS_BOOST_CALM_RESTORE_S:
                    self._restore_power_profile()

    def full_tick(self, lvl, now, p=None, mode="auto", free_swp=None, proactive_swp=None,
                  reclaim_on=True, app_nap_on=True, io_qos_on=True, timerslack_on=True,
                  focus_boost_on=False):
        p = p if p is not None else self.profile
        free_swp = swap_free_mb() if free_swp is None else free_swp
        if proactive_swp is None:
            zt, zf = zram_stats()
            proactive_swp = proactive_swap_free_mb(p.total_mb, zt, zf)
        fc_guard, cpu_busy = self.fc_guard, self.cpu_busy
        scx_on = sched_ext_active()
        rules = mem_rules()
        focus, fcomm = self.note_focus(now)
        desk = desktop(focus, fcomm, True)
        sess_io_psi = cg_io_psi(user_root() + "/session.slice")
        fcg = proc_cgroup(focus) if focus else None
        foc_io_psi = cg_io_psi(fcg[0]) if fcg else None
        self.cap_io_psi = victim_io_psi(sess_io_psi, foc_io_psi, self.io_psi_some10)
        ecore = ecore_uclamp_pct()
        ours_frozen = set(marker_units())
        limited, cands, live = [], [], set()
        targets, idle_targets, slack_targets, io_targets, demoted = {}, set(), {}, {}, []
        io_max_targets = {}
        biggest_hog = None
        budget = 0 if not reclaim_on else (BUDGET_CALM_FILECACHE if fc_guard else p.budget(lvl))
        for rel in gov_leaves():
            pids = unit_procs(rel)
            if not pids:
                continue
            live.add(rel)
            comms = [comm(x) for x in pids]
            cls, _, app_focused = leaf_facts(desk, rel, pids, comms)
            vis = app_visible(desk, pids, comms)
            rule = leaf_rule(comms, rules)
            br_el = is_browser_or_electron(comms, unit_of(rel))
            stat = read_scope_stat(rel)
            ls = self.scope_loop.setdefault(rel, ScopeLoopState())
            ls.observe(stat, now)
            if app_focused and stat["active_anon"] > 0:
                ls.working_set_bytes = stat["active_anon"]
            if app_focused:
                self.last_focus[rel] = now
                if not (cls == "helper" and lvl == "critical"):
                    self.idle_reclaimed.pop(rel, None)
            if cg_frozen(rel) or unit_of(rel) in ours_frozen:
                continue
            cur = cg_int(rel, "memory.current") or 0
            lbl = gov_label(rel, pids)
            if not app_focused and cls != "protected" and rule != "pin" and cur >= p.min_leaf_bytes():
                if biggest_hog is None or cur > biggest_hog[0]:
                    biggest_hog = (cur, lbl)
            since = max([self.last_focus.get(rel, self.started)]
                        + [self.focus_comm[c] for c in comms if c in self.focus_comm])
            idle = now - since
            exempt_nap = rule == "pin" or any(c in EXCLUDE_COMMS for c in comms)

            if io_qos_on:
                io_mb_s = wb_mb_s = 0.0
                cur_io, cur_wb = scope_io_rw_bytes(rel, pids)
                if cur_io is not None:
                    prev_io = self.io_bytes_prev.get(rel)
                    if prev_io is not None:
                        io_mb_s = io_rate_mb_s(prev_io[0], cur_io, now - prev_io[1])
                        if len(prev_io) > 2 and prev_io[2] is not None and cur_wb is not None:
                            wb_mb_s = io_rate_mb_s(prev_io[2], cur_wb, now - prev_io[1])
                    self.io_bytes_prev[rel] = (cur_io, now, cur_wb)
                whot = self.io_whot_ticks.get(rel, 0) + 1 if wb_mb_s >= IO_HAMMER_MB_S else 0
                self.io_whot_ticks[rel] = whot
                if not desk["blind"]:
                    io_reason = io_qos_should_idle(cls, lvl, app_focused, vis, exempt_nap, io_mb_s, self.io_psi_some10)
                    if io_reason is not None:
                        io_targets[rel] = (lbl, pids, io_mb_s, io_reason)

            if desk["blind"] or scx_on or (not app_nap_on and not focus_boost_on):
                qos = QOS_NONE
            elif not app_nap_on and focus_boost_on:
                qos = (CPU_WEIGHT_FOREGROUND_BOOST, None) if (cls == "foreground" and (lvl != "calm" or cpu_busy)) else QOS_NONE
            else:
                facts = qos_facts(app_focused, vis, exempt_nap, int(idle))
                qos = gov_qos_policy(cls, lvl, cpu_busy, facts, p, mode, ecore, focus_boost=focus_boost_on)
            targets[rel] = qos
            if qos[0] is not None and qos[0] < 100:
                demoted.append((rel, pids))

            if not desk["blind"] and app_nap_on and not scx_on and not exempt_nap and not app_focused and not vis:
                if ((cls == "batch" and lvl == "critical")
                        or (qos[0] == CPU_WEIGHT_NAPPED
                            and idle >= (p.idle_critical_s * 2 if lvl == "critical" else p.idle_elevated_s * 2))):
                    idle_targets.add(rel)

            if not desk["blind"] and timerslack_on and not exempt_nap and not app_focused and not vis:
                want_slack = None
                if qos[0] == CPU_WEIGHT_NAPPED or (br_el and lvl == "critical"):
                    want_slack = TIMERSLACK_NAPPED_NS
                elif br_el and lvl == "elevated" and idle >= min(p.idle_elevated_s // 3, 20):
                    want_slack = TIMERSLACK_ELEVATED_NS
                if want_slack is not None:
                    for pid_i in pids:
                        slack_targets[pid_i] = want_slack

            high = cg_int(rel, "memory.high")
            psi = cg_self_psi(rel)
            rec = self.saved.get(rel)
            ours = rec is not None and high == rec[1]
            if not ours and self.saved.pop(rel, None) is not None:
                self.persist()
            if high is not None and not ours:
                continue
            if fc_guard:
                if rule == "pin" or (vis and not app_focused and rule != "eager"):
                    squeeze, rp = False, None
                else:
                    squeeze, rp = False, calm_filecache_reclaim(cls, app_focused, p)
            else:
                squeeze, rp = gov_policy_v2(cls, lvl, app_focused, vis, br_el, rule, stat["inactive_anon"], p)
            if rp is not None and not desk["blind"]:
                if idle >= rp["min_idle_s"]:
                    cands.append((rel, lbl, cur, psi, idle, mru_rank(desk, pids, comms),
                                  stat, app_focused and br_el, rule == "eager", rp))
            squeeze = squeeze and not desk["blind"]
            if not squeeze and not ours:
                continue
            if ours and (rule == "pin" or cls in ("foreground", "interactive", "helper", "protected")):
                action = ("release",)
            else:
                action = gov_next_high_v2(cur, high, lvl, squeeze, psi, self.peak(rel, cur, now), stat, p)
            if action[0] == "keep":
                if high is not None:
                    limited.append((unit_of(rel), lbl, cur, high))
            elif action[0] == "set":
                v = action[1] & ~(64 * 1024 - 1)
                prev = self.saved.get(rel)
                self.saved[rel] = (prev[0] if prev is not None else "max", v)
                if not self.persist():
                    if prev is not None:
                        self.saved[rel] = prev
                    else:
                        self.saved.pop(rel, None)
                    if ours and high is not None:
                        limited.append((unit_of(rel), lbl, cur, high))
                    continue
                if not ours:
                    sys.stderr.write("governor: limiting %s (%s, %d MB) at %d MB [%s]\n"
                                     % (lbl, unit_of(rel), cur // MIB, v // MIB, lvl))
                    push_gov_event(self.events, "throttle", lbl, v // MIB, lvl)
                if cg_write(rel, "memory.high", str(v)):
                    limited.append((unit_of(rel), lbl, cur, v))
                else:
                    if prev is not None:
                        self.saved[rel] = prev
                    else:
                        self.saved.pop(rel, None)
                    self.persist()
                    if ours and high is not None:
                        limited.append((unit_of(rel), lbl, cur, high))
            else:
                orig = rec[0] if ours else "max"
                if cg_write(rel, "memory.high", orig):
                    self.saved.pop(rel, None)
                    self.persist()
                    sys.stderr.write("governor: released %s (%s)\n" % (lbl, unit_of(rel)))
                elif high is not None:
                    limited.append((unit_of(rel), lbl, cur, high))
        plan = {} if scx_on else plan_cpu_weights(targets, user_root() + "/app.slice")
        applied = self._apply_qos_plan(plan, idle_targets)
        self._apply_timerslack(slack_targets if timerslack_on else {})
        self._apply_io_qos(io_targets if io_qos_on else {}, io_max_targets if io_qos_on else {})
        if not io_qos_on and self.saved_io_ctrl:
            self._release_io_controller()
        napped = []
        for rel, pids in demoted:
            w = targets[rel][0]
            for node, (aw, uclamp) in sorted(applied.items()):
                if aw == w and (rel == node or rel.startswith(node + "/")):
                    napped.append((unit_of(rel), gov_label(rel, pids), w, uclamp))
                    break
        for d in (self.saved, self.last_focus, self.idle_reclaimed, self.recent_peak, self.scope_loop,
                  self.io_bytes_prev, self.io_whot_ticks):
            for k in [k for k in d if k not in live]:
                del d[k]
        for d in (self.saved_cpu, self.saved_cpu_idle, self.saved_uclamp, self.saved_io_prio, self.saved_io_max):
            for k in [k for k in d if cg_exists(k) is False]:
                del d[k]
        self.io_idle_scopes.intersection_update(live)
        self.saved_ctrl = {k for k in self.saved_ctrl if cg_exists(k) is not False}
        self.saved_io_ctrl = {k for k in self.saved_io_ctrl if cg_exists(k) is not False}
        cands.sort(key=lambda c: (c[9]["prio"], -(int(c[4]) // 60), -c[5], -max(c[6]["inactive_anon"], c[2] // 4)))
        for rel, lbl, cur, psi, idle, _, stat, foc_br, eager, rp in cands:
            if budget <= 0:
                break
            ls = self.scope_loop.get(rel)
            if ls and (now < ls.backoff_until or (now < ls.incomp_until and lvl != "critical")):
                continue
            avail_swp = free_swp if lvl == "critical" else proactive_swp
            if not reclaim_possible(rp["swappiness"], avail_swp):
                if lvl != "calm" and not foc_br and stat["inactive_file"] >= 64 * MIB:
                    fchunk = min(stat["inactive_file"] // 2, RECLAIM_CHUNK_ELEVATED, budget)
                    if fchunk >= 8 * MIB:
                        freed = cg_reclaim_file_only(rel, fchunk)
                        if freed >= MIB:
                            push_gov_event(self.events, "filecache", lbl, freed // MIB, "zram full")
                        budget -= fchunk
                continue
            done = self.idle_reclaimed.get(rel, 0)
            cap_base = (p.idle_cap(cur, lvl) * 3 // 2) if eager else p.idle_cap(cur, lvl)
            left = min(max(cap_base - done, 0), budget) if rp["per_idle_cap"] else budget
            base_chunk = gov_reclaim_chunk(cur, psi, left, lvl, rp["gentle"], p)
            chunk = ls.bound_chunk(base_chunk, stat, lvl, foc_br, left) if ls else base_chunk
            if not chunk:
                continue
            z_before = zram_mm_bytes()
            _, swapped = cg_reclaim_stats(rel, chunk, rp["swappiness"])
            z_after = zram_mm_bytes()
            after_stat = read_scope_stat(rel)
            self.scope_loop.setdefault(rel, ScopeLoopState()).on_reclaim_result(
                stat, after_stat, z_before, z_after, swapped, now)
            self.reclaimed += swapped
            if swapped >= 4 * MIB:
                reason = "cold tabs" if foc_br else (("idle %dm" % (int(idle) // 60)) if idle >= 60 else lvl)
                push_gov_event(self.events, "compress", lbl, swapped // MIB, reason)
            if rp["per_idle_cap"]:
                self.idle_reclaimed[rel] = done + chunk
            budget -= chunk
        hog_name = biggest_hog[1] if biggest_hog else ""
        disk_swp = disk_swap_used_mb()
        comp = comp_stats()
        zram_full = bool(comp and comp["kind"] == "zram" and comp["cap_mb"] > 0 and comp["free_mb"] <= 64)
        tte = self.holt.tte_critical_s(p)
        if (zram_full and (disk_swp >= 256 or lvl != "calm")) or (disk_swp >= 1024 and lvl == "critical"):
            self.nudge = {"kind": "zram_full", "mb": disk_swp, "app": cap_str(hog_name)}
        elif tte is not None and tte < 15.0 and self.holt.trend_mb_s < -64.0:
            self.nudge = {"kind": "runway", "secs": max(1, int(round(tte))), "app": cap_str(hog_name)}
        else:
            self.nudge = None
        self.write_status(limited, napped)


def sweep_focus(fstate):
    """What the sweep may touch given the focus: (True, pid) = everything but
    that pid's leaf; (True, None) = empty workspace, nothing to exclude;
    (False, None) = compositor unknown, touch nothing."""
    if fstate is FOCUS_UNKNOWN:
        return False, None
    return True, (fstate or None)


def sweep_passes(cands, budget, min_leaf, deadline, reclaim, clock=time.monotonic):
    """Up to four passes over [rel, cur] candidates. The budget is charged
    with each REQUESTED chunk, the bytes credited per chunk are capped at the
    chunk, and the deadline is checked before every write. Returns
    (requested, reclaimed, leaves touched)."""
    requested = total = 0
    touched = set()
    stop = False
    for _ in range(4):
        progress = False
        for c in cands:
            if clock() >= deadline or budget <= 0:
                stop = True
                break
            if c[1] < min_leaf:
                continue
            chunk = min(SWEEP_CHUNK, c[1] // 2, budget)
            if chunk <= 0:
                continue
            budget = max(budget - chunk, 0)
            requested += chunk
            freed = min(reclaim(c[0], chunk) or 0, chunk)
            if not freed:
                c[1] = 0        # nothing left to give: skip it next pass
                continue
            progress = True
            touched.add(c[0])
            c[1] = max(c[1] - freed, 0)
            total += freed
        if stop or not progress:
            break
    return requested, total, len(touched)


def reclaim_sweep(aggressive):
    """Reclaim-before-freeze (see governor.rs reclaim_sweep): cold pages of
    every unfocused leaf to zram now, largest first, bounded chunks, 1.5 s
    deadline from the very start, the profile's byte budget charged with what
    is asked of the kernel. Nothing when the compositor did not answer (an
    empty workspace is fine: no focus to keep)."""
    deadline = time.monotonic() + SWEEP_DEADLINE
    p = MemProfile.current()
    before = mem_info()[1]
    res = {"requested_mb": 0, "reclaimed_mb": 0, "avail_before_mb": before,
           "avail_after_mb": before, "scopes": 0}
    desk = desktop()
    ok, focus = sweep_focus(desk["fstate"])
    if not ok:
        return res
    rules = mem_rules()
    cands = []
    for rel in gov_leaves():
        if time.monotonic() >= deadline:
            break
        pids = unit_procs(rel)
        if not pids or (focus and focus in pids):
            continue
        comms = [comm(x) for x in pids]
        if leaf_rule(comms, rules) == "pin":
            continue
        cls = leaf_facts(desk, rel, pids, comms)[0]
        cur = cg_int(rel, "memory.current") or 0
        if cur >= p.min_leaf_bytes() and sweep_eligible(cls, aggressive):
            cands.append([rel, cur])
    cands.sort(key=lambda c: -c[1])
    requested, total, touched = sweep_passes(
        cands, p.sweep_budget_bytes(), p.min_leaf_bytes(), deadline,
        lambda rel, chunk: cg_reclaim(rel, chunk, SWAPPINESS_CRITICAL))
    res["requested_mb"] = requested // MIB
    res["reclaimed_mb"] = total // MIB
    res["scopes"] = touched
    res["avail_after_mb"] = mem_info()[1]
    return res


def cmd_reclaim():
    out(reclaim_sweep(True))


def cmd_governor_explain():
    m = "off" if (pref_num("disableOptimizations", 0.0) > 0 or pref_num("governor", 1.0) <= 0) else pref_str("governorProfile", "auto")
    if m not in ("auto", "proactive", "conservative", "off"):
        m = "auto"
    swp = vm_swappiness()
    free_swp = swap_free_mb()
    p = MemProfile.current().tuned(m, swp, free_swp)
    # What the watch daemon last saw (rates need two readings over time).
    st = gov_state()
    print("mode: %s  %s" % (m, p.summary()))
    if swappiness_max_supported():
        anon = "swappiness=max (or untested)"
    elif swappiness_supported():
        anon = "swappiness=200 (this kernel has no `max`)"
    else:
        anon = "unsupported by this kernel"
    print("anonymous-only reclaim: %s  swap free: %d MB  file cache: %d MB" % (anon, free_swp, file_cache_mb()))
    th = refault_thresholds(m)
    if th is None:
        print("refault guard: never runs in this profile")
    else:
        rate = st.get("refault_mb_s")
        rate = float(rate) if isinstance(rate, (int, float)) and not isinstance(rate, bool) else 0.0
        print("refault guard: %s (%.1f MiB/s of file cache read back; on >= %g, off < %g; "
              "needs vm.swappiness <= 10 and >= 1024 MB of free swap)"
              % ("active" if st.get("filecache_guard") is True else "idle", rate, th[0], th[1]))
    ecore = ecore_uclamp_pct()
    print("cpu qos: %s without memory pressure (cpu pressure now %.0f%%)  efficiency-core uclamp: %s"
          % ("on" if st.get("cpu_busy") is True else "off", cpu_psi_some(),
             ("%d%%" % ecore) if ecore is not None else "homogeneous CPUs"))
    blk_dev, blk_sched = read_root_block_io()
    print("root disk: %s  scheduler: %s  io.max caps: %d  io delegated: %s  sched_ext: %s"
          % (blk_dev or "unknown", blk_sched or "-", len(_load_saved_io_max(st)),
             "no (retired)", read_sched_ext_ops() or "off"))
    root = user_root() + "/"

    def short(k):
        return k[len(root):] if k.startswith(root) else k

    for k, (orig, wrote) in sorted(_gov_load_saved_u64(st, "saved_cpu", "100").items()):
        print("  cpu.weight %d (was %s) on %s" % (wrote, orig, short(k)))
    for k in sorted(_gov_load_saved_ctrl(st)):
        print("  cpu controller switched on in %s" % short(k))
    for k in sorted(_load_saved_io_ctrl(st)):
        print("  io controller switched on in %s" % short(k))
    desk = desktop()
    print("windowed comms: %s  focused: %s %s%s" % (sorted(desk["windowed_comms"]), desk["focus"],
                                                    desk["fcomm"],
                                                    "  [BLIND: no compositor answer]" if desk["blind"] else ""))
    targets = {}
    for rel in gov_leaves():
        pids = unit_procs(rel)
        if not pids:
            continue
        cur = cg_int(rel, "memory.current") or 0
        comms = [comm(x) for x in pids]
        cls, focus_pid, app_focused = leaf_facts(desk, rel, pids, comms)
        if not desk["blind"] and not cg_frozen(rel):
            facts = qos_facts(app_focused, app_visible(desk, pids, comms),
                              any(c in EXCLUDE_COMMS for c in comms), 1 << 62)
            targets[rel] = gov_qos_policy(cls, "elevated", True, facts, p, m, ecore)
        if cur < 64 * MIB:
            continue
        why = []
        if focus_pid:
            why.append("focused pid")
        elif app_focused:
            why.append("app focused (%r)" % desk["fcomm"])
        if any(x in desk["windowed"] for x in pids):
            why.append("window pid")
        if app_visible(desk, pids, comms):
            why.append("on screen")
        for label, group in (("window comm", desk["windowed_comms"]), ("protected comm", PROTECT_COMMS),
                             ("build comm", BUILD_COMMS)):
            hit = next((c for c in comms if c in group), None)
            if hit:
                why.append("%s %r" % (label, hit))
        if _worker_unit(unit_of(rel)):
            why.append("worker unit")
        high = read_trim(CGROOT + rel + "/memory.high") or ""
        weight = cg_int(rel, "cpu.weight") or 100
        uclamp = read_trim(CGROOT + rel + "/cpu.uclamp.max") or "max"
        print("%6d MB  %-11s high=%-10s cpu=%-4d uclamp=%-6s %s  [%s]"
              % (cur // MIB, cls.capitalize(), high, weight, uclamp, unit_of(rel),
                 ", ".join(why)))
    # Where the CPU weights would go (nothing is written here).
    app_slice = user_root() + "/app.slice"
    plan = plan_cpu_weights(targets, app_slice)
    if plan:
        print("cpu plan under memory pressure (apps with no window on screen taken as idle):")
    for node, (w, uclamp) in sorted(plan.items()):
        parent = _parent_of(node)
        if cg_int(node, "cpu.weight") is not None:
            how = ""
        elif ((parent == app_slice or parent.startswith(app_slice + "/"))
              and has_controller(parent, "cgroup.controllers", "cpu")):
            how = "  [the cpu controller would be switched on in its slice]"
        else:
            how = "  [no cpu controller there: skipped]"
        print("  cpu.weight %d%s on %s%s" % (w, (" uclamp %d%%" % uclamp) if uclamp is not None else "",
                                           short(node), how))


# ---------- watch: the pressure safety net ----------

_children = []


def notify(name, title, body):
    import subprocess
    try:
        return subprocess.Popen(["python3", "-I", "-S",
                                 os.path.join(os.path.dirname(__file__), "pause-notification.py"),
                                 name, title, body], stdin=subprocess.PIPE,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                close_fds=True)
    except OSError:
        return None


def reap():
    for p, deadline in list(_children):
        if p.poll() is not None:
            _children.remove((p, deadline))
        elif time.monotonic() > deadline:
            p.kill()


def notify_text(name, mb):
    lang = os.environ.get("LANGUAGE") or os.environ.get("LANG") or "en"
    if lang.replace(":", ".").replace("_", ".").split(".")[0] == "es":
        return ("%s pausada automáticamente (%d MB)" % (name, mb),
                "Se reanudará automáticamente cuando los recursos estén estables; también puedes reanudarla desde el Administrador de tareas.")
    return ("%s auto-paused (%d MB)" % (name, mb),
            "It will resume automatically once resources are stable; you can also resume it from the Task Manager.")


class Recovery:
    """One app per 30 continuously healthy seconds, using monotonic time."""
    def __init__(self):
        self.since = None

    def ready(self, now, healthy):
        if not healthy:
            self.since = None
            return False
        if self.since is None:
            self.since = now
        if now - self.since < 30.0:
            return False
        self.since = now
        return True


def pick_resume_index(sizes_mb, avail_mb, crit_mb, total_mb):
    headroom = max(0, avail_mb - crit_mb)
    max_need = max(total_mb // 4, 256)
    best_i = None
    best_mb = None
    for i, mb in enumerate(sizes_mb):
        need = max(min((mb * 5) // 4, max_need), 256)
        if headroom >= need and (best_mb is None or mb < best_mb):
            best_i = i
            best_mb = mb
    return best_i


def recovery_healthy(total, pct, some, full, cpu, cpu_max, crit_avail, recover):
    return (total > 0 and pct > max(recover, crit_avail * 1.5)
            and some < 10.0 and full < 1.0
            and (cpu_max <= 0 or cpu < max(cpu_max - 10.0, 0.0)))


class AutoPause:
    def __init__(self, name, mb, before, after, after_marker=None):
        self.name, self.mb = name, mb
        self.notification = None
        self.pids = [p for p in after[0] if p not in before[0]]
        self.scopes = [s for s in after[1] if s not in before[1]]
        am = after_marker if isinstance(after_marker, dict) else {}
        self.scope_gen = {cg: am.get("scope_gen", {}).get(cg) for cg in self.scopes
                          if cg in am.get("scope_gen", {})}
        self.pid_gen = {p[0]: am.get("pid_gen", {}).get(p[0]) for p in self.pids
                        if p[0] in am.get("pid_gen", {})}

    def close_notification(self):
        if self.notification is not None:
            self.notification.stdin.close()
            _children.append((self.notification, time.monotonic() + 6))
            self.notification = None

    def prune(self):
        """Still ours to resume? Cleared entries (resumed or gone) leave;
        Active and Unknown (unreadable right now, its marker kept too) stay,
        so a transient read failure never forgets a paused app."""
        # Externally resumed or vanished entries leave frozen.json first.
        reconcile_markers()
        active = prune_owned(self, marker_load_opt(), scope_seen, pid_seen)
        if not active:
            self.close_notification()
        return active

    def resume(self):
        # Resume only the exact stops we still own (matching both presence and
        # pause generation in the freshly loaded marker), giving each scope
        # its own memory.high back first; under the state lock.
        try:
            with state_lock():
                m = marker_load_opt()
                if m is None:
                    return False
                snap = (list(self.scopes), list(self.pids), dict(self.scope_gen), dict(self.pid_gen))
                scopes, pids = resume_owned(self, m, lambda cg: thaw_scope_confirmed(cg, m), cont_pid_confirmed)
                if scopes or pids:
                    def drop(mm):
                        mm["scopes"] = [cg for cg in mm["scopes"]
                                        if not (cg in scopes and mm.get("scope_gen", {}).get(cg) == snap[2].get(cg))]
                        mm["pids"] = [x for x in mm["pids"]
                                      if not (x in pids and mm.get("pid_gen", {}).get(x[0]) == snap[3].get(x[0]))]
                    if marker_update(drop) is None:
                        self.scopes, self.pids, self.scope_gen, self.pid_gen = snap
                        return False
        except LockUnavailable:
            return False
        done = not (self.pids or self.scopes)
        if done:
            self.close_notification()
        return done


def intersect_owned(owned, current):
    """Keep on `owned` only entries still present in `current` with the SAME
    pause generation (entries already thawed, or thawed and manually re-frozen
    later, are dropped from `owned` without touching them)."""
    cur_sg = current.get("scope_gen", {})
    cur_pg = current.get("pid_gen", {})
    own_sg = getattr(owned, "scope_gen", {})
    own_pg = getattr(owned, "pid_gen", {})
    cur_pids = [tuple(y) for y in current["pids"]]
    owned.scopes = [cg for cg in owned.scopes
                    if cg in current["scopes"] and own_sg.get(cg) == cur_sg.get(cg)]
    owned.pids = [x for x in owned.pids
                  if tuple(x) in cur_pids and own_pg.get(x[0]) == cur_pg.get(x[0])]
    if hasattr(owned, "scope_gen"):
        owned.scope_gen = {cg: g for cg, g in own_sg.items() if cg in owned.scopes}
    if hasattr(owned, "pid_gen"):
        pid_set = {p for p, _ in owned.pids}
        owned.pid_gen = {p: g for p, g in own_pg.items() if p in pid_set}
    return list(owned.scopes), list(owned.pids)


def resume_owned(owned, current, thaw, cont):
    """Intersect ownership with `current` (checking generation) BEFORE calling
    thaw/cont so already-thawed or manually re-frozen targets are untouched."""
    act_scopes, act_pids = intersect_owned(owned, current)
    scopes, pids = release_marked(act_pids, act_scopes, thaw, cont)
    owned.scopes = [cg for cg in owned.scopes if cg not in scopes]
    owned.pids = [x for x in owned.pids if x not in pids]
    if hasattr(owned, "scope_gen"):
        owned.scope_gen = {cg: g for cg, g in owned.scope_gen.items() if cg in owned.scopes}
    if hasattr(owned, "pid_gen"):
        pid_set = {p for p, _ in owned.pids}
        owned.pid_gen = {p: g for p, g in owned.pid_gen.items() if p in pid_set}
    return scopes, pids


def prune_owned(owned, marker, scope, pid):
    """Drop from `owned` (.pids/.scopes) only what is Cleared: gone from
    frozen.json, replaced by a newer pause generation, or the kernel confirms
    it gone / running. marker None (unreadable) keeps everything."""
    if marker is not None:
        intersect_owned(owned, marker)
        owned.pids = [x for x in owned.pids if pid(x[0], x[1]) in (SEEN_STOPPED, SEEN_UNKNOWN)]
        owned.scopes = [cg for cg in owned.scopes if scope(cg) in (SEEN_STOPPED, SEEN_UNKNOWN)]
        if hasattr(owned, "scope_gen"):
            owned.scope_gen = {cg: g for cg, g in owned.scope_gen.items() if cg in owned.scopes}
        if hasattr(owned, "pid_gen"):
            pid_set = {p for p, _ in owned.pids}
            owned.pid_gen = {p: g for p, g in owned.pid_gen.items() if p in pid_set}
    return bool(owned.pids or owned.scopes)


def affected_set(family, scopes):
    """Everything one auto-freeze would stop: the family plus every member of
    each scope it freezes ([(cg, pids or None)]). complete=False when some
    scope's members could not be read."""
    a = {"pids": set(family), "scopes": [], "complete": True}
    for cg, procs in scopes:
        a["scopes"].append(cg)
        if procs is None:
            a["complete"] = False
        else:
            a["pids"].update(procs)
    return a


def veto_facts(fstate, focus_cg, windowed, marked_pids, marked_scopes, markers_ok=True):
    """What the auto-freeze veto is decided on (windowed None: the compositor
    did not answer)."""
    return {"focus": fstate, "focus_cg": focus_cg, "windowed": windowed,
            "markers_ok": markers_ok,
            "marked_pids": list(marked_pids), "marked_scopes": list(marked_scopes)}


def candidate_veto(cand_comm, aff, comm_of, shell_of, facts, frozen_scope, cg_of=None):
    """Why this candidate must not be auto-frozen (None = it may be)."""
    fstate = facts["focus"]
    if fstate is FOCUS_UNKNOWN:
        return "focus unknown"
    windowed = facts["windowed"]
    if windowed is None:
        return "windows unknown"
    if not facts.get("markers_ok", True):
        return "markers unreadable"
    if not aff["complete"]:
        return "scope membership unreadable"
    fcg = facts["focus_cg"]
    if fcg is not None and any(cg_within(fcg, cg) for cg in aff["scopes"]):
        return "holds the focused scope"
    if fstate and fstate in aff["pids"]:
        return "holds the focused window"
    for p in sorted(aff["pids"]):
        c = comm_of(p)
        if c in PROTECT_COMMS or c in EXCLUDE_COMMS or shell_of(p):
            return "holds a protected process"
        if p in windowed and c != cand_comm:
            return "shares a scope with another app's window"

    def scope_already(cg):
        return any(cg_overlaps(cg, ms) for ms in facts["marked_scopes"]) or frozen_scope(cg)

    if (any(p in facts["marked_pids"] or (cg_of is not None and (lambda c: c is not None and scope_already(c))(cg_of(p)))
            for p in aff["pids"])
            or any(scope_already(cg) for cg in aff["scopes"])):
        return "already frozen"
    return None


def live_veto_facts():
    """Fresh facts straight from the compositor and frozen.json."""
    fstate = focus_state()
    raw = hypr_query("clients")
    windowed = all_client_pids_from(raw) if raw is not None else None
    m = marker_load_opt()
    fcg = proc_cgroup(fstate) if fstate else None
    if m is None:
        return veto_facts(fstate, fcg[0] if fcg else None, windowed, [], [], markers_ok=False)
    return veto_facts(fstate, fcg[0] if fcg else None, windowed,
                      [p for p, s in m["pids"] if start_time(p) == s], m["scopes"], markers_ok=True)


def final_veto(name, family, scopes, facts, safe, members, comm_of, shell_of, frozen_scope, cg_of=None):
    """The last veto, right before freezing (under the state lock, after the
    ANR IPC): every scope still safe on a fresh read of its whole subtree,
    and the full veto passing on fresh facts."""
    if any(not safe(cg, u) for cg, u in scopes):
        return "scope no longer safe to freeze"
    aff = affected_set(family, [(cg, members(cg)) for cg, _ in scopes])
    return candidate_veto(name, aff, comm_of, shell_of, facts, frozen_scope, cg_of=cg_of)


FREEZE_DEFERRED = "deferred"


def freeze_biggest(skip):
    """Biggest candidate whose COMPLETE affected set (family + every process
    of every scope subtree it would freeze) holds no focused, protected,
    other-app or already-frozen process; the whole veto runs again on fresh
    facts after the ANR IPC, right before the freeze, under the state lock.
    FREEZE_DEFERRED when the compositor did not say what has the focus (or
    which windows exist); None when nothing may be frozen."""
    fstate = focus_state()
    if fstate is FOCUS_UNKNOWN:
        return FREEZE_DEFERRED
    raw = hypr_query("clients")
    if raw is None:
        return FREEZE_DEFERRED
    all_win_pids = all_client_pids_from(raw)
    if all_win_pids is None:
        return FREEZE_DEFERRED
    m_init = marker_load_opt()
    if m_init is None:
        return FREEZE_DEFERRED
    by_pid = group_by_pid(parse_wins(raw, monitors()))
    marks = [p for p, s in m_init["pids"] if start_time(p) == s]
    fcg = proc_cgroup(fstate) if fstate else None
    facts = veto_facts(fstate, fcg[0] if fcg else None, all_win_pids, marks, m_init["scopes"], markers_ok=True)
    best = None
    seen = set()
    global_drm = global_drm_per_pid_kb()
    rules = mem_rules()

    def consider(name, family, need_scope):
        nonlocal best
        if name in skip or rules.get(name) == "pin" or name in seen:
            return
        seen.add(name)
        drm_kb = drm_family_kb(family, global_drm)
        # Emergency OOM freeze path: rank by reclaimable memory (excluding
        # pinned UMA GPU allocations that freezing cannot free).
        rss_sum = sum(rss_kb(p) for p in family)
        shmem_sum = sum(shmem_kb(p) for p in family)
        kb = max(0, rss_sum - min(shmem_sum, drm_kb))
        if kb < MIN_FREEZE_MB * 1024 or any(pid_stopped(p) for p in family):
            return
        scopes = family_scopes(family)
        if need_scope and not scopes:
            return
        family = filter_family_for_scopes(family, scopes)
        aff = affected_set(family, [(cg, scope_all_procs(cg)) for cg, _ in scopes])
        if scope_has_fuse(aff["pids"]):
            sys.stderr.write("watch: not auto-freezing %s: holds /dev/fuse mount\n" % name)
            return
        why = candidate_veto(name, aff, comm, is_shell_process, facts, scope_frozen,
                             cg_of=lambda p: (proc_cgroup(p) or (None,))[0])
        if why:
            if kb >= 512 * 1024:
                sys.stderr.write("watch: not auto-freezing %s: %s\n" % (name, why))
            return
        if best is None or kb // 1024 > best["mb"]:
            best = {"name": name, "mb": kb // 1024, "aff": aff["pids"],
                    "family": family, "scopes": scopes}

    for pid in by_pid:
        c = comm(pid)
        if c in EXCLUDE_COMMS:
            continue
        consider(c, comm_family(pid), False)
    for bg in collect_background(by_pid, marks):
        # Auto-freeze only via scope (atomic, reversible): no signal stops.
        if bg["mechanism"] == "scope":
            consider(bg["name"], comm_family(bg["pid"]), True)
    if not best:
        return None
    # The focus may have moved onto the candidate meanwhile.
    now_focus = focus_state()
    if now_focus is FOCUS_UNKNOWN:
        return FREEZE_DEFERRED
    if now_focus and now_focus in best["aff"]:
        return None
    name, mb = best["name"], best["mb"]

    def prepare():
        if not anr_suppress_once():
            sys.stderr.write("watch: could not switch the ANR dialog off before freezing %s; "
                             "the watchdog keeps retrying\n" % name)
        # The ANR IPC took time (the focus may have moved onto the app):
        # re-run the whole veto on fresh facts before anything stops.
        why = final_veto(name, best["family"], best["scopes"], live_veto_facts(), scope_safe_fresh,
                         scope_all_procs, fresh_comm, is_shell_process, scope_frozen,
                         cg_of=lambda p: (proc_cgroup(p) or (None,))[0])
        if why:
            sys.stderr.write("watch: not auto-freezing %s after all: %s\n" % (name, why))
            return None
        return best["family"], best["scopes"]

    # freeze_members returns strictly what THIS call froze/stopped and marked
    # under state_lock() (with its newly assigned pause generations), after
    # final_veto already rejected anything still marked under the lock.
    gens = {}
    stopped = freeze_members(name, prepare, gens)
    paused = AutoPause(name, mb, ([], []), stopped, gens)
    if not (paused.pids or paused.scopes):
        # Nothing frozen: the dialog comes back unless a watchdog keeps it.
        anr_restore_if_unwatched()
        return None
    title, body = notify_text(name, mb)
    paused.notification = notify(name, cap_str(title), body)
    return paused


class Hist:
    def __init__(self):
        self.ts, self.cpu, self.mem, self.cores = [], [], [], []
        self.apps, self.seen, self.tick = {}, {}, 0

    def push(self, cpu, mem, cores, apps):
        self.tick += 1
        self.ts.append(int(time.time()))
        self.cpu.append(cpu)
        self.mem.append(mem)
        self.cores.append(cores)
        n = len(self.ts)
        for k, rss, c in apps:
            e = self.apps.setdefault(k, ([0.0] * (n - 1), [0.0] * (n - 1)))
            e[0].append(rss)
            e[1].append(c)
            self.seen[k] = self.tick
        for e in self.apps.values():
            while len(e[0]) < n:
                e[0].append(e[0][-1] if e[0] else 0.0)
                e[1].append(0.0)
        for k in [k for k in self.apps if self.tick - self.seen.get(k, 0) >= 30]:
            del self.apps[k]
            self.seen.pop(k, None)
        drop = n - HIST_LEN
        if drop > 0:
            for lst in (self.ts, self.cpu, self.mem, self.cores):
                del lst[:drop]
            for e in self.apps.values():
                del e[0][:drop]
                del e[1][:drop]

    def write(self):
        r1 = lambda v: [round(x, 1) for x in v]
        d = runtime()
        if d:
            d.write_atomic(HISTORY, json.dumps({
                "ts": self.ts, "cpu": r1(self.cpu), "mem": r1(self.mem), "gpu": None,
                "cores": [r1(c) for c in self.cores],
                "apps": {k: {"rss": r1(e[0]), "cpu": r1(e[1])} for k, e in self.apps.items()},
            }, separators=(",", ":")).encode())


def popup_open():
    d = runtime()
    b = d.read_kernel("popup", 16) if d else None
    return bool(b) and b[:1] == b"1"


def sample_history(hist, prev, prev_apps):
    """System CPU/RAM always (two small reads); the per-app series, the one
    part that walks /proc, only while the card is open to show it."""
    cur = cpu_times()
    dt = max(cur[1] - prev[0][1], 1)
    cpu = (cur[0] - prev[0][0]) * 100.0 / dt
    ncores = max(len(cur[2]), 1)
    cores = []
    for i, (b, t) in enumerate(cur[2]):
        pb, pt = prev[0][2][i] if i < len(prev[0][2]) else (b, t)
        cores.append((b - pb) * 100.0 / max(t - pt, 1))
    prev[0] = cur
    total, avail = mem_info()[:2]
    mem = (total - avail) * 100.0 / total if total else 0.0
    seen = {}
    apps = []
    if popup_open():
        # One entry per history key (first RSS, union of pids), so each
        # series gets exactly one sample per tick.
        groups = {}

        def add(key, rss_mb, pids):
            if key in groups:
                groups[key][1].update(pids)
            else:
                groups[key] = [rss_mb, set(pids)]

        by_pid = windows_by_pid(monitors())
        for pid in by_pid:
            if comm(pid) in EXCLUDE_COMMS:
                continue
            family = comm_family(pid)
            scopes = family_scopes(family)
            key = scopes[0][1] if scopes else "pid%d" % pid
            add(key, sum(rss_kb(p) for p in family) / 1024.0, family)
        # Every background group gets its own series, keyed "bg:<comm>" (its
        # biggest pid can change between ticks, the name doesn't). Helpers
        # that share a windowed app's scope (a browser's "Isolated Web Co")
        # also count toward that app's row, so the row shows the whole app.
        for bg in collect_background(by_pid, marker_pids()):
            family = comm_family(bg["pid"])
            if bg["unit"] and bg["unit"] in groups:
                add(bg["unit"], 0.0, family)
            add("bg:" + bg["name"], float(bg["rss_mb"]), family)
        # System daemons: CPU summed over the group's pids (/proc/<pid>/stat
        # is world-readable, nothing is signalled).
        for row, pids in system_groups(by_pid):
            add("sys:" + row["name"], float(row["rss_mb"]), pids)
        # CPU per group = sum of per-pid jiffy deltas since the last tick. A
        # pid first seen this tick adds 0: summing raw totals instead counted
        # a new child's whole lifetime as one tick (false spikes).
        for key, (rss_mb, pids) in groups.items():
            d = 0
            for p in pids:
                j = proc_jiffies(p)
                seen[p] = j
                if p in prev_apps:
                    d += max(j - prev_apps[p], 0)
            # dt spans every core, so d/dt is the share of the whole machine;
            # times ncores gives % of one core, like top (100% = a full core).
            apps.append((key, rss_mb, d * ncores * 100.0 / dt))
        apps.sort(key=lambda a: -a[1])
        apps = apps[:72]
    prev_apps.clear()
    prev_apps.update(seen)
    hist.push(cpu, mem, cores, apps)
    hist.write()


def release_marked(pids, scopes, thaw_scope, cont_pid):
    """Thaw every marked scope and pid through thaw_scope / cont_pid (each
    True only when CONFIRMED thawed or gone). Returns what may leave the
    marker; anything else stays recorded for the next run."""
    return [cg for cg in scopes if thaw_scope(cg)], [p for p in pids if cont_pid(*p)]


def cont_pid_confirmed(pid, start):
    """Gone already, or SIGCONT delivered and no longer stopped."""
    if pid_seen(pid, start) == SEEN_GONE:
        return True
    if not signal_pid(pid, start, signal.SIGCONT):
        return pid_seen(pid, start) == SEEN_GONE
    for _ in range(10):
        if pid_seen(pid, start) in (SEEN_GONE, SEEN_RUNNING):
            return True
        time.sleep(0.01)
    return False


def anr_release_decide(left):
    """The ANR dialog comes back only when every marked entry is cleared."""
    return not left["scopes"] and not left["pids"]


def release_everything():
    """Undo everything this engine froze or limited: marked scopes and pids
    first (each dropped from frozen.json only once confirmed thawed or gone),
    then the governor's limits, and the ANR dialog only when nothing is left
    frozen."""
    # Thaw, memory.high restore, confirmation and the frozen.json update all
    # under the state lock (none: nothing thawed unlocked, all kept recorded,
    # the ANR dialog stays off).
    scopes, pids, locked = [], [], False
    left = marker_parse({})
    try:
        with state_lock():
            m = marker_load_opt()
            if m is not None:
                scopes, pids = release_marked(m["pids"], m["scopes"],
                                              lambda cg: thaw_scope_confirmed(cg, m), cont_pid_confirmed)

                def drop(mm):
                    mm["scopes"] = [cg for cg in mm["scopes"] if cg not in scopes]
                    mm["pids"] = [p for p in mm["pids"] if p not in pids]
                # Re-read under the lock: entries another engine added before we
                # took it must survive.
                updated = marker_update(drop)
                if updated is not None:
                    left = updated
                    locked = True
                else:
                    left = m
    except LockUnavailable:
        left = marker_load_opt() or marker_parse({})
    n = governor_release()
    # Restore ANR after thawing so no ping fires while scopes are still frozen.
    restored = locked and anr_release_decide(left)
    if restored:
        AnrGuard(LiveAnr()).restore_if(nothing_frozen)
    tail = "" if restored else (
        "; kept %d scope(s) and %d process(es) that did not confirm (ANR dialog stays off)"
        % (len(left["scopes"]), len(left["pids"])))
    sys.stderr.write("task-manager watch: released %d limit(s), thawed %d scope(s) and %d process(es)%s\n"
                     % (n, len(scopes), len(pids), tail))


_sweep_lock = threading.Lock()


def run_background(fn):
    """Run fn on a daemon thread (patched to run inline in tests)."""
    t = threading.Thread(target=fn, name="tm-sweep", daemon=True)
    t.start()
    return t


def start_sweep(pct):
    """At most one emergency reclaim sweep at a time, off the watchdog loop:
    a slow kernel reclaim must never delay a freeze decision or a shutdown."""
    if not _sweep_lock.acquire(blocking=False):
        return False

    def work():
        try:
            r = reclaim_sweep(True)
            sys.stderr.write("watch: pressure critical (%.1f%% avail) — reclaim sweep freed %d MB "
                             "(asked %d MB) from %d scope(s), %d -> %d MB available\n"
                             % (pct, r["reclaimed_mb"], r.get("requested_mb", 0), r["scopes"],
                                r["avail_before_mb"], r["avail_after_mb"]))
        finally:
            _sweep_lock.release()
    try:
        run_background(work)
    except Exception:
        _sweep_lock.release()
        return False
    return True


def cmd_watch(lifeline):
    rt = runtime()
    if not rt:
        sys.exit(1)
    try:
        lock = rt.try_lock("watch.lock")
    except OSError as e:
        warn("watch: lock: %s" % e)
        sys.exit(1)
    if lock is None:
        print("busy")
        return
    # Restores limits a previous run (either engine) may have left.
    gov = Governor()
    stopping = [False]
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, lambda *_: stopping.__setitem__(0, True))

    sock2 = [_socket(".socket2.sock")]
    sock2_buf = [b""]

    def handle_focus_wakeup():
        fstate = focus_state()
        if not fstate or fstate is FOCUS_UNKNOWN:
            return
        gov.on_focus(fstate)
        if auto_paused:
            cg = proc_cgroup(fstate)
            cg_p = cg[0] if cg else None
            cname = comm(fstate)
            for idx, ap in enumerate(auto_paused):
                if (ap.name == cname or any(p == fstate for p, _ in ap.pids)
                        or (cg_p and cg_p in ap.scopes)):
                    # 120 s grace window after user focus-resume.
                    last_frozen[ap.name] = time.monotonic() - 480.0
                    if ap.resume():
                        auto_paused.pop(idx)
                        sys.stderr.write("watch: user focused %s — resumed immediately\n" % ap.name)
                    break

    def nap(secs):
        end = time.monotonic() + secs
        while not stopping[0]:
            left = end - time.monotonic()
            if left <= 0:
                return
            rfds = []
            if lifeline:
                rfds.append(0)
            if sock2[0] is not None:
                rfds.append(sock2[0])
            if not rfds:
                time.sleep(min(left, 0.1))
                continue
            try:
                r = select.select(rfds, [], [], min(left, 0.25))[0]
                if 0 in r and not os.read(0, 256):
                    stopping[0] = True
                    return
                if sock2[0] is not None and sock2[0] in r:
                    chunk = sock2[0].recv(4096)
                    if not chunk:
                        try:
                            sock2[0].close()
                        except OSError:
                            pass
                        sock2[0] = None
                        sock2_buf[0] = b""
                    else:
                        sock2_buf[0] = (sock2_buf[0] + chunk)[-8192:]
                        woke = False
                        while b"\n" in sock2_buf[0]:
                            line, sock2_buf[0] = sock2_buf[0].split(b"\n", 1)
                            if line.startswith((b"activewindow>>", b"activewindowv2>>",
                                                b"workspace>>", b"workspacev2>>",
                                                b"focusedmon>>", b"focusedmonv2>>")):
                                woke = True
                        if woke:
                            handle_focus_wakeup()
            except (OSError, InterruptedError):
                pass

    hits = frozen_episode = tick = 0
    anr_guard, anr_policy, reaper = AnrGuard(LiveAnr()), AnrPolicy(), DialogReaper()
    last_sweep = None
    no_candidates = False
    last_frozen = {}
    auto_paused = []
    recovery = Recovery()
    hist, prev, prev_apps = Hist(), [cpu_times()], {}
    prev_cpu = cpu_times()
    crit_avail = cpu_max = 0.0
    anr_mode = "auto"
    while True:
        if stopping[0]:
            if sock2[0] is not None:
                try:
                    sock2[0].close()
                except OSError:
                    pass
            release_everything()
            return
        memo_reset()
        if tick % 4 == 0:
            # Thresholds and modes are prefs: re-read every 2 s, not every tick.
            crit_avail, cpu_max = crit_avail_pct(), crit_cpu_pct()
            opts_disabled = pref_num("disableOptimizations", 0.0) > 0
            anr_mode = "off" if opts_disabled else pref_str("anrMode", "auto")
            if sock2[0] is None and tick % 20 == 0:
                sock2[0] = _socket(".socket2.sock")
        else:
            opts_disabled = pref_num("disableOptimizations", 0.0) > 0
        total, avail, some, full = mem_info()[:4]
        s_us, f_us = mem_psi_totals()
        gov.sample_fast(total, avail, s_us, f_us)
        pct, crit = pressure(total, avail, some, full, crit_avail)
        mem_crit = crit
        # Governor every 2 s: squeeze background work early so the freeze
        # below stays a last resort.
        if tick % 4 == 0:
            gov.tick(pct, some)
        cpu_now = 0.0
        if cpu_max > 0:
            cur = cpu_times()
            cpu_now = (cur[0] - prev_cpu[0]) * 100.0 / max(cur[1] - prev_cpu[1], 1)
            prev_cpu = cur
            crit = crit or cpu_now >= cpu_max
        if crit:
            hits += 1
        else:
            hits, no_candidates = 0, False
            if pct > _env_num("TM_RECOVER_AVAIL_PCT", 12.0):
                frozen_episode = 0
        auto_paused = [p for p in auto_paused if p.prune()]
        # Reclaim before freezing: 2 s into a memory emergency, push the
        # cold pages of every unfocused app to zram; if that clears the
        # pressure, nothing needs to be frozen at 5 s.
        if (not opts_disabled and mem_crit and hits == 4
                and (last_sweep is None or time.monotonic() - last_sweep >= 15)
                and start_sweep(pct)):
            last_sweep = time.monotonic()
        # ANR dialog: off while pressure is high, the watchdog is tripped,
        # anything is frozen, or within the grace period after; stale
        # dialogs are dismissed meanwhile.
        # While wanted off, the live option is verified every tick until it
        # is off, then every 2 s (a config reload turns it back on).
        frozen_any = bool(auto_paused) or not nothing_frozen()
        policy_want = anr_policy.want(anr_busy(gov.level, crit, frozen_any), time.monotonic())
        want_off = anr_want_suppress(anr_mode, policy_want)
        if want_off:
            if not anr_guard.suppressed() or tick % 4 == 0:
                was = anr_guard.suppressed()
                ok = anr_guard.suppress()
                if ok and not was:
                    sys.stderr.write("watch: ANR dialog suppressed\n")
                elif not ok and (was or tick % 20 == 0):
                    sys.stderr.write("watch: ANR dialog not verified off yet; retrying\n")
        else:
            min_pings = anr_idle_pings(anr_mode, total)
            if min_pings is not None:
                if anr_guard.suppressed() or tick % 4 == 0:
                    was = anr_guard.suppressed()
                    if anr_guard.tolerate_if(min_pings, nothing_frozen) and was:
                        sys.stderr.write("watch: ANR dialog set to tolerant (%d pings)\n" % min_pings)
            else:
                if tick % 4 == 0:
                    anr_guard.resync()
                if ((anr_guard.suppressed() or (tick % 4 == 0 and anr_guard.has_saved()))
                        and anr_guard.restore_if(nothing_frozen)):
                    sys.stderr.write("watch: ANR dialog restored\n")
        if anr_guard.suppressed() and tick % 4 == 0:
            reaper.sweep()
        healthy = recovery_healthy(total, pct, some, full, cpu_now, cpu_max,
                                   crit_avail, _env_num("TM_RECOVER_AVAIL_PCT", 12.0))
        crit_mb = int(round(total * (crit_avail / 100.0)))
        r_idx = pick_resume_index([a.mb for a in auto_paused], avail, crit_mb, total) if healthy else None
        if recovery.ready(time.monotonic(), r_idx is not None) and r_idx is not None:
            paused = auto_paused[r_idx]
            # 120 s cooldown after auto-resume (prevents 45 s yo-yo spirals while
            # still letting a re-leaking hog be caught before freezing bystanders).
            if paused.resume():
                last_frozen[paused.name] = time.monotonic() - 480.0
                auto_paused.pop(r_idx)
                sys.stderr.write("watch: resources stable — resumed %s\n" % paused.name)
        if not opts_disabled and hits >= 10 and frozen_episode < _env_num("TM_MAX_FREEZE", 3) and not no_candidates:
            now = time.monotonic()
            raw_floor = min(max(crit_avail * 0.5, 4.0), 6.0, crit_avail)
            skip = set() if pct < raw_floor else {n for n, t in last_frozen.items() if now - t < 600}
            got = freeze_biggest(skip)
            hits = 0
            if got is FREEZE_DEFERRED:
                # Compositor IPC failed: the foreground app is unknown, so
                # nothing may be frozen. Re-evaluate in 5 s.
                sys.stderr.write("watch: pressure critical but the focused window is unknown; deferring\n")
            elif got:
                sys.stderr.write("watch: pressure critical (%.1f%% avail, psi_full %.1f) — froze %s (%d MB)\n"
                                 % (pct, full, got.name, got.mb))
                last_frozen[got.name] = now
                auto_paused.append(got)
                frozen_episode += 1
                tick += 1
                nap(2.0)
                continue
            else:
                sys.stderr.write("watch: pressure critical but no candidates left\n")
                no_candidates = True
        tick += 1
        if tick % 4 == 0:
            sample_history(hist, prev, prev_apps)
            reap()
        nap(0.5)


# ---------- shell reset ----------

DETACHED_ENV = "TASK_MANAGER_SHELL_RESET_DETACHED"


def cmdline(pid):
    b = read_kernel("/proc/%d/cmdline" % pid, CAP_CMDLINE) or b""
    return [a.decode("utf-8", "replace") for a in b.split(b"\0") if a]


def base(s):
    return s.rsplit("/", 1)[-1]


def ppid_state(pid):
    f = _stat_fields(pid)
    try:
        return int(f[1]), f[0][:1]
    except (TypeError, IndexError, ValueError):
        return None


def alive(pid):
    r = ppid_state(pid)
    return bool(r) and r[1] not in ("Z", "X")


def cgroup_text(pid):
    return read_trim("/proc/%d/cgroup" % pid) or ""


def own_pids():
    memo_reset()
    return [p for p, u in all_pids() if u == UID]


def canon(p):
    try:
        return os.path.realpath(p)
    except (OSError, ValueError):
        return p


def session_omarchy_path():
    for pid in own_pids():
        if any(base(a) == "omarchy-launch-shell" for a in cmdline(pid)[:2]):
            env = read_kernel("/proc/%d/environ" % pid, CAP_CMDLINE) or b""
            for kv in env.split(b"\0"):
                if kv.startswith(b"OMARCHY_PATH=/"):
                    return kv[13:].decode("utf-8", "replace")
    p = os.environ.get("OMARCHY_PATH", "")
    return p if p.startswith("/") else "/usr/share/omarchy"


def is_quickshell(pid, argv):
    if base(argv[0]) in ("quickshell", "qs"):
        return True
    try:
        return base(os.readlink("/proc/%d/exe" % pid)) in ("quickshell", "qs")
    except OSError:
        return False


def is_instance(argv):
    return len(argv) < 2 or argv[1].startswith("-")


def is_normal_reset(argv):
    """Another `task-manager shell-reset` worker (normal mode), either engine."""
    return (len(argv) >= 2 and argv[-1] == "shell-reset"
            and any(base(a).startswith(("task-manager", "task_manager")) for a in argv[:-1]))


def ancestors(me):
    outp, p = [], me
    while True:
        r = ppid_state(p)
        if not r or r[0] <= 1 or r[0] in outp or len(outp) > 64:
            return outp
        outp.append(r[0])
        p = r[0]


def targets():
    mine = ancestors(SELF)
    config = canon(session_omarchy_path() + "/shell")
    pids = own_pids()
    supervisors, shells, instances, children = [], [], [], {}
    for pid in pids:
        r = ppid_state(pid)
        if r:
            children.setdefault(r[0], []).append(pid)
        if pid in mine:
            continue
        argv = cmdline(pid)
        if not argv:
            continue
        if is_quickshell(pid, argv):
            if any(canon(a) == config or os.path.dirname(canon(a)) == config for a in argv[1:]):
                shells.append(pid)
                if is_instance(argv):
                    instances.append(pid)
        elif (any(base(a) in ("omarchy-launch-shell", "omarchy-restart-shell") for a in argv[:2])
              or is_normal_reset(argv)):
            supervisors.append(pid)
    helpers = []
    for sh in instances:
        cg = cgroup_text(sh)
        stack = list(children.get(sh, []))
        while stack:
            p = stack.pop()
            if p == SELF or p in mine or p in shells or p in helpers:
                continue
            if cgroup_text(p) == cg:
                helpers.append(p)
                stack.extend(children.get(p, []))
    return supervisors, shells, helpers


def cmd_shell_reset_list():
    for role, pids in zip(("supervisor", "shell", "helper"), targets()):
        for p in pids:
            print("%s\t%d\t%s" % (role, p, " ".join(cap_str(a) for a in cmdline(p))))


def sigkill(pids):
    for p in pids:
        fd = pin(p)
        if fd and alive(p):
            fd.signal(signal.SIGCONT)
            fd.signal(signal.SIGKILL)


def force_kill():
    total = 0
    for _ in range(2):
        sup, sh, hel = targets()
        allp = sup + sh + hel
        if not allp:
            break
        sigkill(sup)
        sigkill(sh)
        sigkill(hel)
        total += len(allp)
        deadline = time.monotonic() + 3
        while any(alive(p) for p in allp) and time.monotonic() < deadline:
            time.sleep(0.05)
    return total


def run_bounded(argv, secs):
    import subprocess
    try:
        p = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL, close_fds=True)
    except OSError:
        return False
    try:
        return p.wait(secs) == 0
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait()
        return False


def cmd_shell_reset(force):
    if DETACHED_ENV not in os.environ:
        import subprocess
        env = dict(os.environ, **{DETACHED_ENV: "1"})
        launcher = os.path.join(os.path.dirname(os.path.abspath(__file__)), "task-manager-light.sh")
        argv = [launcher, "shell-reset"]
        try:
            subprocess.Popen(argv + (["force"] if force else []), env=env, start_new_session=True,
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL, close_fds=True)
            return
        except OSError:
            warn("shell-reset: could not detach; running inline")
    rt = runtime()
    try:
        lock = rt.try_lock("shell-reset-force.lock" if force else "shell-reset.lock") if rt else -1
    except OSError:
        lock = -1
    if lock is None:
        warn("shell-reset: already running")
        return
    if lock < 0:
        sys.exit(1)
    if force:
        warn("shell-reset: killed %d processes" % force_kill())
    if run_bounded(["omarchy-restart-shell"], 90):
        return
    if any(is_instance(cmdline(p)) for p in targets()[1]):
        return
    hypr_dispatch('hl.dsp.exec_cmd("omarchy-launch-shell")')


# ---------- GPUs (NVIDIA, Apple Silicon AGX, AMD, Intel, generic DRM) ----------

GPU_SAMPLE = "gpu_sample.json"
_APPLE_GPU_NAMES = {
    "apple,agx-t8103": "Apple M1 GPU",
    "apple,agx-t6000": "Apple M1 Pro GPU",
    "apple,agx-t6001": "Apple M1 Max GPU",
    "apple,agx-t6002": "Apple M1 Ultra GPU",
    "apple,agx-t8112": "Apple M2 GPU",
    "apple,agx-t6020": "Apple M2 Pro GPU",
    "apple,agx-t6021": "Apple M2 Max GPU",
    "apple,agx-t6022": "Apple M2 Ultra GPU",
    "apple,agx-t8122": "Apple M3 GPU",
    "apple,agx-t6030": "Apple M3 Pro GPU",
    "apple,agx-t6031": "Apple M3 Max GPU",
    "apple,agx-t6034": "Apple M3 Max GPU",
    "apple,agx-t8132": "Apple M4 GPU",
    "apple,agx-t6040": "Apple M4 Pro GPU",
    "apple,agx-t6041": "Apple M4 Max GPU",
}
_DRM_ENGINE_MAP = {
    "fragment": "Fragment",
    "vertex": "Vertex",
    "compute": "Compute",
    "ccs": "Compute",
    "render": "Render",
    "rcs": "Render",
    "3d": "Render",
    "gfx": "Render",
    "video": "Video",
    "vcs": "Video",
    "vcn": "Video",
    "dec": "Video",
    "enc": "Video",
    "media": "Video",
    "copy": "Copy",
    "bcs": "Copy",
    "dma": "Copy",
    "sdma": "Copy",
}


def _apple_gpu_name(compatible):
    for tok in compatible.replace("\x00", " ").split():
        if tok in _APPLE_GPU_NAMES:
            return _APPLE_GPU_NAMES[tok]
    return "Apple Silicon GPU"


def parse_agx_stats(text):
    out = {"busy_ns": 0, "jobs": 0, "pstate": None, "power_mw": None,
           "util_max": 0.0, "temp_c": None, "clock_mhz": None}
    traw = tscale = None
    for line in text.splitlines():
        parts = line.split()
        if len(parts) < 2:
            continue
        k, v = parts[0], parts[1]
        try:
            if k == "busy_ns":
                out["busy_ns"] = int(v)
            elif k == "jobs":
                out["jobs"] = int(v)
            elif k == "pstate":
                out["pstate"] = int(v)
            elif k == "power_mw":
                out["power_mw"] = int(v)
            elif k in ("util1", "util2", "util3", "util4"):
                u = max(0.0, min(100.0, float(v)))
                if u > out["util_max"]:
                    out["util_max"] = u
            elif k == "temperature_raw":
                traw = float(v)
            elif k == "temperature_scale":
                tscale = float(v)
            elif k == "requested_frequency_hz":
                out["clock_mhz"] = int(v) // 1000000
        except ValueError:
            continue
    if traw and tscale and traw > 0 and tscale > 0:
        c = traw / (tscale * 64.0)
        if 0.0 <= c <= 150.0:
            out["temp_c"] = round(c, 1)
    return out


def parse_agx_mem(text):
    out = {
        "user_committed": 0, "user_resident": 0, "user_unreclaimable": 0,
        "kernel_resident": 0, "limit": 0, "unreclaimable_limit": 0,
    }
    for line in text.splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[0] in out:
            try:
                out[parts[0]] = int(parts[1])
            except ValueError:
                pass
    return out


def agx_effective_limit(mm):
    if mm.get("limit", 0) > 0:
        return mm["limit"]
    uc = mm.get("user_committed", 0)
    uu = mm.get("user_unreclaimable", 0)
    ul = mm.get("unreclaimable_limit", 0)
    if uc > 0 and ul > 0 and uu * 100 >= uc * 99:
        return ul
    return 0


def parse_drm_fdinfo_full(text):
    driver = pdev = client_id = ""
    res_bytes = 0
    engines = {}
    found = False
    for line in text.splitlines():
        if line.startswith("drm-driver:"):
            driver = line[11:].strip()
        elif line.startswith("drm-pdev:"):
            pdev = line[9:].strip().lower()
        elif line.startswith("drm-client-id:"):
            client_id = line[14:].strip()
        elif line.startswith("drm-resident-"):
            _, sep, rest = line.partition(":")
            if not sep:
                continue
            parts = rest.split()
            if not parts:
                continue
            try:
                val = int(parts[0])
            except ValueError:
                continue
            if val < 0:
                continue
            u = parts[1] if len(parts) > 1 else ""
            if u in ("", "B"):
                b = val
            elif u in ("KiB", "kB"):
                b = val * 1024
            elif u in ("MiB", "MB"):
                b = val * 1024 * 1024
            elif u in ("GiB", "GB"):
                b = val * 1024 * 1024 * 1024
            else:
                continue
            res_bytes += b
            found = True
        elif line.startswith("drm-engine-"):
            if line.startswith("drm-engine-capacity-"):
                continue
            key, sep, rest = line[11:].partition(":")
            if not sep:
                continue
            parts = rest.split()
            if not parts:
                continue
            try:
                val = int(parts[0])
            except ValueError:
                continue
            if val < 0:
                continue
            u = parts[1] if len(parts) > 1 else "ns"
            mult = {"ns": 1, "us": 1000, "ms": 1000000, "s": 1000000000}.get(u)
            if mult is None:
                continue
            raw_e = key.strip().lower()
            ename = _DRM_ENGINE_MAP.get(raw_e, (raw_e[:1].upper() + raw_e[1:]) if raw_e else "Engine")
            engines[ename] = engines.get(ename, 0) + val * mult
            found = True
    if found and driver and client_id:
        return {"driver": driver, "pdev": pdev, "client_id": client_id, "resident_bytes": res_bytes, "engines_ns": engines}
    return None


def parse_pp_dpm_sclk(text):
    cur = mx = None
    for line in text.splitlines():
        active = "*" in line
        for tok in line.split():
            if tok.endswith(("Mhz", "MHz")):
                try:
                    mhz = int(tok[:-3])
                except ValueError:
                    continue
                if mx is None or mhz > mx:
                    mx = mhz
                if active:
                    cur = mhz
    return cur, mx


def _opt_float(s):
    t = s.strip()
    if not t or t == "-" or t.lower() in ("n/a", "[n/a]"):
        return None
    try:
        v = float(t)
        return v if v == v and abs(v) != float("inf") else None
    except ValueError:
        return None


def _opt_int(s):
    v = _opt_float(s)
    return int(round(max(0.0, v))) if v is not None else None


def _gpu_proc_detail(pid, fallback):
    c = read_trim("/proc/%d/comm" % pid) or fallback
    detail = ""
    try:
        with open("/proc/%d/cmdline" % pid, "rb") as f:
            raw = f.read(4096)
        parts = [p.decode("utf-8", "replace") for p in raw.split(b"\x00") if p][:4]
        if parts:
            first = parts[0].rsplit("/", 1)[-1]
            if len(parts) > 1:
                arg = parts[1].rsplit("/", 1)[-1]
                detail = ("%s %s" % (first, arg)) if (not arg.startswith("--") and arg != first) else first
            else:
                detail = first
    except OSError:
        pass
    name = cap_str(c or fallback)
    clean_detail = "" if (not detail or detail == name) else cap_str(detail)
    return name, clean_detail


def parse_nvidia_gpus_csv(text):
    out = []
    for line in text.splitlines():
        cols = [c.strip() for c in line.split(",")]
        if len(cols) < 14:
            continue
        try:
            idx = int(cols[0])
        except ValueError:
            continue
        util = max(0.0, min(100.0, _opt_float(cols[3]) or 0.0))
        mu = _opt_float(cols[4])
        if mu is not None:
            mu = round(max(0.0, min(100.0, mu)), 1)
        t = _opt_float(cols[7])
        pw = _opt_float(cols[8])
        pl = _opt_float(cols[9])
        ps = cols[13] if cols[13] and cols[13].lower() != "n/a" else None
        engs = [{"name": "SM", "pct": round(util, 1)}]
        if mu is not None:
            engs.append({"name": "Mem", "pct": mu})
        out.append({
            "id": "nvidia:%d" % idx, "index": idx, "name": cols[2],
            "vendor": "nvidia", "driver": "nvidia", "unified": False,
            "util_pct": round(util, 1), "mem_util_pct": mu,
            "mem_used_mb": _opt_int(cols[5]) or 0, "mem_total_mb": _opt_int(cols[6]) or 0,
            "temp_c": round(t, 1) if t is not None else None,
            "power_w": round(pw, 1) if pw is not None else None,
            "power_limit_w": round(pl, 1) if pl is not None else None,
            "clock_mhz": _opt_int(cols[10]), "clock_max_mhz": _opt_int(cols[11]),
            "fan_pct": _opt_int(cols[12]), "pstate": ps, "jobs_per_s": None,
            "engines": engs,
        })
    return out


def parse_nvidia_pmon(text):
    out = []
    for line in text.splitlines():
        t = line.strip()
        if not t or t.startswith("#"):
            continue
        cols = t.split()
        if len(cols) < 11:
            continue
        try:
            gidx, pid = int(cols[0]), int(cols[1])
        except ValueError:
            continue
        kind = cols[2]
        sm = max(0.0, min(100.0, _opt_float(cols[3]) or 0.0))
        mem = max(0.0, min(100.0, _opt_float(cols[4]) or 0.0))
        enc = _opt_float(cols[5])
        dec = _opt_float(cols[6])
        if enc is not None:
            enc = round(max(0.0, min(100.0, enc)), 1)
        if dec is not None:
            dec = round(max(0.0, min(100.0, dec)), 1)
        fb = (_opt_int(cols[9]) or 0) if len(cols) >= 12 else (_opt_int(cols[7]) or 0)
        cmd_col = cols[11] if len(cols) >= 12 else cols[-1]
        name, detail = _gpu_proc_detail(pid, cmd_col)
        engs = {}
        if sm > 0:
            engs["SM"] = round(sm, 1)
        if mem > 0:
            engs["Mem"] = round(mem, 1)
        if enc and enc > 0:
            engs["Enc"] = enc
        if dec and dec > 0:
            engs["Dec"] = dec
        gpct = round(max(sm, enc or 0.0, dec or 0.0), 1)
        out.append({
            "gpu_id": "nvidia:%d" % gidx, "pid": pid, "name": name, "detail": detail,
            "kind": kind, "gpu_pct": gpct, "mem_mb": fb,
            "enc_pct": enc, "dec_pct": dec, "engines": engs,
        })
    return out


def _run_cmd_capture(argv, secs=2.0, cap=262144):
    if not argv or not os.path.isfile(argv[0]):
        return None
    import select, subprocess
    try:
        p = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                             stderr=subprocess.DEVNULL, close_fds=True, start_new_session=True)
    except OSError:
        return None
    fd = p.stdout.fileno()
    os.set_blocking(fd, False)
    buf = bytearray()
    deadline = time.monotonic() + secs
    timed_out = False
    try:
        while len(buf) < cap:
            rem = deadline - time.monotonic()
            if rem <= 0:
                timed_out = True
                break
            r, _, _ = select.select([fd], [], [], min(0.05, rem))
            if not r:
                if p.poll() is not None:
                    break
                continue
            chunk = os.read(fd, min(16384, cap - len(buf)))
            if not chunk:
                break
            buf.extend(chunk)
    except OSError:
        pass
    finally:
        try:
            p.stdout.close()
        except OSError:
            pass
        if p.poll() is None:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except OSError:
                pass
        try:
            p.wait(timeout=0.5)
        except Exception:
            pass
    if timed_out or p.returncode != 0:
        return None
    return buf.decode("utf-8", "replace")


def _collect_nvidia():
    if not os.path.isdir("/proc/driver/nvidia/gpus"):
        return [], []
    csv = _run_cmd_capture([
        "/usr/bin/nvidia-smi",
        "--query-gpu=index,uuid,name,utilization.gpu,utilization.memory,memory.used,memory.total,temperature.gpu,power.draw,power.limit,clocks.current.graphics,clocks.max.graphics,fan.speed,pstate",
        "--format=csv,noheader,nounits",
    ])
    if not csv:
        return [], []
    gpus = parse_nvidia_gpus_csv(csv)
    if not gpus:
        return [], []
    pmon = _run_cmd_capture(["/usr/bin/nvidia-smi", "pmon", "-c", "1", "-s", "um"])
    procs = parse_nvidia_pmon(pmon) if pmon else []
    for g in gpus:
        me = md = 0.0
        for p in procs:
            if p["gpu_id"] == g["id"]:
                if p["enc_pct"]:
                    me = max(me, p["enc_pct"])
                if p["dec_pct"]:
                    md = max(md, p["dec_pct"])
        if me > 0:
            g["engines"].append({"name": "Enc", "pct": round(me, 1)})
        if md > 0:
            g["engines"].append({"name": "Dec", "pct": round(md, 1)})
    return gpus, procs


def _read_hwmon(dev_path):
    hw = os.path.join(dev_path, "hwmon")
    try:
        entries = os.listdir(hw)
    except OSError:
        return None, None, None, None
    for name in sorted(entries):
        p = os.path.join(hw, name)
        t = _opt_float(read_trim(os.path.join(p, "temp1_input")) or "")
        pw = _opt_float(read_trim(os.path.join(p, "power1_average")) or read_trim(os.path.join(p, "power1_input")) or "")
        pl = _opt_float(read_trim(os.path.join(p, "power1_cap")) or "")
        pwm = _opt_int(read_trim(os.path.join(p, "pwm1")) or "")
        return (round(t / 1000.0, 1) if t is not None else None,
                round(pw / 1000000.0, 1) if pw is not None else None,
                round(pl / 1000000.0, 1) if pl is not None else None,
                (min(255, pwm) * 100) // 255 if pwm is not None else None)
    return None, None, None, None


def _match_drm_gpu_index(fd_driver, fd_pdev, gpus, pdev_to_gpu, driver_to_gpu):
    """Match a deduplicated DRM client to its GPU card index: PCI BDF (`drm-pdev`)
    first so multi-GPU same-driver setups attribute processes to the right card,
    then exact driver name, then single-GPU Apple Silicon family fallback
    (`aurora-g16` vs `aurora`/`asahi`, never `nvidia*`)."""
    if fd_pdev and fd_pdev in pdev_to_gpu:
        return pdev_to_gpu[fd_pdev]
    if fd_driver in driver_to_gpu:
        return driver_to_gpu[fd_driver]
    if len(gpus) == 1 and not fd_pdev and not fd_driver.startswith("nvidia"):
        gd = gpus[0]["driver"]
        if (gd.startswith(fd_driver + "-") or fd_driver.startswith(gd + "-")
                or (gd.startswith("aurora") and fd_driver == "asahi")
                or (gd == "asahi" and fd_driver.startswith("aurora"))):
            return 0
    return None


def _collect_drm(skip_nvidia, prev, dt_s, next_agx, next_procs):
    gpus = []
    pdev_to_gpu = {}
    driver_to_gpu = {}
    try:
        cards = sorted(c for c in os.listdir("/sys/class/drm") if c.startswith("card") and c[4:].isdigit())
    except OSError:
        return [], []
    for card in cards:
        dev = os.path.join("/sys/class/drm", card, "device")
        if not os.path.exists(dev):
            continue
        try:
            driver = os.path.basename(os.readlink(os.path.join(dev, "driver")))
        except OSError:
            continue
        if not driver or driver in ("apple-drm", "simpledrm") or (skip_nvidia and driver == "nvidia"):
            continue
        has_agx = os.path.isfile(os.path.join(dev, "agx_stats"))
        has_amd = os.path.isfile(os.path.join(dev, "gpu_busy_percent")) or os.path.isfile(os.path.join(dev, "mem_info_vram_total"))
        has_render = False
        try:
            has_render = any(n.startswith("renderD") for n in os.listdir(os.path.join(dev, "drm")))
        except OSError:
            pass
        if not has_agx and not has_amd and not has_render:
            continue
        idx = len(gpus)
        try:
            bdf = os.path.basename(os.readlink(dev)).lower()
            if bdf:
                pdev_to_gpu[bdf] = idx
        except OSError:
            pass
        driver_to_gpu.setdefault(driver, idx)
        gid = "drm:" + card
        if has_agx:
            st = parse_agx_stats(read_trim(os.path.join(dev, "agx_stats")) or "")
            mm = parse_agx_mem(read_trim(os.path.join(dev, "gpu_memory")) or "")
            try:
                with open(os.path.join(dev, "of_node/compatible"), "rb") as f:
                    compat = f.read(512).decode("utf-8", "replace")
            except OSError:
                compat = ""
            jps = None
            if dt_s is not None:
                pj = (prev.get("agx") or {}).get(card, {}).get("jobs")
                if isinstance(pj, int) and st["jobs"] >= pj:
                    jps = int(round((st["jobs"] - pj) / dt_s))
            next_agx[card] = {"jobs": st["jobs"], "busy_ns": st["busy_ns"]}
            used_mb = (mm["user_resident"] + mm["kernel_resident"]) // MIB
            total_mb = agx_effective_limit(mm) // MIB
            gpus.append({
                "id": gid, "index": idx, "name": _apple_gpu_name(compat),
                "vendor": "apple", "driver": driver, "unified": True,
                "util_pct": round(st["util_max"], 1),
                "mem_util_pct": round((used_mb / total_mb) * 100.0, 1) if total_mb else None,
                "mem_used_mb": used_mb, "mem_total_mb": total_mb,
                "temp_c": st["temp_c"],
                "power_w": round(st["power_mw"] / 1000.0, 1) if st["power_mw"] is not None else None,
                "power_limit_w": None, "clock_mhz": st["clock_mhz"],
                "clock_max_mhz": max(st["clock_mhz"], 1398) if st["clock_mhz"] is not None else None,
                "fan_pct": None,
                "pstate": ("P%d" % st["pstate"]) if st["pstate"] is not None else None,
                "jobs_per_s": jps, "engines": [],
            })
        else:
            vhex = read_trim(os.path.join(dev, "vendor")) or ""
            vendor, dname = {"0x1002": ("amd", "AMD Radeon GPU"), "0x8086": ("intel", "Intel Graphics"),
                             "0x10de": ("nvidia", "NVIDIA GPU")}.get(vhex, ("drm", "DRM GPU"))
            name = read_trim(os.path.join(dev, "product_name")) or ("%s (%s)" % (dname, driver))
            util = max(0.0, min(100.0, _opt_float(read_trim(os.path.join(dev, "gpu_busy_percent")) or "") or 0.0))
            vu = _opt_int(read_trim(os.path.join(dev, "mem_info_vram_used")) or "") or 0
            vt = _opt_int(read_trim(os.path.join(dev, "mem_info_vram_total")) or "") or 0
            sclk = read_trim(os.path.join(dev, "pp_dpm_sclk"))
            if sclk:
                cmhz, cmax = parse_pp_dpm_sclk(sclk)
            else:
                cmhz = _opt_int(read_trim("/sys/class/drm/%s/gt_cur_freq_mhz" % card)
                                or read_trim(os.path.join(dev, "tile0/gt0/freq0/cur_freq")) or "")
                cmax = _opt_int(read_trim("/sys/class/drm/%s/gt_max_freq_mhz" % card)
                                or read_trim(os.path.join(dev, "tile0/gt0/freq0/max_freq")) or "")
            tc, pw, pl, fp = _read_hwmon(dev)
            unified = (vt == 0) or (vendor == "intel" and vt < 512 * MIB)
            gpus.append({
                "id": gid, "index": idx, "name": name, "vendor": vendor, "driver": driver, "unified": unified,
                "util_pct": round(util, 1),
                "mem_util_pct": round((vu / vt) * 100.0, 1) if vt else None,
                "mem_used_mb": vu // MIB, "mem_total_mb": vt // MIB,
                "temp_c": tc, "power_w": pw, "power_limit_w": pl,
                "clock_mhz": cmhz, "clock_max_mhz": cmax, "fan_pct": fp,
                "pstate": None, "jobs_per_s": None, "engines": [],
            })
    if not gpus:
        return [], []
    prev_procs = prev.get("procs") if isinstance(prev.get("procs"), dict) else {}
    by_gp = {}
    gpu_eng = {}
    raw_drm = []
    my_uid = os.getuid()
    try:
        proc_it = os.scandir("/proc")
    except OSError:
        proc_it = None
    if proc_it is not None:
        with proc_it:
            for ent in proc_it:
                if not ent.name.isdigit():
                    continue
                pid = int(ent.name)
                try:
                    if my_uid != 0 and ent.stat().st_uid != my_uid:
                        continue
                except OSError:
                    continue
                if _is_kthread_statm(pid):
                    continue
                fd_dir = "/proc/%d/fd" % pid
                try:
                    it = os.scandir(fd_dir)
                except OSError:
                    continue
                seen_c = set()
                count = 0
                with it:
                    for e in it:
                        count += 1
                        if count > 1024:
                            break
                        try:
                            target = os.readlink(e.path)
                        except OSError:
                            continue
                        if not target.startswith("/dev/dri/"):
                            continue
                        txt = read_trim("/proc/%d/fdinfo/%s" % (pid, e.name), CAP_FDINFO)
                        if not txt:
                            continue
                        info = parse_drm_fdinfo_full(txt)
                        if not info:
                            continue
                        ck = (info["driver"], info["pdev"], info["client_id"])
                        if ck in seen_c:
                            continue
                        seen_c.add(ck)
                        raw_drm.append((pid, info))
    meta = _collect_proc_ancestry_meta([p for p, _ in raw_drm])
    for pid, info in dedup_drm_clients(raw_drm, meta):
        gidx = _match_drm_gpu_index(info["driver"], info["pdev"], gpus, pdev_to_gpu, driver_to_gpu)
        if gidx is None:
            continue
        skey = "%s:%s:%s" % (info["driver"], info["pdev"], info["client_id"])
        rec = by_gp.setdefault((gidx, pid), [0, {}])
        rec[0] += info["resident_bytes"]
        if info["engines_ns"]:
            next_procs[skey] = dict(info["engines_ns"])
        prev_e = prev_procs.get(skey) if isinstance(prev_procs.get(skey), dict) else {}
        for ename, ns in info["engines_ns"].items():
            if dt_s is not None and isinstance(prev_e.get(ename), int) and ns >= prev_e[ename]:
                pct = max(0.0, min(100.0, (ns - prev_e[ename]) / (dt_s * 1e7)))
                if pct >= 0.05:
                    rec[1][ename] = rec[1].get(ename, 0.0) + pct
                    gpu_eng[(gidx, ename)] = gpu_eng.get((gidx, ename), 0.0) + pct
    for gidx, g in enumerate(gpus):
        engs = [{"name": en, "pct": round(min(100.0, pct), 1)}
                for (gi, en), pct in gpu_eng.items() if gi == gidx]
        engs.sort(key=lambda x: -x["pct"])
        if engs and engs[0]["pct"] > g["util_pct"] and (g["util_pct"] < 1.0 or g["vendor"] == "intel"):
            g["util_pct"] = engs[0]["pct"]
        g["engines"] = engs
    procs = []
    for (gidx, pid), (rbytes, emap) in by_gp.items():
        mmb = rbytes // MIB
        mpct = min(100.0, max(emap.values())) if emap else 0.0
        if mmb == 0 and mpct < 0.1:
            continue
        has_c = emap.get("Compute", 0.0) >= 0.1
        has_g = any(k != "Compute" and v >= 0.1 for k, v in emap.items())
        kind = "C+G" if (has_c and has_g) else ("C" if has_c else "G")
        name, detail = _gpu_proc_detail(pid, "")
        engs = {k: round(min(100.0, v), 1) for k, v in emap.items()}
        procs.append({
            "gpu_id": gpus[gidx]["id"], "pid": pid, "name": name, "detail": detail,
            "kind": kind, "gpu_pct": round(mpct, 1), "mem_mb": mmb,
            "enc_pct": None, "dec_pct": engs.get("Video"), "engines": engs,
        })
    return gpus, procs


def cmd_gpus():
    now = int(time.time() * 1000)
    prev = read_json(runtime(), GPU_SAMPLE)
    if not isinstance(prev, dict):
        prev = {}
    pts = prev.get("ts_ms")
    dt_s = ((now - pts) / 1000.0) if (isinstance(pts, int) and now >= pts) else None
    if dt_s is not None and not (0.2 <= dt_s <= 30.0):
        dt_s = None
    gpus, procs = _collect_nvidia()
    next_agx, next_procs = {}, {}
    dg, dp = _collect_drm(bool(gpus), prev, dt_s, next_agx, next_procs)
    base = len(gpus)
    for i, g in enumerate(dg):
        g["index"] = base + i
        gpus.append(g)
    procs.extend(dp)
    if next_agx or next_procs:
        d = runtime()
        if d:
            d.write_atomic(GPU_SAMPLE, json.dumps({"ts_ms": now, "agx": next_agx, "procs": next_procs},
                                                  separators=(",", ":")).encode())
    procs.sort(key=lambda p: (-p["gpu_pct"], -p["mem_mb"], p["pid"]))
    print(json.dumps({"gpus": gpus, "procs": procs[:128]}, separators=(",", ":")))


# ---------- main ----------

def usage():
    warn("usage: task-manager <state [--brief]|freeze T|thaw T|focus T|kill T|freeze-pid T|thaw-pid T|"
         "kill-pid T|procs T|governor-explain|governor-release|reclaim|pref K V|popup [0|1]|binds|"
         "veil-lock|veil-sync [--force-z]|shell-reset [force|list]|history|watch [--lifeline]|follow>"
         "  (T = PID or PID:START)")
    sys.exit(1)


# ---------- App Parking ("Aparcar / Shelve") + Persistent Shelf ----------

_PARK_FILE = "parked.json"
_PARK_LOCK = "parked.lock"
_PARK_THUMBS = "parked-thumbs"
_PARK_MAX = 48
_PARK_SPECIAL_PREFIX = "special:tm-parked-"


def park_valid_id(entry_id):
    return (
        isinstance(entry_id, str)
        and 1 <= len(entry_id) <= 48
        and all(c.isalnum() or c in "_-" for c in entry_id)
    )


def _park_valid_special(name):
    if not isinstance(name, str) or len(name) > 72 or not name.startswith(_PARK_SPECIAL_PREFIX):
        return False
    rest = name[len(_PARK_SPECIAL_PREFIX):]
    return bool(rest) and all(c.isalnum() or c in "_-" for c in rest)


def _park_thumbs_dir():
    rt = xdg_runtime()
    if not rt:
        return None
    base = os.path.join(rt, "omarchy-task-manager")
    tdir = os.path.join(base, _PARK_THUMBS)
    try:
        os.makedirs(tdir, mode=0o700, exist_ok=True)
        os.chmod(tdir, 0o700)
        return tdir
    except OSError:
        return None


def _park_valid_thumb(path):
    rt = xdg_runtime()
    if not rt or not isinstance(path, str):
        return False
    prefix = os.path.join(rt, "omarchy-task-manager", _PARK_THUMBS, "thumb-")
    return path.startswith(prefix) and path.endswith(".png") and ".." not in path and "\0" not in path


def _park_validate_window(w):
    if not isinstance(w, dict):
        return None
    addr = w.get("address", "")
    sws = w.get("special_ws", "")
    if not valid_address(addr) or not _park_valid_special(sws):
        return None
    thumb = w.get("thumb", "")
    if thumb and not _park_valid_thumb(thumb):
        thumb = ""
    at = w.get("at") if isinstance(w.get("at"), list) and len(w.get("at")) == 2 else [0, 0]
    sz = w.get("size") if isinstance(w.get("size"), list) and len(w.get("size")) == 2 else [0, 0]
    mr = w.get("mon_rect") if isinstance(w.get("mon_rect"), list) and len(w.get("mon_rect")) == 4 else [0, 0, 1920, 1080]
    return {
        "address": addr,
        "stable_id": str(w.get("stable_id") or "")[:64],
        "special_ws": sws,
        "title": str(w.get("title") or "")[:240],
        "class": str(w.get("class") or "")[:128],
        "ws": int(w.get("ws") or 1),
        "monitor": str(w.get("monitor") or "")[:64],
        "mon_rect": [int(x) for x in mr],
        "floating": bool(w.get("floating", False)),
        "pinned": bool(w.get("pinned", False)),
        "fullscreen": max(0, min(3, int(w.get("fullscreen") or 0))),
        "fullscreen_client": max(0, min(3, int(w.get("fullscreen_client") or 0))),
        "at": [int(at[0]), int(at[1])],
        "size": [int(sz[0]), int(sz[1])],
        "thumb": thumb,
    }


def _park_validate_entry(raw):
    if not isinstance(raw, dict):
        return None
    eid = raw.get("id", "")
    app = raw.get("app", "")
    if not park_valid_id(eid) or not isinstance(app, str) or not app or len(app) > 128:
        return None
    wins = [_park_validate_window(w) for w in (raw.get("windows") or [])[:64]]
    wins = [w for w in wins if w is not None]
    if not wins:
        return None
    p0 = wins[0]
    return {
        "id": eid,
        "app": app,
        "title": str(raw.get("title") or p0["title"])[:240],
        "class": str(raw.get("class") or p0["class"])[:128],
        "desktop_id": str(raw.get("desktop_id") or "")[:128],
        "pid": max(0, int(raw.get("pid") or 0)),
        "start": max(0, int(raw.get("start") or 0)),
        "exe": str(raw.get("exe") or "")[:512],
        "cgroup": str(raw.get("cgroup") or "")[:512],
        "frozen": bool(raw.get("frozen", False)),
        "ram_mb": max(0, int(raw.get("ram_mb") or 0)),
        "saved_ram_mb": max(0, int(raw.get("saved_ram_mb") or 0)),
        "parked_at": max(0, int(raw.get("parked_at") or 0)),
        "parked_at_ticks": max(0, int(raw.get("parked_at_ticks") or 0)),
        "window_count": len(wins),
        "thumb": p0["thumb"],
        "workspace": p0["ws"],
        "monitor": p0["monitor"],
        "at": p0["at"],
        "size": p0["size"],
        "mon_rect": p0["mon_rect"],
        "windows": wins,
    }


def park_read_entries():
    d = runtime()
    if not d:
        return []
    raw = d.read_string(_PARK_FILE)
    if not raw:
        return []
    try:
        doc = json.loads(raw)
    except Exception:
        return []
    if not isinstance(doc, dict):
        return []
    cur_sig = hypr_instance_signature() if "hypr_instance_signature" in globals() else os.environ.get("HYPRLAND_INSTANCE_SIGNATURE", "")
    saved_sig = doc.get("instance", "")
    if saved_sig and cur_sig and saved_sig != cur_sig:
        return []
    out_entries = []
    for item in (doc.get("entries") or [])[:_PARK_MAX]:
        v = _park_validate_entry(item)
        if v is not None:
            out_entries.append(v)
    return out_entries


def park_window_addrs():
    addrs = set()
    for e in park_read_entries():
        for w in e["windows"]:
            addrs.add(w["address"])
    return addrs


def _park_write_entries(d, entries):
    sig = os.environ.get("HYPRLAND_INSTANCE_SIGNATURE", "")
    payload = {"v": 1, "instance": sig, "entries": entries[:_PARK_MAX]}
    try:
        d.write_atomic(_PARK_FILE, (json.dumps(payload, separators=(",", ":")) + "\n").encode())
        return True
    except OSError:
        return False


def _park_with_lock(fn):
    d = runtime()
    if not d:
        return None
    fd = None
    deadline = time.monotonic() + 2.0
    try:
        while fd is None:
            fd = d.try_lock(_PARK_LOCK)
            if fd is None:
                if time.monotonic() >= deadline:
                    return None
                time.sleep(0.02)
        return fn(d, park_read_entries())
    except OSError:
        return None
    finally:
        if fd is not None:
            os.close(fd)


def _park_remove_thumbs(entry):
    for w in entry.get("windows", []):
        t = w.get("thumb", "")
        if t and _park_valid_thumb(t):
            try:
                os.unlink(t)
            except OSError:
                pass


def _park_capture_thumb(stable_id, dest):
    if not stable_id or len(stable_id) > 64 or not all(c.isalnum() or c in "-_." for c in stable_id):
        return False
    tmp = dest + ".tmp.png"
    try:
        res = subprocess.run(
            ["grim", "-T", stable_id, "-s", "0.5", "-l", "1", tmp],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            timeout=0.7,
        )
        if res.returncode == 0 and os.path.exists(tmp):
            os.chmod(tmp, 0o600)
            os.replace(tmp, dest)
            return True
    except Exception:
        pass
    try:
        os.unlink(tmp)
    except OSError:
        pass
    return False


def _park_reconcile():
    def _op(d, entries):
        if not entries:
            return []
        clients = hypr_query("clients") or []
        live_addrs = {c.get("address") for c in clients if isinstance(c, dict)}
        kept = []
        changed = False
        for e in entries:
            alive = start_time(e["pid"]) == e["start"]
            e["windows"] = [w for w in e["windows"] if w["address"] in live_addrs]
            if not alive or not e["windows"]:
                _park_remove_thumbs(e)
                changed = True
            else:
                kept.append(e)
        if changed:
            _park_write_entries(d, kept)
        return kept
    res = _park_with_lock(_op)
    return res if res is not None else park_read_entries()


def cmd_parked():
    out(_park_reconcile())


def cmd_park(pid):
    st = start_time(pid)
    if st is None:
        out({"ok": False, "status": "gone"})
        return
    if is_protected_pid(pid):
        out({"ok": False, "status": "protected"})
        return
    app = fresh_comm(pid)
    cg_info = proc_cgroup(pid)
    scope_cg = ""
    if cg_info and scope_safe_to_freeze(cg_info[0], cg_info[1]):
        scope_cg = cg_info[0]
        pids = scope_all_procs(scope_cg) or [pid]
    else:
        pids = [pid]
    pid_set = set(pids)
    clients = hypr_query("clients") or []
    mons_raw = hypr_query("monitors") or []
    mons = {}
    for m in mons_raw:
        if isinstance(m, dict):
            sc = max(0.5, float(m.get("scale") or 1.0))
            mons[int(m.get("id") or 0)] = (
                str(m.get("name") or ""),
                [int(m.get("x") or 0), int(m.get("y") or 0), int(round(int(m.get("width") or 1920) / sc)), int(round(int(m.get("height") or 1080) / sc))],
            )
    act_ws = hypr_query("activeworkspace")
    active_ws = int(act_ws.get("id") or 1) if isinstance(act_ws, dict) and int(act_ws.get("id") or 0) > 0 else 1
    matched = [
        c for c in clients
        if isinstance(c, dict)
        and c.get("mapped", True)
        and int(c.get("pid") or 0) in pid_set
        and not str((c.get("workspace") or {}).get("name") or "").startswith(_PARK_SPECIAL_PREFIX)
    ]
    if not matched:
        out({"ok": False, "status": "no_window"})
        return
    matched.sort(key=lambda c: int(c.get("focusHistoryID") or 999999))
    slug = "".join(ch for ch in app.lower() if ch.isalnum())[:10] or "app"
    eid = f"pk_{slug}_{pid}_{int(time.time() * 1000) % 1000000:06d}"
    tdir = _park_thumbs_dir()
    pwins = []
    for idx, c in enumerate(matched):
        addr = c.get("address", "")
        if not valid_address(addr):
            continue
        sid = str(c.get("stableId") or "")
        ws = int((c.get("workspace") or {}).get("id") or active_ws)
        if ws <= 0:
            ws = active_ws
        mname, mrect = mons.get(int(c.get("monitor") or 0), ("", [0, 0, 1920, 1080]))
        thumb = ""
        if idx < 4 and tdir:
            tp = os.path.join(tdir, f"thumb-{eid}-{idx}.png")
            if _park_capture_thumb(sid, tp):
                thumb = tp
        pwins.append({
            "address": addr,
            "stable_id": sid,
            "special_ws": f"{_PARK_SPECIAL_PREFIX}{eid}-{idx}",
            "title": str(c.get("title") or app)[:240],
            "class": str(c.get("class") or app)[:128],
            "ws": ws,
            "monitor": mname,
            "mon_rect": mrect,
            "floating": bool(c.get("floating", False)),
            "pinned": bool(c.get("pinned", False)),
            "fullscreen": max(0, min(3, int(c.get("fullscreen") or 0))),
            "fullscreen_client": max(0, min(3, int(c.get("fullscreenClient") or 0))),
            "at": [int((c.get("at") or [0, 0])[0]), int((c.get("at") or [0, 0])[1])],
            "size": [int((c.get("size") or [0, 0])[0]), int((c.get("size") or [0, 0])[1])],
            "thumb": thumb,
        })
    if not pwins:
        out({"ok": False, "status": "no_window"})
        return
    try:
        exe = os.readlink(f"/proc/{pid}/exe").removesuffix(" (deleted)")
    except OSError:
        exe = ""
    entry = _park_validate_entry({
        "id": eid,
        "app": app,
        "title": pwins[0]["title"],
        "class": pwins[0]["class"],
        "desktop_id": pwins[0]["class"],
        "pid": pid,
        "start": st,
        "exe": exe,
        "cgroup": scope_cg,
        "frozen": False,
        "ram_mb": 0,
        "saved_ram_mb": 0,
        "parked_at": int(time.time()),
        "parked_at_ticks": int(round(float((read_trim("/proc/uptime", 64) or "0").split()[0]) * (os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100))),
        "windows": pwins,
    })
    if not _park_with_lock(lambda d, es: _park_write_entries(d, [entry] + [x for x in es if not (x["pid"] == pid and x["start"] == st)])):
        _park_remove_thumbs(entry)
        out({"ok": False, "status": "save_error"})
        return
    can_freeze = app not in EXCLUDE_COMMS and app not in PROTECT_COMMS
    if can_freeze and scope_cg:
        anr_suppress_once()
        if cg_write(scope_cg, "cgroup.freeze", "1"):
            entry["frozen"] = True
            _park_with_lock(lambda d, es: _park_write_entries(d, [entry if x["id"] == eid else x for x in es]))
    cmds = []
    for w in pwins:
        cmds.append(f'dispatch hl.dsp.window.set_prop({{ prop = "no_anim", value = "1", window = "address:{w["address"]}" }})')
        if w["pinned"]:
            cmds.append(f'dispatch hl.dsp.window.pin({{ window = "address:{w["address"]}" }})')
        if w["fullscreen"] > 0:
            cmds.append(f'dispatch hl.dsp.window.fullscreen({{ mode = 0, window = "address:{w["address"]}" }})')
        cmds.append(f'dispatch hl.dsp.window.move({{ workspace = "{w["special_ws"]}", follow = false, window = "address:{w["address"]}" }})')
    cmds.append(f'dispatch hl.dsp.focus({{ workspace = "{active_ws}" }})')
    hypr_batch(cmds)
    out({"ok": True, "status": "parked", "entry": entry})


def _park_unpark_one(eid, focus_origin=True):
    if not park_valid_id(eid):
        return None
    entries = park_read_entries()
    entry = next((e for e in entries if e["id"] == eid), None)
    if entry is None:
        return None
    cmds = []
    for idx, w in enumerate(entry["windows"]):
        addr = w["address"]
        cmds.append(f'dispatch hl.dsp.window.set_prop({{ prop = "no_anim", value = "1", window = "address:{addr}" }})')
        cmds.append(f'dispatch hl.dsp.window.move({{ workspace = "{max(1, w["ws"])}", follow = false, window = "address:{addr}" }})')
        if w["floating"]:
            cmds.append(f'dispatch hl.dsp.window.resize({{ window = "address:{addr}", x = {max(120, w["size"][0])}, y = {max(80, w["size"][1])} }})')
            cmds.append(f'dispatch hl.dsp.window.move({{ window = "address:{addr}", x = {w["at"][0]}, y = {w["at"][1]} }})')
        if w["pinned"]:
            cmds.append(f'dispatch hl.dsp.window.pin({{ window = "address:{addr}" }})')
        if w["fullscreen"] > 0:
            mode = 0 if w["fullscreen"] >= 2 else 1
            cmds.append(f'dispatch hl.dsp.window.fullscreen({{ mode = {mode}, window = "address:{addr}" }})')
    if focus_origin and entry["windows"]:
        p0 = entry["windows"][0]
        cmds.append(f'dispatch hl.dsp.focus({{ workspace = "{max(1, p0["ws"])}" }})')
        cmds.append(f'dispatch hl.dsp.window.focus({{ window = "address:{p0["address"]}" }})')
        cmds.append(f'dispatch hl.dsp.window.alter_zorder({{ mode = "top", window = "address:{p0["address"]}" }})')
    if cmds:
        hypr_batch(cmds)
    if entry["frozen"] and entry["cgroup"]:
        cg_write(entry["cgroup"], "cgroup.freeze", "0")
    _park_remove_thumbs(entry)
    _park_with_lock(lambda d, es: _park_write_entries(d, [x for x in es if x["id"] != eid]))
    return entry


def cmd_unpark(arg):
    if arg == "--all":
        ids = [e["id"] for e in park_read_entries()]
        restored = [e for e in (_park_unpark_one(i, False) for i in ids) if e]
        out({"ok": True, "status": "unparked_all", "entries": restored})
        return
    e = _park_unpark_one(arg, True)
    if e:
        out({"ok": True, "status": "unparked", "entry": e})
    else:
        out({"ok": False, "status": "not_found"})


def cmd_park_close(eid):
    if not park_valid_id(eid):
        out({"ok": False, "status": "invalid_id"})
        return
    entry = next((e for e in park_read_entries() if e["id"] == eid), None)
    if not entry:
        out({"ok": False, "status": "not_found"})
        return
    if entry["frozen"] and entry["cgroup"]:
        cg_write(entry["cgroup"], "cgroup.freeze", "0")
    cmds = [f'dispatch hl.dsp.window.close({{ window = "address:{w["address"]}" }})' for w in entry["windows"]]
    if cmds:
        hypr_batch(cmds)
    wanted = {w["address"] for w in entry["windows"]}
    deadline = time.monotonic() + 2.5
    rem = len(wanted)
    while time.monotonic() < deadline:
        time.sleep(0.12)
        live = {c.get("address") for c in (hypr_query("clients") or []) if isinstance(c, dict)}
        rem = sum(1 for a in wanted if a in live)
        if rem == 0:
            break
    if rem > 0:
        restored = _park_unpark_one(eid, True) or entry
        out({"ok": True, "status": "prompting", "entry": restored})
        return
    _park_remove_thumbs(entry)
    _park_with_lock(lambda d, es: _park_write_entries(d, [x for x in es if x["id"] != eid]))
    out({"ok": True, "status": "closed", "id": eid})


def cmd_park_relaunch_resolve(eid, choice, new_pid_arg=None):
    np = 0
    ns = 0
    if new_pid_arg:
        parts = new_pid_arg.split(":", 1)
        if parts[0].isdigit():
            np = int(parts[0])
            ns = int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 0
    if choice == "restore":
        if np > 1 and (ns == 0 or start_time(np) == ns):
            try:
                os.kill(np, signal.SIGTERM)
                os.kill(np, signal.SIGCONT)
            except OSError:
                pass
        cmd_unpark(eid)
    elif choice == "new":
        cmd_park_close(eid)
        if np > 1 and (ns == 0 or start_time(np) == ns):
            try:
                os.kill(np, signal.SIGCONT)
            except OSError:
                pass
    else:
        out({"ok": False, "status": "bad_choice"})

def main(args):
    if not args:
        usage()

    def one():
        if len(args) != 2:
            usage()
        t = parse_target(args[1])
        if t is None:
            usage()
        return t

    cmd = args[0]
    targeted = {
        "freeze": cmd_freeze, "thaw": cmd_thaw,
        "focus": cmd_focus, "kill": cmd_kill, "freeze-pid": cmd_freeze_pid,
        "thaw-pid": cmd_thaw_pid, "kill-pid": cmd_kill_pid, "procs": cmd_procs,
        "inspect": cmd_inspect,
    }
    if cmd == "state" and args[1:] in ([], ["--brief"]):
        cmd_state(args[1:] == ["--brief"])
    elif cmd == "inspect" and len(args) == 3 and args[1] == "--name":
        cmd_inspect_by_name(args[2])
    elif cmd in targeted:
        targeted[cmd](one())
    elif cmd == "search" and len(args) == 2:
        cmd_search(args[1])
    elif cmd == "parked" and len(args) == 1:
        cmd_parked()
    elif cmd == "park" and len(args) == 2:
        t = parse_target(args[1])
        if t is None:
            usage()
        verify(t)
        cmd_park(t[0])
    elif cmd == "unpark" and len(args) == 2:
        cmd_unpark(args[1])
    elif cmd == "park-close" and len(args) == 2:
        cmd_park_close(args[1])
    elif cmd == "park-relaunch-resolve" and len(args) in (3, 4):
        cmd_park_relaunch_resolve(args[1], args[2], args[3] if len(args) == 4 else None)
    elif cmd == "governor-release":
        print("released %d" % governor_release())
    elif cmd == "governor-explain":
        cmd_governor_explain()
    elif cmd == "reclaim" and len(args) == 1:
        cmd_reclaim()
    elif cmd == "veil-sync" and args[1:] in ([], ["--force-z"]):
        cmd_veil_sync(args[1:] == ["--force-z"])
    elif cmd == "watch" and len(args) <= 2 and args[1:] in ([], ["--lifeline"]):
        cmd_watch(args[1:] == ["--lifeline"])
    elif cmd == "follow":
        cmd_follow()
    elif cmd == "veil-lock":
        cmd_veil_lock()
    elif cmd == "popup" and len(args) <= 2:
        cmd_popup(args[1] if len(args) == 2 else None)
    elif cmd == "binds":
        cmd_binds()
    elif cmd == "history":
        cmd_history()
    elif cmd == "gpus" and len(args) == 1:
        cmd_gpus()
    elif cmd == "probe" and args[1:] in ([], ["--json"]):
        cmd_probe()
    elif cmd == "pref" and len(args) == 3:
        cmd_pref(args[1], args[2])
    elif cmd == "prefs-batch" and len(args) >= 2:
        cmd_prefs_batch(args[1:])
    elif cmd == "rule" and len(args) == 3:
        cmd_rule(args[1], args[2])
    elif cmd == "shell-reset" and args[1:] in ([], ["force"], ["list"]):
        if args[1:] == ["list"]:
            cmd_shell_reset_list()
        else:
            cmd_shell_reset(args[1:] == ["force"])
    else:
        usage()


def run():
    # Same process name as the Rust engine: excluded from every list, and
    # recognisable in ps/top.
    write_kernel("/proc/self/comm", "task-manager")
    try:
        main(sys.argv[1:])
        sys.stdout.flush()
    except BrokenPipeError:
        sys.exit(0)
