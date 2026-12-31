//! omarchy-task-manager engine.
//!
//! Usage:
//!   task-manager state          JSON: {mem:{...}, monitors:[...], apps:[...]}
//!   task-manager freeze T       freeze app + squeeze its RAM (memory.high)
//!   task-manager thaw T         restore memory.high + resume
//!   task-manager focus T        focus the app's window
//!   task-manager kill T         thaw + SIGTERM, SIGKILL if still alive
//!   task-manager shell-reset [force|list]   restart the Omarchy shell
//!   task-manager reclaim        push cold pages of unfocused apps to zram now
//!   task-manager veil-sync [--force-z]   glue veils to frozen windows
//!
//! T is `PID` or `PID:START` (START = /proc/PID/stat starttime, as printed in
//! the state JSON): with START the command refuses a pid the kernel reused.
//!
//! Freeze = the cgroup v2 freezer of the app's scope (atomic per app), written
//! directly in the user's delegated cgroup subtree. While frozen, memory.high
//! is lowered and its cold pages are reclaimed straight to zram/swap — RAM
//! actually drops without killing the app. Every signal goes through a pidfd.

#[macro_use]
mod json;
mod anr;
mod governor;
mod gpu;
mod hypr;
mod probe;
mod safefs;
mod park;
mod shell;
mod sys;
mod veil;

use json::Value;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::process::{Command, Stdio};

const CGROOT: &str = "/sys/fs/cgroup";
/// Background comm-group floor.
const MIN_BG_RSS_KB: u64 = 30 * 1024;
/// Auto-freeze never targets apps smaller than this.
const MIN_FREEZE_MB: u64 = 100;
/// Drain of a freshly frozen app: memory.reclaim chunks, how many, and the
/// wall-clock deadline for one freeze.
const FREEZE_DRAIN_CHUNK: u64 = 256 * 1024 * 1024;
const FREEZE_DRAIN_CHUNKS: u32 = 4;
const FREEZE_DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_millis(1500);
/// Longest string field handed to the QML (titles, names, units).
const FIELD_CAP: usize = 256;
/// Most rows of each list in the state JSON.
const MAX_APPS: usize = 256;
const MAX_CLIENTS: usize = 1024;
/// Read caps for kernel files.
const CAP_DEFAULT: u64 = 1024 * 1024;
const CAP_STATUS: u64 = 64 * 1024;
const CAP_CMDLINE: u64 = 256 * 1024;

/// Never touch the compositor, shell, audio stack, or terminals (a frozen
/// terminal would freeze the shell/agent running inside it).
const EXCLUDE_COMMS: &[&str] = &[
    "Hyprland",
    "quickshell",
    "qs",
    "pipewire",
    "wireplumber",
    "waybar",
    "hyprpaper",
    "hypridle",
    "hyprlock",
    "uwsm",
    "dbus-broker",
    "systemd",
    "foot",
    "alacritty",
    "kitty",
    "ghostty",
    "wezterm",
    "bash",
    "zsh",
    "fish",
    "task-manager",
    // Hyprland's own dialogs (ANR, permissions): freezing one leaks its EGL
    // memory and can cascade.
    "hyprland-dialog",
];

fn current_uid() -> u32 {
    sys::uid()
}

fn runtime() -> Option<safefs::Dir> {
    match safefs::runtime() {
        Ok(d) => Some(d),
        Err(e) => {
            eprintln!("task-manager: runtime dir unavailable: {e}");
            None
        }
    }
}

fn state_dir() -> Option<safefs::Dir> {
    match safefs::state() {
        Ok(d) => Some(d),
        Err(e) => {
            eprintln!("task-manager: state dir unavailable: {e}");
            None
        }
    }
}

/// Truncate to FIELD_CAP chars (char boundary safe).
fn cap_str(s: &str) -> String {
    s.chars().take(FIELD_CAP).collect()
}

/// Run a helper with a deadline; stdout/stderr discarded. Returns success.
fn run_bounded(prog: &str, args: &[&str], secs: u64) -> bool {
    let Ok(mut child) = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Run a helper with a deadline and return its stdout (at most `cap` bytes)
/// when it exits successfully. Absolute paths only: no PATH lookup.
fn run_capture(prog: &str, args: &[&str], timeout_ms: u64, cap: usize) -> Option<String> {
    use std::io::Read;
    if !prog.starts_with('/') || !std::path::Path::new(prog).is_file() {
        return None;
    }
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    let mut out = Vec::new();
    child.stdout.take()?.take(cap as u64).read_to_end(&mut out).ok()?;
    String::from_utf8(out).ok()
}

#[derive(Clone)]
struct Win {
    pid: u64,
    address: String,
    title: String,
    /// Window class (app id): the card looks up the app's icon with it.
    class: String,
    x: i64,
    y: i64,
    w: i64,
    h: i64,
    ws: i64,
    monitor: String,
    pinned: bool,
    fullscreen: bool,
    focus_history_id: i64,
}

/// One monitor from `j/monitors`. `client.monitor` is this `id` (NOT the
/// array index: ids are not contiguous after a hotplug).
#[derive(Clone, Debug, PartialEq, Default)]
struct Mon {
    id: i64,
    name: String,
    ws: i64,
    /// Open special workspace on this monitor (0 = none).
    special_ws: i64,
    special_name: String,
    x: i64,
    y: i64,
    focused: bool,
    w: i64,
    h: i64,
}

fn parse_monitors(v: &Value) -> Vec<Mon> {
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .take(64)
        .filter_map(|m| {
            let int = |k: &str| m.get(k).and_then(Value::as_i64).unwrap_or(0);
            let ws_id = |k: &str| m.get(k).and_then(|w| w.get("id")).and_then(Value::as_i64).unwrap_or(0);
            let special_ws = ws_id("specialWorkspace");
            Some(Mon {
                id: m.get("id").and_then(Value::as_i64).unwrap_or(-1),
                name: cap_str(m.get("name")?.as_str()?),
                ws: ws_id("activeWorkspace"),
                special_ws,
                special_name: if special_ws != 0 {
                    cap_str(m.get("specialWorkspace").and_then(|w| w.get("name")).and_then(Value::as_str).unwrap_or(""))
                } else {
                    String::new()
                },
                x: int("x"),
                y: int("y"),
                focused: m.get("focused").and_then(Value::as_bool).unwrap_or(false),
                w: int("width"),
                h: int("height"),
            })
        })
        .collect()
}

fn monitors() -> Vec<Mon> {
    hypr::query("monitors").map(|v| parse_monitors(&v)).unwrap_or_default()
}

fn clients(mons: &[Mon]) -> Vec<Win> {
    clients_opt(mons).unwrap_or_default()
}

/// Mapped windows; None when the compositor did not answer.
fn clients_opt(mons: &[Mon]) -> Option<Vec<Win>> {
    hypr::query("clients").map(|v| parse_wins(&v, mons))
}

/// Complete set of mapped client pids from `j/clients` (no MAX_CLIENTS cap,
/// for safety checks). None when the reply is not an array or any mapped
/// client lacks a valid pid.
fn all_client_pids_from(v: &Value) -> Option<std::collections::BTreeSet<u64>> {
    let arr = v.as_array()?;
    let mut out = std::collections::BTreeSet::new();
    for c in arr {
        if !c.is_object() {
            return None;
        }
        if !c.get("mapped").and_then(Value::as_bool).unwrap_or(true) {
            continue;
        }
        let pid = c.get("pid").and_then(Value::as_i64).filter(|p| *p > 0)?;
        out.insert(pid as u64);
    }
    Some(out)
}

fn all_client_pids() -> Option<std::collections::BTreeSet<u64>> {
    hypr::query("clients").and_then(|v| all_client_pids_from(&v))
}

/// Mapped windows of `j/clients`; `monitor` resolved by monitor id.
fn parse_wins(v: &Value, mons: &[Mon]) -> Vec<Win> {
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .take(MAX_CLIENTS)
        .filter(|c| c.get("mapped").and_then(Value::as_bool).unwrap_or(true))
        .filter_map(|c| {
            let at = c.get("at")?.as_array()?;
            let size = c.get("size")?.as_array()?;
            let monitor = c
                .get("monitor")
                .and_then(Value::as_i64)
                .and_then(|id| mons.iter().find(|m| m.id == id))
                .map(|m| m.name.clone())
                .unwrap_or_default();
            Some(Win {
                pid: c.get("pid")?.as_u64()?,
                address: c
                    .get("address")?
                    .as_str()
                    .filter(|a| hypr::valid_address(a))?
                    .to_string(),
                title: c
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(60)
                    .collect(),
                class: c
                    .get("class")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(128)
                    .collect(),
                x: at.first().and_then(Value::as_i64).unwrap_or(0),
                y: at.get(1).and_then(Value::as_i64).unwrap_or(0),
                w: size.first().and_then(Value::as_i64).unwrap_or(0),
                h: size.get(1).and_then(Value::as_i64).unwrap_or(0),
                ws: c
                    .get("workspace")
                    .and_then(|w| w.get("id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                monitor,
                pinned: c.get("pinned").and_then(Value::as_bool).unwrap_or(false),
                fullscreen: veil::fs_covering(c.get("fullscreen")),
                focus_history_id: c
                    .get("focusHistoryID")
                    .and_then(Value::as_i64)
                    .unwrap_or(i64::MAX),
            })
        })
        .collect()
}

/// Bounded read of a kernel file (/proc, /sys), trimmed.
fn read_trim(path: &str) -> Option<String> {
    read_capped(path, CAP_DEFAULT)
}

fn read_capped(path: &str, cap: u64) -> Option<String> {
    let b = safefs::read_kernel(path, cap)?;
    Some(String::from_utf8_lossy(&b).trim().to_string())
}

fn proc_cgroup(pid: u64) -> Option<(String, String)> {
    let raw = read_trim(&format!("/proc/{pid}/cgroup"))?;
    let path = raw.split("::").nth(1)?.to_string();
    let unit = path.trim_end_matches('/').rsplit('/').next()?.to_string();
    Some((path, unit))
}

/// A delegated leaf the freezer may stop as a whole: a .scope or .service
/// of ours, outside the session, not our own daemon, and holding no process
/// that must never stop (a shared terminal scope with `ghostty` in it stays
/// safe; `app-*.scope` and agent scopes like `t3code-acp-*.scope` qualify).
fn scope_safe_pure(cgpath: &str, unit: &str, comms: &[String]) -> bool {
    cg_path_ok(cgpath)
        && (unit.ends_with(".scope") || unit.ends_with(".service"))
        && !cgpath.contains("/session.slice/")
        && !cgpath.ends_with("/init.scope")
        && !cgpath.contains("omarchy-task-manager")
        && !comms.iter().any(|c| {
            governor::PROTECT_COMMS.contains(&c.as_str()) || EXCLUDE_COMMS.contains(&c.as_str())
        })
}

thread_local! {
    static SAFE_SCOPES: std::cell::RefCell<(Option<std::time::Instant>, BTreeMap<String, bool>)> =
        const { std::cell::RefCell::new((None, BTreeMap::new())) };
}

/// scope_safe_pure on the live cgroup, fresh (no memo): every process of
/// the scope AND of every sub-cgroup below it (freezing a cgroup freezes
/// its whole subtree), plus the shell by executable. Any unreadable
/// membership is unsafe.
fn scope_safe_fresh(cgpath: &str, unit: &str) -> bool {
    match scope_all_procs(cgpath) {
        Some(procs) => {
            let comms: Vec<String> = procs.iter().map(|p| fresh_comm(*p)).collect();
            scope_safe_pure(cgpath, unit, &comms)
                && !procs.iter().any(|p| is_shell_process(*p))
                && !scope_has_fuse(&procs)
        }
        None => false,
    }
}

/// scope_safe_pure on the live cgroup subtree (memoized per PID_TTL).
fn scope_safe_to_freeze(cgpath: &str, unit: &str) -> bool {
    if !cg_path_ok(cgpath) {
        return false;
    }
    if let Some(v) = SAFE_SCOPES.with(|c| {
        let c = c.borrow();
        c.0.filter(|t| t.elapsed() < PID_TTL).and_then(|_| c.1.get(cgpath).copied())
    }) {
        return v;
    }
    // Membership unknown anywhere in the subtree = never safe to freeze.
    let ok = match scope_all_procs(cgpath) {
        Some(procs) => {
            let comms: Vec<String> = procs.iter().map(|p| comm(*p)).collect();
            scope_safe_pure(cgpath, unit, &comms)
                && !procs.iter().any(|p| is_shell_process(*p))
                && !scope_has_fuse(&procs)
        }
        None => false,
    };
    SAFE_SCOPES.with(|c| {
        let mut c = c.borrow_mut();
        if !matches!(c.0, Some(t) if t.elapsed() < PID_TTL) {
            c.0 = Some(std::time::Instant::now());
            c.1.clear();
        }
        c.1.insert(cgpath.to_string(), ok);
    });
    ok
}

/// Members of a cgroup; None when cgroup.procs cannot be read (as opposed
/// to Some(empty) for a cgroup that is really empty).
fn unit_procs_opt(cgpath: &str) -> Option<Vec<u64>> {
    read_trim(&format!("{CGROOT}{cgpath}/cgroup.procs"))
        .map(|s| s.lines().filter_map(|l| l.parse().ok()).collect())
}

/// Bounds of a cgroup subtree walk (a scope has a handful of sub-cgroups).
const TREE_MAX_CGROUPS: usize = 1024;
const TREE_MAX_DEPTH: u32 = 16;

/// Every process of `root` and of all its descendant cgroups, through
/// `children` (sub-cgroup names) and `procs` (cgroup.procs). None on ANY
/// read error or when the tree exceeds the bounds: failed membership reads
/// are always unsafe.
fn tree_procs(
    root: &str,
    children: impl Fn(&str) -> Option<Vec<String>>,
    procs: impl Fn(&str) -> Option<Vec<u64>>,
) -> Option<Vec<u64>> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_string(), 0u32)];
    let mut seen = 0usize;
    while let Some((cg, depth)) = stack.pop() {
        seen += 1;
        if seen > TREE_MAX_CGROUPS || depth > TREE_MAX_DEPTH {
            return None;
        }
        out.extend(procs(&cg)?);
        for c in children(&cg)? {
            stack.push((format!("{cg}/{c}"), depth + 1));
        }
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

/// Sub-cgroup names of `cg` (directories only); None on any error or an
/// odd name.
fn cg_children(cg: &str) -> Option<Vec<String>> {
    let mut v = Vec::new();
    for e in fs::read_dir(format!("{CGROOT}{cg}")).ok()? {
        let e = e.ok()?;
        let ft = e.file_type().ok()?;
        if ft.is_dir() && !ft.is_symlink() {
            let name = e.file_name().into_string().ok()?;
            if name.is_empty() || name == "." || name == ".." || name.contains('/') {
                return None;
            }
            v.push(name);
        }
    }
    Some(v)
}

/// Every process a freeze of `cgpath` stops (the scope and its whole
/// subtree); None when any membership is unreadable.
fn scope_all_procs(cgpath: &str) -> Option<Vec<u64>> {
    if !cg_path_ok(cgpath) {
        return None;
    }
    tree_procs(cgpath, cg_children, unit_procs_opt)
}

/// The Omarchy shell (quickshell, also started as `qs`).
fn is_shell_name(n: &str) -> bool {
    n == "quickshell" || n == "qs"
}

/// A shell process by comm OR executable name (a renamed comm cannot hide
/// it); an upgraded binary reads back as "<path> (deleted)".
pub fn is_shell_process(pid: u64) -> bool {
    if read_trim(&format!("/proc/{pid}/comm")).is_some_and(|c| is_shell_name(&c)) {
        return true;
    }
    fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|p| p.to_string_lossy().trim_end_matches(" (deleted)").to_string())
        .is_some_and(|p| is_shell_name(p.rsplit('/').next().unwrap_or("")))
}

/// Parse a single `/proc/PID/fdinfo/FD` text for DRM/GEM unified GPU memory
/// usage (`Documentation/gpu/drm-usage-stats.rst`). Returns `(client_key, resident_kb)`
/// deduplicated by driver + client id. Handles B, KiB, MiB, GiB units.
#[cfg(test)]
fn parse_drm_fdinfo(text: &str) -> Option<(String, u64)> {
    let mut driver = "";
    let mut client_id = "";
    let mut resident_kb: u64 = 0;
    let mut found_mem = false;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("drm-driver:") {
            driver = v.trim();
        } else if let Some(v) = line.strip_prefix("drm-client-id:") {
            client_id = v.trim();
        } else if line.starts_with("drm-resident-") {
            if let Some((_, rest)) = line.split_once(':') {
                let mut parts = rest.split_whitespace();
                let Some(val) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let kb = match parts.next() {
                    Some("KiB") | Some("kB") => val,
                    Some("MiB") | Some("MB") => val.saturating_mul(1024),
                    Some("GiB") | Some("GB") => val.saturating_mul(1024 * 1024),
                    _ => val / 1024,
                };
                resident_kb = resident_kb.saturating_add(kb);
                found_mem = true;
            }
        }
    }
    if !found_mem || client_id.is_empty() {
        return None;
    }
    Some((format!("{driver}:{client_id}"), resident_kb))
}

/// Attribute each deduplicated `(driver, client-id)` DRM resident total to a
/// single owning pid (the first pid holding that client, so sorted pid lists
/// assign inherited FDs to the parent). The sum of values equals the family
/// DRM total without double-counting shared clients.
#[cfg(test)]
fn drm_clients_to_per_pid(entries: &[(u64, String, u64)]) -> BTreeMap<u64, u64> {
    let mut by_client: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for (pid, key, kb) in entries {
        match by_client.get_mut(key) {
            Some((_, prev_kb)) => {
                if *kb > *prev_kb {
                    *prev_kb = *kb;
                }
            }
            None => {
                by_client.insert(key.clone(), (*pid, *kb));
            }
        }
    }
    let mut per_pid: BTreeMap<u64, u64> = BTreeMap::new();
    for (owner, kb) in by_client.values() {
        let e = per_pid.entry(*owner).or_insert(0);
        *e = e.saturating_add(*kb);
    }
    per_pid
}

/// Look up deduplicated DRM/GEM resident memory (KiB) for a family from the
/// precomputed global owner map (so leaked non-`O_CLOEXEC` FDs are never
/// double-billed across unrelated app families).
fn drm_family_kb_from(pids: &[u64], global: &BTreeMap<u64, u64>) -> u64 {
    let mut seen: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    let mut sum = 0u64;
    for &p in pids {
        if seen.insert(p) {
            if let Some(&kb) = global.get(&p) {
                sum = sum.saturating_add(kb);
            }
        }
    }
    sum
}

/// Filter the global deduplicated DRM owner map down to `pids`.
fn drm_per_pid_kb_from(pids: &[u64], global: &BTreeMap<u64, u64>) -> BTreeMap<u64, u64> {
    let mut out = BTreeMap::new();
    for &p in pids {
        if let Some(&kb) = global.get(&p) {
            out.insert(p, kb);
        }
    }
    out
}

/// Resident DRM/GEM unified GPU memory in KiB per owning pid across a process
/// family, globally deduplicated across all processes of the current user.
fn drm_per_pid_kb(pids: &[u64]) -> BTreeMap<u64, u64> {
    let global = gpu::global_drm_per_pid_kb();
    drm_per_pid_kb_from(pids, &global)
}

/// Cross-namespace check (2 s TTL) for whether any active FUSE connection exists
/// on the host (`/sys/fs/fuse/connections` reflects all mount namespaces).
fn host_has_fuse_connection() -> bool {
    static CACHE: std::sync::Mutex<Option<(std::time::Instant, bool)>> = std::sync::Mutex::new(None);
    if let Ok(g) = CACHE.lock() {
        if let Some((at, val)) = *g {
            if at.elapsed() < std::time::Duration::from_secs(2) {
                return val;
            }
        }
    }
    let has = {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata("/sys/fs/fuse/connections"), fs::metadata("/sys/fs/fuse")) {
            (Ok(cm), Ok(pm)) if cm.dev() != pm.dev() => match fs::read_dir("/sys/fs/fuse/connections") {
                Ok(mut rd) => rd.next().is_some(),
                Err(_) => true,
            },
            // fusectl not mounted (same st_dev as parent sysfs dir) or unreadable: stay conservative.
            _ => true,
        }
    };
    if let Ok(mut g) = CACHE.lock() {
        *g = Some((std::time::Instant::now(), has));
    }
    has
}

/// True when any process in `pids` holds `/dev/fuse` open (e.g. an AppImage
/// FUSE runtime daemon, `rclone`, `squashfuse`) — freezing or throttling such
/// a cgroup can stall or abort FUSE reads and cause `SIGBUS` (`BUS_ADRERR`).
/// Memoized per `(pid, starttime)` for 30 s so repeated governor/state ticks
/// skip redundant `/proc/<pid>/fd/*` `readlink` storms even when portals or
/// AppImages keep FUSE connections active.
pub(crate) fn scope_has_fuse(pids: &[u64]) -> bool {
    if !host_has_fuse_connection() {
        return false;
    }
    static FUSE_MEMO: std::sync::Mutex<BTreeMap<(u64, u64), (std::time::Instant, bool)>> =
        std::sync::Mutex::new(BTreeMap::new());
    let now = std::time::Instant::now();
    for &pid in pids.iter().take(64) {
        let key = start_time(pid).map(|st| (pid, st));
        if let Some(k) = key {
            if let Ok(g) = FUSE_MEMO.lock() {
                if let Some(&(at, val)) = g.get(&k) {
                    if now.duration_since(at) < std::time::Duration::from_secs(30) {
                        if val {
                            return true;
                        }
                        continue;
                    }
                }
            }
        }
        let mut found = false;
        if let Ok(rd) = fs::read_dir(format!("/proc/{pid}/fd")) {
            for ent in rd.flatten().take(1024) {
                if let Ok(target) = fs::read_link(ent.path()) {
                    if target == std::path::Path::new("/dev/fuse") {
                        found = true;
                        break;
                    }
                }
            }
        }
        if let Some(k) = key {
            if let Ok(mut g) = FUSE_MEMO.lock() {
                if g.len() > 2048 {
                    g.retain(|_, (at, _)| now.duration_since(*at) < std::time::Duration::from_secs(30));
                }
                g.insert(k, (now, found));
            }
        }
        if found {
            return true;
        }
    }
    false
}

/// Parse `Pss:` (in kB) from `/proc/PID/smaps_rollup`.
///
/// Using PSS deduplicates shared binaries/libraries across multi-process
/// families (Chromium, Electron, Firefox, Steam) and skips `VM_PFNMAP`
/// `/dev/dri/*` GEM mappings that `/proc/PID/status` `VmRSS`/`RssShmem` counts
/// on unified-memory drivers (e.g. Apple Silicon `aurora`), preventing double
/// counting when `gpu_mb` is added.
fn parse_smaps_rollup_pss_kb(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("Pss:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse::<u64>().ok())
}

/// Parse `SwapPss:` (in kB) from `/proc/PID/smaps_rollup`.
/// Accurately attributes swapped pages even when a prewarmed browser migrated
/// out of `omarchy-browser-prewarm.service` (whose `memory.swap.current` keeps
/// the prewarm swap charges in cgroup v2).
#[cfg(test)]
fn parse_smaps_rollup_swap_pss_kb(text: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix("SwapPss:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
}

/// O(1) lockless per-family swap attribution via `/proc/PID/status` `VmSwap`.
/// Accurately attributes swapped pages even when a prewarmed browser migrated
/// out of `omarchy-browser-prewarm.service`, without taking `mmap_read_lock`
/// on `smaps_rollup` across 64+ Chromium renderers on every poll.
fn family_vm_swap_kb(pids: &[u64]) -> u64 {
    pids.iter()
        .take(128)
        .map(|p| status_kb(*p).1)
        .fold(0u64, u64::saturating_add)
}

/// Parse `(VmRSS, VmSwap, RssShmem)` in kB from `/proc/PID/status`.
fn parse_status_kb(text: &str) -> (u64, u64, u64) {
    let field = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (field("VmRSS:"), field("VmSwap:"), field("RssShmem:"))
}

/// Combine per-process `(pss_kb, vmrss_kb, rss_shmem_kb)` for a family whose
/// resident DRM memory is `drm_kb`: prefer `smaps_rollup` PSS (already
/// deduplicated and excluding `VM_PFNMAP` DRM mappings); for any process that
/// fell back to `VmRSS`, strip `RssShmem` overlap capped at `drm_kb` so
/// unified GPU memory is not counted twice.
fn family_mem_kb_from(procs: &[(Option<u64>, u64, u64)], drm_kb: u64) -> u64 {
    let mut total: u64 = 0;
    let mut fallback_shmem: u64 = 0;
    for &(pss, vmrss, shmem) in procs {
        if let Some(p) = pss {
            total = total.saturating_add(p);
        } else {
            total = total.saturating_add(vmrss);
            fallback_shmem = fallback_shmem.saturating_add(shmem);
        }
    }
    total.saturating_sub(fallback_shmem.min(drm_kb))
}

/// Cached OS page size in KiB (4 on x86_64, 16 on Apple Silicon).
fn page_size_kb() -> u64 {
    static PAGE_KB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *PAGE_KB.get_or_init(|| (sys::page_size() / 1024).max(4))
}

/// Lockless `/proc/PID/statm`: returns `(vsize_pages, rss_kb, shared_kb)` or `None` if gone.
/// Kernel threads always report `vsize_pages == 0`, distinguishing them from
/// fully-swapped userspace processes (`vsize_pages > 0`, `rss_kb == 0`).
fn statm_raw(pid: u64) -> Option<(u64, u64, u64)> {
    let text = read_capped(&format!("/proc/{pid}/statm"), 256)?;
    let mut it = text.split_whitespace();
    let size: u64 = it.next()?.parse().ok()?;
    if size == 0 {
        return Some((0, 0, 0));
    }
    let res: u64 = it.next()?.parse().ok()?;
    let shr: u64 = it.next()?.parse().ok()?;
    let pkb = page_size_kb();
    Some((size, res.saturating_mul(pkb), shr.saturating_mul(pkb)))
}

/// Lockless `/proc/PID/statm`: returns `(rss_kb, shared_kb)` or `None` if gone.
fn statm_kb(pid: u64) -> Option<(u64, u64)> {
    let (_, rss, shr) = statm_raw(pid)?;
    Some((rss, shr))
}

#[cfg(test)]
fn is_kthread_statm(pid: u64) -> bool {
    matches!(statm_raw(pid), Some((0, _, _)))
}

/// Runtime-dir cache for per-PID PSS offsets (`pid:start -> (rss_at_sample_kb, exact_pss_kb, ts_s)`).
/// Eliminates the ~280 ms `/proc/PID/smaps_rollup` walk (and its `mmap_read_lock`
/// stalls on Hyprland and browsers) without CoW anonymous oscillation (`exact < anon`).
struct PssCache {
    entries: BTreeMap<String, (u64, u64, u64)>,
    refreshes_left: usize,
    dirty: bool,
    now_s: u64,
}

const PSS_CACHE_TTL_S: u64 = 30;
const PSS_RSS_DELTA_KB: u64 = 16 * 1024;
const PSS_SMALL_SHARED_KB: u64 = 4 * 1024;
const PSS_REFRESH_BUDGET: usize = 16;

/// True when a process holds a massive sparse virtual reservation (e.g. CUDA
/// UVA reserving >8 GiB VmSize for a <1 GiB RSS Python process), where reading
/// `/proc/PID/smaps_rollup` can stall 25-50 ms under `mmap_read_lock`.
fn sparse_uva_pid(vsize_pages: u64, rss_kb: u64) -> bool {
    let vsize_kb = vsize_pages.saturating_mul(page_size_kb());
    vsize_kb > 8 * 1024 * 1024 && vsize_kb > rss_kb.saturating_mul(8)
}

impl PssCache {
    fn load() -> Self {
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut entries = BTreeMap::new();
        if let Some(raw) = runtime().and_then(|d| d.read_string(PSS_CACHE)) {
            if let Ok(Value::Object(map)) = json::from_str(&raw) {
                for (k, v) in map.into_iter().take(2048) {
                    if let Value::Array(arr) = v {
                        if arr.len() == 3 {
                            if let (Some(crss), Some(cpss), Some(ts)) =
                                (arr[0].as_u64(), arr[1].as_u64(), arr[2].as_u64())
                            {
                                // Reject future timestamps (backward clock step) and expired entries.
                                if ts <= now_s && now_s - ts <= PSS_CACHE_TTL_S * 4 {
                                    entries.insert(k, (crss, cpss, ts));
                                }
                            }
                        }
                    }
                }
            }
        }
        Self {
            entries,
            refreshes_left: PSS_REFRESH_BUDGET,
            dirty: false,
            now_s,
        }
    }

    fn save(&self) {
        if !self.dirty {
            return;
        }
        use std::fmt::Write as _;
        // Evict oldest timestamps first (never truncate live PIDs lexicographically).
        let mut items: Vec<(&String, &(u64, u64, u64))> = self.entries.iter().collect();
        if items.len() > 1024 {
            items.sort_unstable_by(|a, b| b.1 .2.cmp(&a.1 .2));
            items.truncate(1024);
        }
        let mut buf = String::with_capacity(items.len() * 32 + 2);
        buf.push('{');
        for (i, (k, (crss, cpss, ts))) in items.iter().enumerate() {
            if i > 0 {
                buf.push(',');
            }
            let _ = write!(buf, "\"{}\":[{crss},{cpss},{ts}]", json_escape(k));
        }
        buf.push('}');
        if let Some(d) = runtime() {
            let _ = d.write_atomic_fast(PSS_CACHE, buf.as_bytes());
        }
    }

    /// Estimate PSS from a cached `(rss_at_sample, exact_pss)` anchor:
    /// `exact_pss + (rss - rss_at_sample)` clamped to `0..=rss`, avoiding CoW
    /// anonymous oscillation when `exact_pss < rss - shr`.
    fn project_pss(rss: u64, c_rss: u64, c_pss: u64) -> u64 {
        let delta = rss as i128 - c_rss as i128;
        let est = (c_pss as i128 + delta).clamp(0, rss as i128);
        est as u64
    }

    fn entry_fresh(&self, ts: u64, rss: u64, c_rss: u64) -> bool {
        ts <= self.now_s
            && (self.now_s - ts) <= PSS_CACHE_TTL_S
            && rss.abs_diff(c_rss) <= PSS_RSS_DELTA_KB
    }

    /// Sample or estimate one PID. Returns `Some(pss_kb)` when exact or anchored
    /// by a prior `smaps_rollup` sample, or `None` when completely uncached and
    /// budget is exhausted (so caller preserves `family_mem_kb_from` DRM shmem dedup).
    fn estimate_pss_kb(&mut self, pid: u64, allow_refresh: bool) -> Option<u64> {
        let (vsize_pages, rss, shr) = statm_raw(pid)?;
        if rss == 0 {
            return Some(0);
        }
        if shr <= PSS_SMALL_SHARED_KB {
            return Some(rss);
        }
        if sparse_uva_pid(vsize_pages, rss) {
            return None;
        }
        let st = start_time(pid).unwrap_or(0);
        let key = format!("{pid}:{st}");
        if let Some(&(c_rss, c_pss, ts)) = self.entries.get(&key) {
            if self.entry_fresh(ts, rss, c_rss) {
                return Some(Self::project_pss(rss, c_rss, c_pss));
            }
        }
        if allow_refresh && self.refreshes_left > 0 {
            self.refreshes_left -= 1;
            if let Some(exact) = pss_kb(pid) {
                self.entries.insert(key, (rss, exact, self.now_s));
                self.dirty = true;
                return Some(exact);
            }
        }
        if let Some(&(c_rss, c_pss, _)) = self.entries.get(&key) {
            return Some(Self::project_pss(rss, c_rss, c_pss));
        }
        None
    }
}

fn family_mem_kb_cached(pids: &[u64], drm_kb: u64, cache: &mut PssCache) -> u64 {
    // Two-pass priority: never-sampled PIDs get `smaps_rollup` budget BEFORE
    // merely-stale cached PIDs so cold multi-process apps never starve behind
    // noisy browser main/GPU processes.
    let mut results: Vec<Option<u64>> = vec![None; pids.len()];
    let mut stale_idxs: Vec<usize> = Vec::new();
    for (i, &p) in pids.iter().enumerate() {
        let Some((vsize_pages, rss, shr)) = statm_raw(p) else {
            continue;
        };
        if rss == 0 {
            results[i] = Some(0);
            continue;
        }
        if shr <= PSS_SMALL_SHARED_KB {
            results[i] = Some(rss);
            continue;
        }
        if sparse_uva_pid(vsize_pages, rss) {
            continue;
        }
        let st = start_time(p).unwrap_or(0);
        let key = format!("{p}:{st}");
        if let Some(&(c_rss, c_pss, ts)) = cache.entries.get(&key) {
            if cache.entry_fresh(ts, rss, c_rss) {
                results[i] = Some(PssCache::project_pss(rss, c_rss, c_pss));
            } else {
                stale_idxs.push(i);
            }
        } else if cache.refreshes_left > 0 {
            results[i] = cache.estimate_pss_kb(p, true);
        }
    }
    // Spend any remaining budget on stale entries (at most 2 per family).
    let mut stale_budget = 2usize;
    for i in stale_idxs {
        let allow = stale_budget > 0 && cache.refreshes_left > 0;
        if allow {
            stale_budget -= 1;
        }
        results[i] = cache.estimate_pss_kb(pids[i], allow);
    }
    let samples: Vec<(Option<u64>, u64, u64)> = pids
        .iter()
        .enumerate()
        .map(|(i, &p)| {
            if let Some(pss) = results[i] {
                (Some(pss), 0, 0)
            } else {
                // Cold fallback when global budget is exhausted: use VmRSS minus
                // excess shared pages divided across family size while keeping
                // status RssShmem intact for DRM unified-memory dedup.
                let (rss, _, shmem) = status_kb(p);
                if pids.len() > 1 {
                    let (_, shr) = statm_kb(p).unwrap_or((rss, 0));
                    let anon = rss.saturating_sub(shr);
                    let est = anon.saturating_add(shr / pids.len() as u64);
                    (None, est, shmem.min(est))
                } else {
                    (None, rss, shmem)
                }
            }
        })
        .collect();
    family_mem_kb_from(&samples, drm_kb)
}

fn pss_kb(pid: u64) -> Option<u64> {
    with_pid(pid, |e| {
        *e.pss.get_or_insert_with(|| {
            read_capped(&format!("/proc/{pid}/smaps_rollup"), CAP_STATUS)
                .as_deref()
                .and_then(parse_smaps_rollup_pss_kb)
        })
    })
}

fn family_mem_kb(pids: &[u64], drm_kb: u64) -> u64 {
    let samples: Vec<(Option<u64>, u64, u64)> = pids
        .iter()
        .map(|&p| {
            if let Some(pss) = pss_kb(p) {
                (Some(pss), 0, 0)
            } else {
                let (rss, _, shmem) = status_kb(p);
                (None, rss, shmem)
            }
        })
        .collect();
    family_mem_kb_from(&samples, drm_kb)
}

fn rss_kb(pid: u64) -> u64 {
    status_kb(pid).0
}

fn comm(pid: u64) -> String {
    with_pid(pid, |e| {
        e.comm
            .get_or_insert_with(|| read_trim(&format!("/proc/{pid}/comm")).unwrap_or_else(|| "?".into()))
            .clone()
    })
}

/// (VmRSS, VmSwap, RssShmem) in kB, from one read of /proc/PID/status.
fn status_kb(pid: u64) -> (u64, u64, u64) {
    with_pid(pid, |e| {
        *e.status.get_or_insert_with(|| {
            let Some(s) = read_capped(&format!("/proc/{pid}/status"), CAP_STATUS) else {
                return (0, 0, 0);
            };
            parse_status_kb(&s)
        })
    })
}

/// Per-pid memo, dropped wholesale after PID_TTL. One tick asks for the
/// same comm/status from several places (governor, background groups,
/// history); reading /proc once per pid per tick keeps the watchdog cheap.
const PID_TTL: std::time::Duration = std::time::Duration::from_millis(250);

#[derive(Default)]
struct PidMemo {
    comm: Option<String>,
    status: Option<(u64, u64, u64)>,
    pss: Option<Option<u64>>,
}

thread_local! {
    static PIDS: std::cell::RefCell<(Option<std::time::Instant>, BTreeMap<u64, PidMemo>)> =
        const { std::cell::RefCell::new((None, BTreeMap::new())) };
}

fn with_pid<R>(pid: u64, f: impl FnOnce(&mut PidMemo) -> R) -> R {
    PIDS.with(|c| {
        let mut c = c.borrow_mut();
        if !matches!(c.0, Some(t) if t.elapsed() < PID_TTL) {
            c.0 = Some(std::time::Instant::now());
            c.1.clear();
        }
        f(c.1.entry(pid).or_default())
    })
}

fn scope_frozen(cgpath: &str) -> bool {
    read_trim(&format!("{CGROOT}{cgpath}/cgroup.freeze")).as_deref() == Some("1")
}

/// True only once the kernel confirms the freeze completed (`cgroup.freeze=1`
/// AND `cgroup.events` says `frozen 1`): used before revealing a veil so a
/// window still transitioning never gets veiled while running.
fn scope_fully_frozen(cgpath: &str) -> bool {
    scope_frozen(cgpath)
        && read_trim(&format!("{CGROOT}{cgpath}/cgroup.events"))
            .is_some_and(|ev| ev.lines().any(|l| l.trim() == "frozen 1"))
}

fn pid_stopped(pid: u64) -> bool {
    let Some(stat) = read_trim(&format!("/proc/{pid}/stat")) else {
        return false;
    };
    // Fields after the final ')' start with: state ppid pgrp ...
    stat.rsplit(')')
        .next()
        .and_then(|t| t.split_whitespace().next())
        .map(|s| s == "T")
        .unwrap_or(false)
}

/// Marker file: what WE froze. Apps that stop themselves (state T on their
/// own) must not show up as paused by us. Scope markers ALSO cover the async
/// cgroup.freeze transition window (freeze=0 until fully frozen, so right
/// after a freeze the row would vanish if its RSS already squeezed low).
/// Pids are stored with their start time, so a reused pid is never "ours".
/// `high` keeps, per frozen scope, the memory.high the freeze squeeze
/// replaced and the value it wrote, so a thaw puts the user's limit back.
/// A scope missing from `high` was never squeezed (its limit was already at
/// least as tight, or the squeeze never ran): a thaw leaves memory.high
/// alone. Only scopes inherited from a legacy v1 file (no `high` key at
/// all, when our fixed floor was written without a record) are `legacy`:
/// for those alone our old floor goes back to "max".
const MARKER: &str = "frozen.json";
const MARKER_CAP: usize = 4096;

#[derive(Clone, Debug, Default, PartialEq)]
struct Marker {
    pids: Vec<(u64, u64)>,
    scopes: Vec<String>,
    /// cgroup -> (memory.high before our squeeze, value we wrote).
    high: BTreeMap<String, (String, u64)>,
    /// Scopes from a legacy v1 marker (ambiguous memory.high ownership).
    legacy: Vec<String>,
    /// Monotonic pause generation counter (distinguishes a later manual
    /// re-freeze of the same scope/pid from an earlier auto-pause).
    gen: u64,
    scope_gen: BTreeMap<String, u64>,
    pid_gen: BTreeMap<u64, u64>,
}

impl Marker {
    /// Records only for scopes/pids still marked.
    fn tidy(&mut self) {
        let scopes = self.scopes.clone();
        self.high.retain(|cg, _| scopes.contains(cg));
        self.legacy.retain(|cg| scopes.contains(cg) && !self.high.contains_key(cg));
        self.scope_gen.retain(|cg, _| scopes.contains(cg));
        let pids: std::collections::BTreeSet<u64> = self.pids.iter().map(|(p, _)| *p).collect();
        self.pid_gen.retain(|p, _| pids.contains(p));
    }
}

/// A memory.high value we may write back: "max" or a byte count.
fn valid_high(o: &str) -> bool {
    o == "max" || (!o.is_empty() && o.len() <= 20 && o.bytes().all(|c| c.is_ascii_digit()))
}

fn marker_parse(v: &Value) -> Marker {
    let mut m = Marker::default();
    if let Some(a) = v.get("pids").and_then(Value::as_array) {
        m.pids = a
            .iter()
            .take(MARKER_CAP)
            .filter_map(|x| Some((x.as_array()?.first()?.as_u64()?, x.as_array()?.get(1)?.as_u64()?)))
            .collect();
    }
    if let Some(a) = v.get("scopes").and_then(Value::as_array) {
        m.scopes = a
            .iter()
            .take(MARKER_CAP)
            .filter_map(|x| x.as_str().filter(|p| cg_path_ok(p)).map(str::to_string))
            .collect();
    }
    m.gen = v.get("gen").and_then(Value::as_u64).unwrap_or(0);
    if let Some(o) = v.get("scope_gen").and_then(Value::as_object) {
        for (cg, g) in o.iter().take(MARKER_CAP) {
            if let (true, Some(g)) = (cg_path_ok(cg) && m.scopes.contains(cg), g.as_u64()) {
                m.scope_gen.insert(cg.clone(), g);
                m.gen = m.gen.max(g);
            }
        }
    }
    if let Some(o) = v.get("pid_gen").and_then(Value::as_object) {
        for (p, g) in o.iter().take(MARKER_CAP) {
            if let (Ok(pid), Some(g)) = (p.parse::<u64>(), g.as_u64()) {
                if m.pids.iter().any(|(q, _)| *q == pid) {
                    m.pid_gen.insert(pid, g);
                    m.gen = m.gen.max(g);
                }
            }
        }
    }
    match v.get("high") {
        // v2: ownership is explicit; a scope without a record is untouched.
        Some(h) => {
            for (cg, rec) in h.as_object().map(|o| o.iter().take(MARKER_CAP).collect::<Vec<_>>()).unwrap_or_default() {
                let orig = rec.get("orig").and_then(Value::as_str).filter(|o| valid_high(o));
                let wrote = rec.get("wrote").and_then(Value::as_u64);
                if let (true, Some(o), Some(w)) = (cg_path_ok(cg) && m.scopes.contains(cg), orig, wrote) {
                    m.high.insert(cg.clone(), (o.to_string(), w));
                }
            }
            if let Some(a) = v.get("legacy").and_then(Value::as_array) {
                m.legacy = a.iter().take(MARKER_CAP).filter_map(Value::as_str).map(str::to_string).collect();
            }
        }
        // v1 (no "high" key at all): ownership of memory.high is ambiguous.
        None => m.legacy = m.scopes.clone(),
    }
    m.tidy();
    m
}

fn marker_json(m: &Marker) -> Value {
    let pids: Vec<Value> = m.pids.iter().map(|(p, s)| Value::Array(vec![json!(*p), json!(*s)])).collect();
    let scopes: Vec<Value> = m.scopes.iter().map(|s| json!(s)).collect();
    let mut high = json::Map::new();
    for (cg, (o, w)) in m.high.iter().filter(|(cg, _)| m.scopes.contains(cg)) {
        high.insert(cg.clone(), json!({"orig": o.as_str(), "wrote": *w}));
    }
    let legacy: Vec<Value> = m.legacy.iter().filter(|cg| m.scopes.contains(cg)).map(|s| json!(s)).collect();
    let mut sg = json::Map::new();
    for (cg, g) in m.scope_gen.iter().filter(|(cg, _)| m.scopes.contains(cg)) {
        sg.insert(cg.clone(), json!(*g));
    }
    let mut pg = json::Map::new();
    for (p, g) in m.pid_gen.iter().filter(|(p, _)| m.pids.iter().any(|(q, _)| q == *p)) {
        pg.insert(p.to_string(), json!(*g));
    }
    json!({
        "pids": pids,
        "scopes": scopes,
        "high": Value::Object(high),
        "legacy": legacy,
        "gen": m.gen,
        "scope_gen": Value::Object(sg),
        "pid_gen": Value::Object(pg)
    })
}

fn marker_read() -> Marker {
    marker_load().unwrap_or_default()
}

/// Strict schema validation for persisted frozen.json: requires both `pids`
/// and `scopes` arrays, validates every container/element type and cap, and
/// enforces referential integrity so dangling `high`/`scope_gen`/`legacy`/
/// `pid_gen` records can never be silently discarded as an empty marker.
fn marker_parse_strict(v: &Value) -> Option<Marker> {
    let obj = v.as_object()?;
    let pv = obj.get("pids")?.as_array()?;
    if pv.len() > MARKER_CAP {
        return None;
    }
    let mut pid_set = std::collections::BTreeSet::new();
    for x in pv {
        let pair = x.as_array()?;
        if pair.len() != 2 {
            return None;
        }
        let pid = pair[0].as_u64()?;
        pair[1].as_u64()?;
        pid_set.insert(pid);
    }
    let sv = obj.get("scopes")?.as_array()?;
    if sv.len() > MARKER_CAP {
        return None;
    }
    let mut scope_set = std::collections::BTreeSet::new();
    for x in sv {
        let s = x.as_str()?;
        if !cg_path_ok(s) {
            return None;
        }
        scope_set.insert(s);
    }
    if let Some(gv) = obj.get("gen") {
        gv.as_u64()?;
    }
    if let Some(sgv) = obj.get("scope_gen") {
        let o = sgv.as_object()?;
        if o.len() > MARKER_CAP {
            return None;
        }
        for (cg, g) in o {
            if !cg_path_ok(cg) || !scope_set.contains(cg.as_str()) || g.as_u64().is_none() {
                return None;
            }
        }
    }
    if let Some(pgv) = obj.get("pid_gen") {
        let o = pgv.as_object()?;
        if o.len() > MARKER_CAP {
            return None;
        }
        for (p, g) in o {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let pid = p.parse::<u64>().ok()?;
            if !pid_set.contains(&pid) || g.as_u64().is_none() {
                return None;
            }
        }
    }
    if let Some(hv) = obj.get("high") {
        let o = hv.as_object()?;
        if o.len() > MARKER_CAP {
            return None;
        }
        for (cg, rec) in o {
            let r = rec.as_object()?;
            let orig = r.get("orig").and_then(Value::as_str)?;
            let wrote = r.get("wrote").and_then(Value::as_u64);
            if !cg_path_ok(cg) || !scope_set.contains(cg.as_str()) || !valid_high(orig) || wrote.is_none() {
                return None;
            }
        }
    }
    if let Some(lv) = obj.get("legacy") {
        let a = lv.as_array()?;
        if a.len() > MARKER_CAP {
            return None;
        }
        for x in a {
            let s = x.as_str()?;
            if !cg_path_ok(s) || !scope_set.contains(s) {
                return None;
            }
        }
    }
    Some(marker_parse(v))
}

/// frozen.json, telling "no file" (Some(empty)) from "could not read or
/// parse it" (None).
fn marker_load() -> Option<Marker> {
    let d = runtime()?;
    match d.read_capped(MARKER, safefs::READ_CAP) {
        Ok(b) => json::from_str(std::str::from_utf8(&b).ok()?)
            .ok()
            .and_then(|v| marker_parse_strict(&v)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Marker::default()),
        Err(_) => None,
    }
}

/// Persist frozen.json; false when oversized (> READ_CAP) or write fails.
fn marker_write(m: &Marker) -> bool {
    let body = marker_json(m).to_string();
    if body.len() as u64 > safefs::READ_CAP {
        return false;
    }
    runtime().is_some_and(|d| d.write_atomic(MARKER, body.as_bytes()).is_ok())
}

/// Read-modify-write of frozen.json under the shared state lock. None when
/// the lock could not be taken, frozen.json could not be read, `f` rejected
/// the change (e.g. capacity), or the write failed (`f` never runs on lock
/// or read failure, so prior records are never overwritten).
fn marker_try_update(f: impl FnOnce(&mut Marker) -> bool) -> Option<Marker> {
    let _g = state_lock()?;
    let mut m = marker_load()?;
    let before = m.clone();
    if !f(&mut m) {
        return None;
    }
    m.tidy();
    if m != before && !marker_write(&m) {
        return None;
    }
    Some(m)
}

fn marker_update(f: impl FnOnce(&mut Marker)) -> Option<Marker> {
    marker_try_update(|m| {
        f(m);
        true
    })
}

/// Pids we stopped that are still the same processes.
fn marker_pids() -> Vec<u64> {
    marker_read()
        .pids
        .into_iter()
        .filter(|(p, s)| start_time(*p) == Some(*s))
        .map(|(p, _)| p)
        .collect()
}

fn marker_units() -> Vec<String> {
    marker_read().scopes.iter().map(|p| unit_of(p)).collect()
}

fn unit_of(cgpath: &str) -> String {
    cgpath.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
}

/// Record a stopped pid (enforcing MARKER_CAP) and bump its pause generation.
/// Returns the assigned generation, or None if locked/unreadable/full/unwritable.
fn marker_add_pid_gen(pid: u64, st: u64) -> Option<u64> {
    let mut assigned = 0u64;
    marker_try_update(|m| {
        let already = m.pids.iter().any(|(p, _)| *p == pid);
        if !already && m.pids.len() >= MARKER_CAP {
            return false;
        }
        m.pids.retain(|(p, _)| *p != pid);
        m.pids.push((pid, st));
        m.gen = m.gen.saturating_add(1);
        assigned = m.gen;
        m.pid_gen.insert(pid, assigned);
        true
    })?;
    Some(assigned)
}

fn marker_add_pid(pid: u64, st: u64) -> bool {
    marker_add_pid_gen(pid, st).is_some()
}

fn marker_remove(pid: u64) -> bool {
    marker_update(|m| m.pids.retain(|(p, _)| *p != pid)).is_some()
}

/// Record a frozen scope (enforcing MARKER_CAP) and bump its pause generation.
/// Returns the assigned generation, or None if locked/unreadable/full/unwritable.
fn marker_add_scope_gen(cgpath: &str) -> Option<u64> {
    let mut assigned = 0u64;
    marker_try_update(|m| {
        let already = m.scopes.iter().any(|x| x == cgpath);
        if !already && m.scopes.len() >= MARKER_CAP {
            return false;
        }
        if !already {
            m.scopes.push(cgpath.to_string());
        }
        m.gen = m.gen.saturating_add(1);
        assigned = m.gen;
        m.scope_gen.insert(cgpath.to_string(), assigned);
        true
    })?;
    Some(assigned)
}

#[cfg(test)]
fn marker_add_scope(cgpath: &str) -> bool {
    marker_add_scope_gen(cgpath).is_some()
}

// ---------- shared state lock ----------
// `state.lock` in the runtime dir serializes every frozen.json and anr.json
// transition across processes AND engines (the Python engine takes the same
// lock). Re-entrant per thread: helpers called while a transition already
// holds it never deadlock on a second flock of the same file.

const STATE_LOCK: &str = "state.lock";
#[cfg(not(test))]
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

thread_local! {
    static STATE_HELD: std::cell::RefCell<(u32, Option<std::os::fd::OwnedFd>)> =
        const { std::cell::RefCell::new((0, None)) };
}

/// The state lock, held until the guard (and every nested guard) drops.
pub struct StateGuard(());

impl Drop for StateGuard {
    fn drop(&mut self) {
        STATE_HELD.with(|c| {
            let mut c = c.borrow_mut();
            c.0 = c.0.saturating_sub(1);
            if c.0 == 0 {
                c.1 = None;
            }
        });
    }
}

/// flock `name` in `d`, retrying for at most `wait` (prefs.lock does the same).
fn lock_wait(d: &safefs::Dir, name: &str, wait: std::time::Duration) -> Option<std::os::fd::OwnedFd> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match d.try_lock(name) {
            Ok(Some(fd)) => return Some(fd),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => return None,
        }
    }
}

/// The state lock, or None when it cannot be taken within LOCK_WAIT: the
/// caller then ABORTS its transition (never runs it unlocked).
pub fn state_lock() -> Option<StateGuard> {
    let nested = STATE_HELD.with(|c| {
        let mut c = c.borrow_mut();
        if c.0 > 0 {
            c.0 += 1;
            true
        } else {
            false
        }
    });
    if !nested {
        let Some(fd) = runtime().and_then(|d| lock_wait(&d, STATE_LOCK, LOCK_WAIT)) else {
            eprintln!("task-manager: state lock unavailable; nothing done");
            return None;
        };
        STATE_HELD.with(|c| *c.borrow_mut() = (1, Some(fd)));
    }
    Some(StateGuard(()))
}

// ---------- marker reconciliation ----------

/// What the kernel says about a marked scope or pid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    /// Gone (or the pid was reused / is a zombie).
    Gone,
    /// Still there and running: someone resumed it.
    Running,
    /// Still frozen / stopped.
    Stopped,
    /// Could not tell (transient read error): keep the record.
    Unknown,
}

fn scope_seen(cg: &str) -> Seen {
    match fs::metadata(format!("{CGROOT}{cg}")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Seen::Gone,
        Err(_) => return Seen::Unknown,
        Ok(_) => {}
    }
    let freeze = read_trim(&format!("{CGROOT}{cg}/cgroup.freeze"));
    let events = read_trim(&format!("{CGROOT}{cg}/cgroup.events"));
    match (freeze.as_deref(), events) {
        (Some("0"), Some(ev)) if !ev.lines().any(|l| l == "frozen 1") => Seen::Running,
        (Some(_), Some(_)) => Seen::Stopped,
        _ => Seen::Unknown,
    }
}

/// (state char, starttime) from the text of /proc/PID/stat.
fn parse_state_start(stat: &str) -> Option<(char, Option<u64>)> {
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let state = f.first()?.chars().next()?;
    Some((state, f.get(19).and_then(|s| s.parse().ok())))
}

/// SIGSTOP (signal 19, bit 18) pending in /proc/PID/status `SigPnd:` or
/// `ShdPnd:`: delivered but not yet acted on, so the process is about to
/// stop. None when neither mask can be read.
fn sigstop_pending(status: &str) -> Option<bool> {
    const SIGSTOP_BIT: u64 = 1 << (19 - 1);
    let mut seen = false;
    for key in ["SigPnd:", "ShdPnd:"] {
        let Some(hex) = status.lines().find_map(|l| l.strip_prefix(key)).map(str::trim) else { continue };
        let Ok(mask) = u64::from_str_radix(hex, 16) else { return None };
        seen = true;
        if mask & SIGSTOP_BIT != 0 {
            return Some(true);
        }
    }
    seen.then_some(false)
}

fn status_stopped(status: &str) -> bool {
    status
        .lines()
        .find_map(|l| l.strip_prefix("State:"))
        .and_then(|v| v.trim().chars().next())
        .is_some_and(|c| matches!(c, 'T' | 't'))
}

/// What the kernel says about a marked pid, from its stat before reading
/// status, whether /proc/PID is gone, its status text, and (when the first
/// snapshot looked running with clear pending masks) a second stat read
/// AFTER status so a SIGSTOP that landed between stat1 and status is never
/// misclassified as running.
fn classify_pid_pair(
    stat1: Option<&str>,
    gone: bool,
    status: Option<&str>,
    stat2: Option<&str>,
    start: u64,
) -> Seen {
    let Some(text) = stat1 else {
        return if gone { Seen::Gone } else { Seen::Unknown };
    };
    match parse_state_start(text) {
        Some(('Z' | 'X', _)) => Seen::Gone,
        Some((_, Some(st))) if st != start => Seen::Gone,
        Some(('T' | 't', Some(_))) => Seen::Stopped,
        Some((_, Some(_))) => {
            if status.is_some_and(status_stopped) {
                return Seen::Stopped;
            }
            match status.and_then(sigstop_pending) {
                Some(true) => Seen::Stopped,
                Some(false) => match stat2 {
                    None => if gone { Seen::Gone } else { Seen::Unknown },
                    Some(s2) => match parse_state_start(s2) {
                        Some(('Z' | 'X', _)) => Seen::Gone,
                        Some((_, Some(st2))) if st2 != start => Seen::Gone,
                        Some(('T' | 't', Some(_))) => Seen::Stopped,
                        Some((_, Some(_))) => Seen::Running,
                        _ => Seen::Unknown,
                    },
                },
                None if gone => Seen::Gone,
                None => Seen::Unknown,
            }
        }
        _ => Seen::Unknown,
    }
}

fn classify_pid(stat: Option<&str>, gone: bool, status: Option<&str>, start: u64) -> Seen {
    classify_pid_pair(stat, gone, status, stat, start)
}

fn proc_gone(pid: u64) -> bool {
    matches!(fs::metadata(format!("/proc/{pid}")), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn pid_seen(pid: u64, start: u64) -> Seen {
    let stat1 = read_capped(&format!("/proc/{pid}/stat"), CAP_STATUS);
    let status = stat1.as_ref().and_then(|_| read_capped(&format!("/proc/{pid}/status"), CAP_STATUS));
    let first = classify_pid(stat1.as_deref(), false, status.as_deref(), start);
    let stat2 = if first == Seen::Running {
        // Recheck stat AFTER reading status pending masks so a SIGSTOP
        // delivered between stat1 and status cannot slip through.
        read_capped(&format!("/proc/{pid}/stat"), CAP_STATUS)
    } else {
        stat1.clone()
    };
    let gone = (stat1.is_none() || status.is_none() || stat2.is_none()) && proc_gone(pid);
    classify_pid_pair(stat1.as_deref(), gone, status.as_deref(), stat2.as_deref(), start)
}

/// Drop marker entries the kernel contradicts: vanished or externally
/// resumed scopes, and pids that are gone, reused or running again. Entries
/// we cannot read right now are kept. Returns (next, thawed scopes that
/// still exist and may still carry our memory.high squeeze).
fn reconcile_pure(m: &Marker, scope: impl Fn(&str) -> Seen, pid: impl Fn(u64, u64) -> Seen) -> (Marker, Vec<String>) {
    let mut next = m.clone();
    let mut thawed = Vec::new();
    next.scopes.retain(|cg| match scope(cg) {
        Seen::Gone => false,
        Seen::Running => {
            thawed.push(cg.clone());
            false
        }
        Seen::Stopped | Seen::Unknown => true,
    });
    next.pids.retain(|(p, st)| matches!(pid(*p, *st), Seen::Stopped | Seen::Unknown));
    next.tidy();
    (next, thawed)
}

/// Reconcile frozen.json with the kernel (under the state lock), so a
/// stale entry can never keep the ANR dialog off forever.
fn reconcile_markers() {
    // Fast path: skip flock when frozen.json does not exist or is empty.
    if matches!(marker_load(), Some(m) if m.scopes.is_empty() && m.pids.is_empty()) {
        return;
    }
    let Some(_g) = state_lock() else { return };
    let Some(m) = marker_load() else { return };
    if m.scopes.is_empty() && m.pids.is_empty() {
        return;
    }
    let (mut next, thawed) = reconcile_pure(&m, scope_seen, pid_seen);
    for cg in &thawed {
        // Resumed by someone else: our squeeze must not starve it. A limit
        // we could not put back keeps its record (and the scope) for later.
        if !restore_scope_high(cg, &m) {
            next.scopes.push(cg.clone());
            if let Some(r) = m.high.get(cg) {
                next.high.insert(cg.clone(), r.clone());
            }
            if m.legacy.contains(cg) {
                next.legacy.push(cg.clone());
            }
            if let Some(g) = m.scope_gen.get(cg) {
                next.scope_gen.insert(cg.clone(), *g);
            }
        }
    }
    if next != m {
        marker_write(&next);
    }
}

/// memory.high values are page-granular; 64 KiB-aligned ones read back
/// exactly on 4K/16K/64K pages, which is how our own value is recognised.
#[cfg(test)]
const HIGH_ALIGN: u64 = 64 * 1024;

#[cfg(test)]
fn align_high(v: u64) -> u64 {
    v & !(HIGH_ALIGN - 1)
}

/// What a thaw writes back to memory.high, if anything: the recorded
/// original while the live value is still the one we wrote (anything else
/// was changed since and is someone else's). A legacy v1 marker wrote a
/// variable clamp(cur/4, 96 MiB, 512 MiB) without recording the original,
/// so its ownership is ambiguous: never guess "max" (that could erase a
/// user-set limit). A v2 scope without a record was never touched: nothing.
fn high_restore_value(cur: Option<&str>, rec: Option<&(String, u64)>, _legacy: bool, _legacy_floor: u64) -> Option<String> {
    let cur: u64 = cur?.parse().ok()?;
    match rec {
        Some((orig, wrote)) => (cur == *wrote).then(|| orig.clone()),
        None => None,
    }
}

/// What restoring a scope's memory.high takes.
#[derive(Clone, Debug, PartialEq)]
enum HighPlan {
    /// Nothing (not ours, gone, or changed since by someone else).
    Done,
    /// Legacy v1 scope still holding a finite limit whose original owner is
    /// ambiguous: preserve it and surface a warning rather than guessing max.
    AmbiguousLegacy(String),
    Write(String),
    /// Cannot tell right now (unreadable): keep the record.
    Fail,
}

/// `exists`: Some(false) = the scope vanished, None = unreadable.
fn high_plan(exists: Option<bool>, cur: Option<&str>, rec: Option<&(String, u64)>, legacy: bool, floor: u64) -> HighPlan {
    if rec.is_none() && !legacy {
        return HighPlan::Done; // never ours: never written back
    }
    match exists {
        Some(false) => return HighPlan::Done,
        None => return HighPlan::Fail,
        Some(true) => {}
    }
    let Some(c) = cur else { return HighPlan::Fail };
    if rec.is_none() && legacy {
        return if c.parse::<u64>().is_ok() {
            HighPlan::AmbiguousLegacy(c.to_string())
        } else {
            HighPlan::Done
        };
    }
    match high_restore_value(Some(c), rec, legacy, floor) {
        Some(v) => HighPlan::Write(v),
        None => HighPlan::Done,
    }
}

fn cg_exists(cg: &str) -> Option<bool> {
    match fs::metadata(format!("{CGROOT}{cg}")) {
        Ok(_) => Some(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// Undo our freeze squeeze on `cg` (per `m`'s record). True only when
/// nothing of ours is left: not ours, the scope vanished, the value changed
/// since, ambiguous legacy limit preserved, or the original was written back.
fn restore_scope_high(cg: &str, m: &Marker) -> bool {
    let rec = m.high.get(cg);
    let legacy = m.legacy.iter().any(|l| l == cg);
    let cur = read_trim(&format!("{CGROOT}{cg}/memory.high"));
    let floor = governor::MemProfile::current().freeze_floor_bytes();
    match high_plan(cg_exists(cg), cur.as_deref(), rec, legacy, floor) {
        HighPlan::Done => true,
        HighPlan::AmbiguousLegacy(cur_val) => {
            eprintln!(
                "task-manager: preserving memory.high={cur_val} on legacy frozen scope {} (pre-v2 marker has no recorded original limit)",
                unit_of(cg)
            );
            true
        }
        HighPlan::Write(v) => cg_write(cg, "memory.high", &v) || cg_exists(cg) == Some(false),
        HighPlan::Fail => cg_exists(cg) == Some(false),
    }
}

/// Record (orig, wrote) for a squeeze of `cg` to `v` in `m`. Returns the
/// value to write, or None: not ours any more, original unknown, or the
/// existing limit is already at least as tight.
#[cfg(test)]
fn squeeze_record(m: &mut Marker, cg: &str, cur: Option<&str>, v: u64) -> Option<u64> {
    if !m.scopes.iter().any(|s| s == cg) {
        return None; // thawed meanwhile
    }
    let cur = cur.filter(|c| valid_high(c))?;
    let orig = match m.high.get(cg) {
        // Re-squeeze of a scope we already limited: keep the first original.
        Some((o, w)) if cur.parse::<u64>().ok() == Some(*w) => o.clone(),
        _ => {
            if cur.parse::<u64>().is_ok_and(|n| n <= v) {
                return None;
            }
            cur.to_string()
        }
    };
    m.high.insert(cg.to_string(), (orig, v));
    Some(v)
}

/// Lower memory.high of a scope we froze. All under the state lock, so a
/// concurrent thaw can never leave a thawed app throttled: the scope must
/// still be marked AND live-frozen, what the write replaces is recorded in
/// frozen.json BEFORE the write (a crash in between still restores it), and
/// a failed write drops the record again. A limit already at or below the
/// target is left alone and never recorded as ours.
#[cfg(test)]
#[allow(dead_code)]
fn squeeze_high(cg: &str, floor: u64) -> bool {
    let Some(_g) = state_lock() else { return false };
    if !scope_frozen(cg) {
        return false; // thawed meanwhile
    }
    let v = align_high(floor);
    let cur = read_trim(&format!("{CGROOT}{cg}/memory.high"));
    let Some(mut m) = marker_load() else { return false };
    let before = m.clone();
    let Some(w) = squeeze_record(&mut m, cg, cur.as_deref(), v) else {
        return true; // untouched
    };
    if m != before && !marker_write(&m) {
        return false;
    }
    if cg_write(cg, "memory.high", &w.to_string()) {
        return true;
    }
    if m != before {
        marker_write(&before);
    }
    false
}

/// Addresses (of `(pid, address)` window pairs) whose process WE froze AND
/// that are still frozen right now: a marked pid that is still the same,
/// live-stopped process, or a pid inside a marked scope (or one of its
/// sub-cgroups) whose freeze has completed (`frozen 1`). An app resumed by
/// someone else or still mid-freeze is never a veil target.
fn frozen_addrs_pure(
    wins: &[(u64, String)],
    m: &Marker,
    pid_live: impl Fn(u64, u64) -> bool,
    cgroup_of: impl Fn(u64) -> Option<String>,
    scope_live: impl Fn(&str) -> bool,
) -> std::collections::BTreeSet<String> {
    let live_scopes: Vec<&String> = m.scopes.iter().filter(|cg| scope_live(cg)).collect();
    wins.iter()
        .filter(|(pid, _)| {
            m.pids.iter().any(|(p, st)| p == pid && pid_live(*p, *st))
                || cgroup_of(*pid).is_some_and(|cg| live_scopes.iter().any(|s| cg_within(&cg, s)))
        })
        .map(|(_, a)| a.clone())
        .collect()
}

/// True only when `/proc/<pid>/stat` confirms the same process is ACTUALLY
/// stopped (`T`/`t`), not merely queued with a pending SIGSTOP.
fn pid_fully_stopped_stat(stat: Option<&str>, start: u64) -> bool {
    matches!(stat.and_then(parse_state_start), Some(('T' | 't', Some(st))) if st == start)
}

fn pid_fully_stopped(pid: u64, start: u64) -> bool {
    let stat = read_capped(&format!("/proc/{pid}/stat"), CAP_STATUS);
    pid_fully_stopped_stat(stat.as_deref(), start)
}

fn frozen_window_addrs(wins: &[(u64, String)]) -> std::collections::BTreeSet<String> {
    let Some(m) = marker_load() else {
        return std::collections::BTreeSet::new();
    };
    let mut addrs = frozen_addrs_pure(
        wins,
        &m,
        pid_fully_stopped,
        |p| proc_cgroup(p).map(|(cg, _)| cg),
        scope_fully_frozen,
    );
    let parked = park::parked_window_addrs();
    if !parked.is_empty() {
        addrs.retain(|a| !parked.contains(a));
    }
    addrs
}

fn mem_current(cgpath: &str) -> u64 {
    read_trim(&format!("{CGROOT}{cgpath}/memory.current"))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// Our delegated cgroup subtree (relative to CGROOT).
fn user_root() -> String {
    format!(
        "/user.slice/user-{uid}.slice/user@{uid}.service",
        uid = current_uid()
    )
}

/// Only cgroups inside our own delegated subtree are ever written.
fn cg_path_ok(cgpath: &str) -> bool {
    cgpath.starts_with(&format!("{}/", user_root()))
        && !cgpath.split('/').any(|c| c == ".." || c == ".")
        && !cgpath.contains('\0')
}

/// Write a control file of one of our cgroups (no symlink following).
fn cg_write(cgpath: &str, file: &str, value: &str) -> bool {
    cg_path_ok(cgpath) && safefs::write_kernel(&format!("{CGROOT}{cgpath}/{file}"), value)
}

/// memory.reclaim's `swappiness=` argument: a number since Linux 6.8, `max`
/// (anonymous pages only) since 6.16. Each form is cleared the first time
/// the kernel rejects it (EINVAL); never re-tried in this process.
static SWAPPINESS_SUPPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static SWAPPINESS_MAX_SUPPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
const EINVAL: i32 = 22;

/// Requested swappiness meaning "anonymous pages only", sent as
/// `swappiness=max`. With the multi-gen LRU (on by default on Omarchy) any
/// number below 200 evicts an idle cgroup's file pages first: measured on
/// 7.3.6, `swappiness=180` took 289 MiB of mapped file and 0 MiB anonymous
/// from an idle process, so "compress cold memory" has to ask for this.
pub const SWAPPINESS_ANON_ONLY: u32 = 201;

fn swappiness_supported() -> bool {
    SWAPPINESS_SUPPORTED.load(std::sync::atomic::Ordering::Relaxed)
}

fn swappiness_max_supported() -> bool {
    SWAPPINESS_MAX_SUPPORTED.load(std::sync::atomic::Ordering::Relaxed)
}

/// What one memory.reclaim request carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwapArg {
    /// Nothing to write: the request could only evict file cache.
    Skip,
    /// No argument: the kernel's own balance (vm.swappiness).
    Plain,
    Num(u32),
    /// `swappiness=max`: anonymous pages only.
    Max,
}

/// The argument for a request of `requested` swappiness. An anonymous-only
/// request needs free swap/zram and a kernel that can aim at anonymous
/// pages; otherwise it is skipped, because a plain reclaim would drop the
/// file cache it means to spare. Any other request degrades to plain.
fn reclaim_arg(requested: u32, swap_free_mb: u64, num_ok: bool, max_ok: bool) -> SwapArg {
    let room = swap_free_mb > 64;
    if requested >= SWAPPINESS_ANON_ONLY {
        return match (room, max_ok, num_ok) {
            (false, _, _) | (true, false, false) => SwapArg::Skip,
            (true, true, _) => SwapArg::Max,
            (true, false, true) => SwapArg::Num(200),
        };
    }
    if requested > 0 && room && num_ok {
        SwapArg::Num(requested.min(200))
    } else {
        SwapArg::Plain
    }
}

fn reclaim_payload(bytes: u64, arg: SwapArg) -> String {
    match arg {
        SwapArg::Max => format!("{bytes} swappiness=max"),
        SwapArg::Num(s) => format!("{bytes} swappiness={s}"),
        SwapArg::Plain | SwapArg::Skip => bytes.to_string(),
    }
}

/// One memory.reclaim request through `write`. EINVAL means the kernel does
/// not know the argument: that form is marked unsupported and the request
/// retried at once, `max` as 200 (anonymous first) and a number as plain.
/// An anonymous-only request is never retried plain. EAGAIN (partial
/// reclaim) is normal and not a reason to retry.
fn reclaim_with(
    mut write: impl FnMut(&str) -> std::io::Result<()>,
    bytes: u64,
    arg: SwapArg,
    num_ok: &std::sync::atomic::AtomicBool,
    max_ok: &std::sync::atomic::AtomicBool,
) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let einval = |e: &std::io::Error| e.raw_os_error() == Some(EINVAL);
    match arg {
        SwapArg::Skip => false,
        SwapArg::Plain => write(&reclaim_payload(bytes, SwapArg::Plain)).is_ok(),
        SwapArg::Num(_) => match write(&reclaim_payload(bytes, arg)) {
            Ok(()) => true,
            Err(e) if einval(&e) => {
                num_ok.store(false, Relaxed);
                write(&reclaim_payload(bytes, SwapArg::Plain)).is_ok()
            }
            Err(_) => false,
        },
        SwapArg::Max => match write(&reclaim_payload(bytes, SwapArg::Max)) {
            Ok(()) => true,
            Err(e) if einval(&e) => {
                max_ok.store(false, Relaxed);
                match write(&reclaim_payload(bytes, SwapArg::Num(200))) {
                    Ok(()) => true,
                    Err(e) if einval(&e) => {
                        num_ok.store(false, Relaxed);
                        false
                    }
                    Err(_) => false,
                }
            }
            Err(_) => false,
        },
    }
}

fn swap_free_mb() -> u64 {
    let (_, _, _, _, total, used) = mem_info();
    total.saturating_sub(used)
}

fn swap_current(cgpath: &str) -> u64 {
    read_trim(&format!("{CGROOT}{cgpath}/memory.swap.current"))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// Outcome of one reclaim request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// Drop of memory.current, never credited above the request (processes
    /// exiting meanwhile also shrink it). Includes dropped file cache.
    pub freed: u64,
    /// Growth of memory.swap.current: what really went to swap/zram.
    pub swapped: u64,
}

/// Whether a request of `swappiness` can do anything right now (an
/// anonymous-only one needs swap room and kernel support).
fn reclaim_possible(swappiness: u32, swap_free_mb: u64) -> bool {
    reclaim_arg(swappiness, swap_free_mb, swappiness_supported(), swappiness_max_supported()) != SwapArg::Skip
}

/// Ask the kernel to reclaim `bytes` from one of our cgroups (rootless,
/// cgroup v2 memory.reclaim).
fn cg_reclaim(cgpath: &str, bytes: u64, swappiness: u32) -> Reclaimed {
    if bytes == 0 || !cg_path_ok(cgpath) {
        return Reclaimed::default();
    }
    let arg = reclaim_arg(swappiness, swap_free_mb(), swappiness_supported(), swappiness_max_supported());
    if arg == SwapArg::Skip {
        return Reclaimed::default();
    }
    let before = mem_current(cgpath);
    let swap_before = swap_current(cgpath);
    let path = format!("{CGROOT}{cgpath}/memory.reclaim");
    reclaim_with(
        |v| safefs::write_kernel_io(&path, v),
        bytes,
        arg,
        &SWAPPINESS_SUPPORTED,
        &SWAPPINESS_MAX_SUPPORTED,
    );
    Reclaimed {
        freed: credited_drop(before, mem_current(cgpath), bytes),
        swapped: swapped_growth(swap_before, swap_current(cgpath), before),
    }
}

/// File-cache-only reclaim (`swappiness=0`): used when zram is full so cold
/// file pages can still be reclaimed from low-priority scopes with zero disk-swap spill.
fn cg_reclaim_file_only(cgpath: &str, bytes: u64) -> Reclaimed {
    if bytes == 0 || !cg_path_ok(cgpath) || !swappiness_supported() {
        return Reclaimed::default();
    }
    let before = mem_current(cgpath);
    let path = format!("{CGROOT}{cgpath}/memory.reclaim");
    let payload = format!("{bytes} swappiness=0");
    match safefs::write_kernel_io(&path, &payload) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(EINVAL) => {
            SWAPPINESS_SUPPORTED.store(false, std::sync::atomic::Ordering::Relaxed);
            return Reclaimed::default();
        }
        Err(_) => {}
    }
    Reclaimed {
        freed: credited_drop(before, mem_current(cgpath), bytes),
        swapped: 0,
    }
}

/// Swap growth credited to a reclaim: never more than the cgroup held.
fn swapped_growth(before: u64, after: u64, held: u64) -> u64 {
    after.saturating_sub(before).min(held)
}

fn credited_drop(before: u64, after: u64, requested: u64) -> u64 {
    before.saturating_sub(after).min(requested)
}

/// vm.swappiness, -1 when unreadable.
fn vm_swappiness() -> i64 {
    read_trim("/proc/sys/vm/swappiness").and_then(|s| s.parse().ok()).unwrap_or(-1)
}

/// Signal a process through a pidfd. With `start`, only if it is still the
/// process that started then (the pidfd pins it, so check-then-signal on
/// it cannot hit a reused pid).
fn signal(pid: u64, start: Option<u64>, signo: i32) -> bool {
    let Ok(fd) = sys::Pidfd::open(pid) else {
        return false;
    };
    let Some(now) = start_time(pid) else {
        return false;
    };
    if start.is_some_and(|s| s != now) {
        return false;
    }
    fd.signal(signo)
}

/// Signal a family member found by a /proc scan: pinned first, then
/// re-checked to still carry the family's comm and our uid.
fn signal_member(pid: u64, family_comm: &str, signo: i32) -> bool {
    let Ok(fd) = sys::Pidfd::open(pid) else {
        return false;
    };
    if comm(pid) != family_comm || !owned_by_us(pid) {
        return false;
    }
    fd.signal(signo)
}

fn owned_by_us(pid: u64) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(format!("/proc/{pid}"))
        .map(|m| m.uid() == current_uid())
        .unwrap_or(false)
}

/// Total and free capacity across zram swap devices in MiB, parsed from `/proc/swaps`.
/// Excludes disk swapfiles/partitions so effective-availability headroom and
/// proactive reclaim never count slow disk swap as fast compressed RAM.
pub fn zram_stats_from(swaps: &str) -> (u64, u64) {
    let mut total_kb = 0u64;
    let mut free_kb = 0u64;
    for line in swaps.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let Some(dev) = cols.next() else { continue };
        if !dev.contains("zram") {
            continue;
        }
        let _kind = cols.next();
        let size = cols.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let used = cols.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        total_kb = total_kb.saturating_add(size);
        free_kb = free_kb.saturating_add(size.saturating_sub(used));
    }
    (total_kb / 1024, free_kb / 1024)
}

#[cfg(test)]
fn zram_free_mb_from(swaps: &str) -> u64 {
    zram_stats_from(swaps).1
}

pub fn zram_stats() -> (u64, u64) {
    read_trim("/proc/swaps").map(|s| zram_stats_from(&s)).unwrap_or((0, 0))
}

fn zram_free_mb() -> u64 {
    zram_stats().1
}

/// Non-zram (disk/swapfile) swap currently in use, in MiB.
pub fn disk_swap_used_mb_from(swaps: &str) -> u64 {
    let mut used_kb = 0u64;
    for line in swaps.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let Some(name) = cols.next() else { continue };
        if name.contains("zram") {
            continue;
        }
        let _ty = cols.next();
        let _size = cols.next();
        let used = cols.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        used_kb = used_kb.saturating_add(used);
    }
    used_kb / 1024
}

pub fn disk_swap_used_mb() -> u64 {
    read_trim("/proc/swaps").map(|s| disk_swap_used_mb_from(&s)).unwrap_or(0)
}

/// Parse `/sys/block/zram*/mm_stat`: `(orig_data_size, compr_data_size, mem_used_total)` in bytes.
pub fn parse_zram_mm_stat(text: &str) -> Option<(u64, u64, u64)> {
    let mut cols = text.split_whitespace();
    let orig = cols.next()?.parse::<u64>().ok()?;
    let compr = cols.next()?.parse::<u64>().ok()?;
    let used = cols.next()?.parse::<u64>().ok()?;
    Some((orig, compr, used))
}

/// Minimum non-same-page zram `orig_data_size` (256 MiB) required before trusting
/// the live compression ratio; below this floor, small samples produce noisy ratios.
const MIN_ZRAM_RATIO_ORIG_BYTES: u64 = 256 * 1024 * 1024;

fn zram_effective_ratio_from(orig_eff: u64, used_sum: u64) -> f64 {
    if used_sum > 0 && orig_eff >= MIN_ZRAM_RATIO_ORIG_BYTES {
        (orig_eff as f64 / used_sum as f64).clamp(1.0, 8.0)
    } else {
        2.0
    }
}

/// Pure fold across `zram*/mm_stat` texts: excludes `same_pages` from `orig`,
/// enforces the 256 MiB ratio floor, and caps `base_free_mb` by `mem_limit`.
pub fn zram_effective_ratio_and_free_from(
    mm_stats: &[&str],
    base_free_mb: u64,
    page_size: u64,
) -> (f64, u64) {
    let mut orig_eff = 0u64;
    let mut used_sum = 0u64;
    let mut limit_room_bytes: Option<u64> = None;
    for text in mm_stats {
        let cols: Vec<u64> = text
            .split_whitespace()
            .filter_map(|s| s.parse::<u64>().ok())
            .collect();
        if cols.len() < 3 {
            continue;
        }
        let orig = cols[0];
        let used = cols[2];
        let mem_limit = cols.get(3).copied().unwrap_or(0);
        let same_bytes = cols.get(5).copied().unwrap_or(0).saturating_mul(page_size);
        orig_eff = orig_eff.saturating_add(orig.saturating_sub(same_bytes));
        used_sum = used_sum.saturating_add(used);
        if mem_limit > 0 {
            let room = mem_limit.saturating_sub(used);
            limit_room_bytes = Some(limit_room_bytes.unwrap_or(0).saturating_add(room));
        }
    }
    let ratio = zram_effective_ratio_from(orig_eff, used_sum);
    let eff_free = match limit_room_bytes {
        Some(room_b) => base_free_mb.min(room_b / (1024 * 1024)),
        None => base_free_mb,
    };
    (ratio, eff_free)
}

/// Extended `mm_stat` read across `zram0..zram3`: returns
/// `(effective_ratio, effective_free_mb)` where `same_pages` are excluded from
/// `orig` (preventing zero-page ratio inflation), ratios require >= 256 MiB of
/// live sample, and any nonzero `mem_limit` caps the reported free headroom.
fn zram_effective_ratio_and_free(base_free_mb: u64) -> (f64, u64) {
    let mut texts: Vec<String> = Vec::new();
    for i in 0..4 {
        if let Some(text) = read_trim(&format!("/sys/block/zram{i}/mm_stat")) {
            texts.push(text);
        }
    }
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    zram_effective_ratio_and_free_from(&refs, base_free_mb, sys::page_size())
}

/// Pure calculation of swappable anonymous memory in MiB:
/// `Active(anon) + Inactive(anon)` (Linux LRU lists already exclude `Unevictable`),
/// minus `session.slice`'s `active_anon + inactive_anon` when `memory.swap.max == 0`.
pub fn swappable_anon_mb_from(
    meminfo: &str,
    session_swap_max: Option<&str>,
    session_mem_stat: Option<&str>,
) -> u64 {
    let kb = |r: &str| r.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let mut act_kb = 0u64;
    let mut inact_kb = 0u64;
    for line in meminfo.lines() {
        if let Some(r) = line.strip_prefix("Active(anon):") {
            act_kb = kb(r);
        } else if let Some(r) = line.strip_prefix("Inactive(anon):") {
            inact_kb = kb(r);
        }
    }
    let mut sess_anon_kb = 0u64;
    if session_swap_max.map(str::trim) == Some("0") {
        if let Some(st) = session_mem_stat {
            let mut sa = 0u64;
            let mut si = 0u64;
            for line in st.lines() {
                if let Some(r) = line.strip_prefix("active_anon ") {
                    sa = kb(r);
                } else if let Some(r) = line.strip_prefix("inactive_anon ") {
                    si = kb(r);
                }
            }
            sess_anon_kb = sa.saturating_add(si) / 1024;
        }
    }
    act_kb.saturating_add(inact_kb).saturating_sub(sess_anon_kb) / 1024
}

/// Read `/proc/meminfo` once and return `(swappable_anon_mb, gpu_reclaim_mb)`.
fn meminfo_swappable_and_gpu_reclaim_mb() -> (u64, u64) {
    let Some(mi) = read_trim("/proc/meminfo") else {
        return (0, 0);
    };
    let uid = current_uid();
    let sdir = format!("{CGROOT}/user.slice/user-{uid}.slice/user@{uid}.service/session.slice");
    let swap_max = read_trim(&format!("{sdir}/memory.swap.max"));
    let mem_stat = if swap_max.as_deref().map(str::trim) == Some("0") {
        read_trim(&format!("{sdir}/memory.stat"))
    } else {
        None
    };
    (
        swappable_anon_mb_from(&mi, swap_max.as_deref(), mem_stat.as_deref()),
        gpu_reclaim_mb_from(&mi),
    )
}

/// Reclaimable GPU pool reported by kernel drivers (`GPUReclaim:` in `/proc/meminfo`;
/// 0 on drivers without `GPUReclaim`).
pub fn gpu_reclaim_mb_from(meminfo: &str) -> u64 {
    for line in meminfo.lines() {
        if let Some(r) = line.strip_prefix("GPUReclaim:") {
            let kb = r
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            return kb / 1024;
        }
    }
    0
}

/// Sum `(orig_data_size, mem_used_total)` in exact bytes across zram devices (`zram0..zram3`).
pub fn zram_mm_bytes() -> Option<(u64, u64)> {
    let mut found = false;
    let mut orig = 0u64;
    let mut used = 0u64;
    for i in 0..4 {
        let Some(text) = read_trim(&format!("/sys/block/zram{i}/mm_stat")) else {
            continue;
        };
        if let Some((o, _, u)) = parse_zram_mm_stat(&text) {
            found = true;
            orig = orig.saturating_add(o);
            used = used.saturating_add(u);
        }
    }
    found.then_some((orig, used))
}

fn zram_active_algo() -> String {
    let Some(text) = read_trim("/sys/block/zram0/comp_algorithm") else {
        return String::new();
    };
    for tok in text.split_whitespace() {
        if let Some(a) = tok.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            return cap_str(a);
        }
    }
    String::new()
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompStats {
    pub kind: &'static str,
    pub orig_mb: u64,
    pub used_mb: u64,
    pub cap_mb: u64,
    pub free_mb: u64,
    pub algo: String,
}

impl CompStats {
    pub fn ratio(&self) -> f64 {
        if self.used_mb > 0 && self.orig_mb > 0 {
            (self.orig_mb as f64 / self.used_mb as f64).clamp(1.0, 20.0)
        } else {
            2.0
        }
    }
    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "orig_mb": self.orig_mb,
            "used_mb": self.used_mb,
            "cap_mb": self.cap_mb,
            "free_mb": self.free_mb,
            "algo": self.algo.as_str()
        })
    }
}

/// Live RAM-compression ledger from `/sys/block/zram*/mm_stat` (or `Zswap`/`Zswapped` in `/proc/meminfo`).
pub fn comp_stats() -> Option<CompStats> {
    let (cap_mb, free_mb) = zram_stats();
    if cap_mb > 0 {
        let (orig_b, used_b) = zram_mm_bytes().unwrap_or((0, 0));
        return Some(CompStats {
            kind: "zram",
            orig_mb: orig_b / (1024 * 1024),
            used_mb: used_b / (1024 * 1024),
            cap_mb,
            free_mb,
            algo: zram_active_algo(),
        });
    }
    let mi = read_trim("/proc/meminfo")?;
    let mut zswap_kb = 0u64;
    let mut zswapped_kb = 0u64;
    for line in mi.lines() {
        let kb = |r: &str| r.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        if let Some(r) = line.strip_prefix("Zswap:") {
            zswap_kb = kb(r);
        } else if let Some(r) = line.strip_prefix("Zswapped:") {
            zswapped_kb = kb(r);
        }
    }
    if zswap_kb > 0 || zswapped_kb > 0 {
        return Some(CompStats {
            kind: "zswap",
            orig_mb: zswapped_kb / 1024,
            used_mb: zswap_kb / 1024,
            cap_mb: 0,
            free_mb: 0,
            algo: read_trim("/sys/module/zswap/parameters/compressor").unwrap_or_default(),
        });
    }
    None
}

/// O(1) resident unified GPU memory (MiB) on Apple Silicon (`aurora`/`asahi`)
/// or integrated AMD APUs (cached topology once; 0 syscalls on discrete-GPU desktops).
pub fn uma_gpu_mb() -> u64 {
    // Each cached entry is (sysfs_path, is_agx_gpu_memory)
    static UMA_SOURCES: std::sync::OnceLock<Vec<(String, bool)>> = std::sync::OnceLock::new();
    let sources = UMA_SOURCES.get_or_init(|| {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir("/sys/class/drm") else {
            return out;
        };
        for ent in rd.flatten().take(16) {
            let name = ent.file_name();
            let Some(ns) = name.to_str() else { continue };
            if !ns.starts_with("card") || ns.contains('-') {
                continue;
            }
            let dev = format!("/sys/class/drm/{ns}/device");
            let agx = format!("{dev}/gpu_memory");
            if std::path::Path::new(&agx).is_file() {
                out.push((agx, true));
                continue;
            }
            if let Some(vt) =
                read_trim(&format!("{dev}/mem_info_vram_total")).and_then(|s| s.parse::<u64>().ok())
            {
                let gtt = format!("{dev}/mem_info_gtt_used");
                if vt <= 1024 * 1024 * 1024 && std::path::Path::new(&gtt).is_file() {
                    out.push((gtt, false));
                }
            }
        }
        out
    });
    if sources.is_empty() {
        return 0;
    }
    let mut total_bytes = 0u64;
    for (path, is_agx) in sources {
        if *is_agx {
            if let Some(gm) = read_trim(path) {
                total_bytes = total_bytes.saturating_add(gpu::agx_resident_bytes(&gm));
            }
        } else if let Some(gu) = read_trim(path).and_then(|s| s.parse::<u64>().ok()) {
            total_bytes = total_bytes.saturating_add(gu);
        }
    }
    total_bytes / (1024 * 1024)
}

fn zswap_status() -> (bool, bool, bool) {
    // (kernel supports it, currently enabled, swap already zram-backed)
    // Omarchy stock ships swap-on-zram with zswap deliberately OFF: zram
    // already compresses in RAM, so the enable-zswap banner must not nag.
    let p = "/sys/module/zswap/parameters/enabled";
    let zram = read_trim("/proc/swaps")
        .map(|s| s.lines().skip(1).any(|l| l.contains("zram")))
        .unwrap_or(false);
    if !std::path::Path::new(p).exists() {
        return (false, false, zram);
    }
    let enabled = read_trim(p).as_deref() == Some("Y");
    (true, enabled, zram)
}

/// Read a string UI pref from prefs.json without cloning the whole prefs Value.
fn pref_str(key: &str, dflt: &str) -> String {
    with_prefs(|v| {
        v.get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| dflt.to_string())
    })
}

/// Read a numeric UI pref from prefs.json (written by `pref K V`) without cloning.
fn pref_num(key: &str, dflt: f64) -> f64 {
    with_prefs(|v| match v.get(key) {
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(x) => x.as_f64().unwrap_or(dflt),
        None => dflt,
    })
}

/// Pressure thresholds (prefs-backed; env still wins, for testing).
/// The user configures the maximum USED RAM % they tolerate (watchMaxRam);
/// unset, the default comes from the machine's RAM (MemProfile: 88% on
/// 8 GB up to 94% on 64 GB). The watchdog trips when FREE RAM falls below
/// the remainder.
fn crit_avail_pct() -> f64 {
    let env: Option<f64> = env::var("TM_CRIT_AVAIL_PCT").ok().and_then(|v| v.parse().ok());
    if let Some(n) = env {
        return n; // never touches prefs.json
    }
    let saved = with_prefs(|v| v.get("watchMaxRam").and_then(Value::as_f64));
    crit_avail_from(env, saved, governor::MemProfile::current().default_max_ram_pct)
}

fn crit_avail_from(env: Option<f64>, saved_max_ram: Option<f64>, default_max_ram: u32) -> f64 {
    if let Some(n) = env {
        return n;
    }
    100.0 - saved_max_ram.unwrap_or(default_max_ram as f64).clamp(50.0, 99.0)
}
fn crit_psi() -> f64 {
    env::var("TM_CRIT_PSI")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30.0)
}
/// CPU % above which the watchdog also freezes (0 = CPU trigger off).
fn crit_cpu_pct() -> f64 {
    if let Ok(v) = env::var("TM_CRIT_CPU_PCT") {
        if let Ok(n) = v.parse() {
            return n;
        }
    }
    let n = pref_num("watchMaxCpu", 0.0);
    if n <= 0.0 {
        0.0
    } else {
        n.clamp(50.0, 99.0)
    }
}
fn recover_avail_pct() -> f64 {
    env::var("TM_RECOVER_AVAIL_PCT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(12.0)
}
fn max_freeze_per_episode() -> u32 {
    env::var("TM_MAX_FREEZE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3)
}

/// Pure evaluation of `(avail_pct, eff_avail_pct, critical)` from pre-read
/// inputs (shared by both the watchdog and `state`, and directly unit-testable).
pub fn pressure_eval(
    total: u64,
    avail: u64,
    psi_some: f64,
    psi_full: f64,
    crit: f64,
    crit_psi_val: f64,
    zram_backed: bool,
    zram_free: u64,
    ratio: f64,
    swappable_cap: u64,
    gpu_reclaim: u64,
) -> (f64, f64, bool) {
    let pct = if total > 0 {
        avail as f64 * 100.0 / total as f64
    } else {
        100.0
    };
    let capped_zram_free = if zram_backed { zram_free.min(swappable_cap) } else { 0 };
    let eff_pct = effective_avail_pct_full(
        total,
        avail,
        capped_zram_free,
        zram_backed,
        gpu_reclaim,
        psi_some,
        ratio,
    );
    let critical = freeze_critical_v2(
        pct,
        eff_pct,
        crit,
        psi_full,
        crit_psi_val,
        zram_backed,
        capped_zram_free,
        total,
    );
    (pct, eff_pct, critical)
}

/// `(avail_pct, eff_avail_pct, critical)` shared by both the watchdog and `state`.
fn pressure_details(total: u64, avail: u64, psi_some: f64, psi_full: f64) -> (f64, f64, bool) {
    let (zram_cap, zram_free_raw) = zram_stats();
    let zram_backed = zram_cap > 0;
    let (ratio, zram_free) = if zram_backed {
        zram_effective_ratio_and_free(zram_free_raw)
    } else {
        (2.0, 0)
    };
    let (swappable_cap, gpu_reclaim) = meminfo_swappable_and_gpu_reclaim_mb();
    pressure_eval(
        total,
        avail,
        psi_some,
        psi_full,
        crit_avail_pct(),
        crit_psi(),
        zram_backed,
        zram_free,
        ratio,
        swappable_cap,
        gpu_reclaim,
    )
}

/// (avail_pct, critical) — fast-paths idle ticks where `pct >= crit` so the
/// watchdog skips `/proc/meminfo`, `session.slice/memory.stat`, `/proc/swaps`,
/// and `zram*/mm_stat` whenever `eff_pct` cannot influence the gate.
fn pressure(total: u64, avail: u64, psi_some: f64, psi_full: f64) -> (f64, bool) {
    let pct = if total > 0 {
        avail as f64 * 100.0 / total as f64
    } else {
        100.0
    };
    let crit = crit_avail_pct();
    if pct >= crit {
        return (pct, pct < crit * 1.5 && psi_full >= crit_psi());
    }
    let (_, _, critical) = pressure_details(total, avail, psi_some, psi_full);
    (pct, critical)
}

/// Legacy pure helper kept for regression tests.
#[cfg(test)]
fn freeze_critical(pct: f64, crit: f64, psi_full: f64, crit_psi: f64) -> bool {
    pct < crit || (pct < crit * 1.5 && psi_full >= crit_psi)
}

/// Raw emergency floor (`4–6%`, never higher than the user's configured `crit`).
pub fn raw_emergency_floor(crit: f64) -> f64 {
    (crit * 0.5).clamp(4.0, 6.0).min(crit)
}

/// ZRAM-aware real-scarcity watchdog gate:
/// - Never freezes when ample fast ZRAM headroom exists (`>= max(total/20, min(512, total/8))`)
///   and `psi_full < 10.0` (prevents false-positive pause spirals on 16 GiB
///   unified-memory Macs where GPU buffers depress raw `MemAvailable` while ZRAM sits empty).
/// - Always preserves a hard raw floor (`4–6%`, capped at `crit`) so genuine sudden OOM never slips past.
pub fn freeze_critical_v2(
    pct: f64,
    eff_pct: f64,
    crit: f64,
    psi_full: f64,
    crit_psi: f64,
    zram_backed: bool,
    zram_free_mb: u64,
    total_mb: u64,
) -> bool {
    let raw_floor = raw_emergency_floor(crit);
    if pct < raw_floor {
        return true;
    }
    if pct < crit * 1.5 && psi_full >= crit_psi {
        return true;
    }
    let min_zram_free = (total_mb / 20).max(512u64.min(total_mb / 8));
    if pct < crit {
        if !zram_backed || zram_free_mb < min_zram_free || eff_pct < crit || psi_full >= 10.0 {
            return true;
        }
    }
    false
}

/// Clean file + executable (.text) page cache in MiB (`Active(file)` + `Inactive(file)`).
fn file_cache_mb() -> u64 {
    let mut active_kb = 0u64;
    let mut inactive_kb = 0u64;
    if let Some(mi) = read_trim("/proc/meminfo") {
        for line in mi.lines() {
            let kb = |r: &str| -> u64 {
                r.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0)
            };
            if let Some(r) = line.strip_prefix("Active(file):") {
                active_kb = kb(r);
            } else if let Some(r) = line.strip_prefix("Inactive(file):") {
                inactive_kb = kb(r);
            }
        }
    }
    active_kb.saturating_add(inactive_kb) / 1024
}

/// macOS `kern.memorystatus_level`-style effective availability percentage:
/// combines Linux `MemAvailable` with compressible zram swap headroom (capped
/// to swappable anon) and a conservative `GPUReclaim / 2` shrinker-pool credit
/// when memory stalls are low. Never alters raw `avail_pct` or raw OOM floors.
pub fn effective_avail_pct_full(
    total_mb: u64,
    avail_mb: u64,
    swap_free_mb: u64,
    zram_backed: bool,
    gpu_reclaim_mb: u64,
    psi_some: f64,
    ratio: f64,
) -> f64 {
    if total_mb == 0 {
        return 0.0;
    }
    let base = (avail_mb as f64 / total_mb as f64) * 100.0;
    let psi_scale = if psi_some < 10.0 {
        1.0 - (psi_some.max(0.0) / 10.0)
    } else {
        0.0
    };
    let eff_gain = (1.0 - 1.0 / ratio.clamp(1.2, 8.0)).clamp(0.15, 0.85);
    let zram_credit = if zram_backed && swap_free_mb > 0 && psi_scale > 0.0 {
        let cap = ((swap_free_mb as f64) * eff_gain).min((total_mb / 4) as f64);
        cap * psi_scale
    } else {
        0.0
    };
    let gpu_credit = if gpu_reclaim_mb > 0 && psi_scale > 0.0 {
        (gpu_reclaim_mb as f64 * 0.5) * psi_scale
    } else {
        0.0
    };
    let eff = ((avail_mb as f64 + zram_credit + gpu_credit) / total_mb as f64) * 100.0;
    eff.max(base).min(99.0)
}

#[cfg(test)]
fn effective_avail_pct_with_ratio(
    total_mb: u64,
    avail_mb: u64,
    swap_free_mb: u64,
    zram_backed: bool,
    psi_some: f64,
    ratio: f64,
) -> f64 {
    effective_avail_pct_full(total_mb, avail_mb, swap_free_mb, zram_backed, 0, psi_some, ratio)
}

#[cfg(test)]
fn effective_avail_pct(total_mb: u64, avail_mb: u64, swap_free_mb: u64, zram_backed: bool, psi_some: f64) -> f64 {
    effective_avail_pct_with_ratio(total_mb, avail_mb, swap_free_mb, zram_backed, psi_some, 2.0)
}

/// (mem_total_mb, mem_avail_mb, psi_some_avg10, psi_full_avg10, swap_total_mb, swap_used_mb, psi_some_total_us, psi_full_total_us)
fn mem_info_full() -> (u64, u64, f64, f64, u64, u64, u64, u64) {
    let mut total = 0;
    let mut avail = 0;
    let mut swap_total = 0;
    let mut swap_free = 0;
    if let Some(mi) = read_trim("/proc/meminfo") {
        for line in mi.lines() {
            let kb = |r: &str| -> u64 {
                r.split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0)
                    / 1024
            };
            if let Some(r) = line.strip_prefix("MemTotal:") {
                total = kb(r);
            } else if let Some(r) = line.strip_prefix("MemAvailable:") {
                avail = kb(r);
            } else if let Some(r) = line.strip_prefix("SwapTotal:") {
                swap_total = kb(r);
            } else if let Some(r) = line.strip_prefix("SwapFree:") {
                swap_free = kb(r);
            }
        }
    }
    let mut psi_some = 0.0;
    let mut psi_full = 0.0;
    let mut some_us = 0u64;
    let mut full_us = 0u64;
    if let Some(p) = read_trim("/proc/pressure/memory") {
        for line in p.lines() {
            let is_some = line.starts_with("some");
            let is_full = line.starts_with("full");
            for tok in line.split_whitespace() {
                if let Some(v) = tok.strip_prefix("avg10=") {
                    let n: f64 = v.parse().unwrap_or(0.0);
                    if is_some {
                        psi_some = n;
                    } else if is_full {
                        psi_full = n;
                    }
                } else if let Some(v) = tok.strip_prefix("total=") {
                    let n: u64 = v.parse().unwrap_or(0);
                    if is_some {
                        some_us = n;
                    } else if is_full {
                        full_us = n;
                    }
                }
            }
        }
    }
    (
        total,
        avail,
        psi_some,
        psi_full,
        swap_total,
        swap_total.saturating_sub(swap_free),
        some_us,
        full_us,
    )
}

/// (mem_total_mb, mem_avail_mb, psi_some_avg10, psi_full_avg10, swap_total_mb, swap_used_mb)
fn mem_info() -> (u64, u64, f64, f64, u64, u64) {
    let (t, a, ps, pf, st, su, _, _) = mem_info_full();
    (t, a, ps, pf, st, su)
}

/// Escaped JSON string CONTENT (no quotes), truncated to FIELD_CAP chars,
/// for the hand-built state output.
fn json_escape(s: &str) -> String {
    let q = json::quote(&cap_str(s));
    q[1..q.len() - 1].to_string()
}

fn win_json(w: &Win) -> String {
    format!(
        "{{\"addr\":\"{}\",\"x\":{},\"y\":{},\"w\":{},\"h\":{},\"ws\":{},\"mon\":\"{}\",\"pinned\":{},\"title\":\"{}\"}}",
        json_escape(&w.address),
        w.x,
        w.y,
        w.w,
        w.h,
        w.ws,
        json_escape(&w.monitor),
        w.pinned,
        json_escape(&w.title)
    )
}

/// Human role of a subprocess, parsed from its cmdline. Chromium/Electron
/// children all share the parent's comm; the --type flag is what
/// distinguishes a tab renderer from the GPU process or network service.
fn proc_role(pid: u64) -> String {
    let Some(raw) = safefs::read_kernel(&format!("/proc/{pid}/cmdline"), CAP_CMDLINE) else {
        return String::new();
    };
    let s = String::from_utf8_lossy(&raw).replace('\0', " ");
    if let Some(i) = s.find("--type=") {
        let t = &s[i + 7..];
        let end = t.find(' ').unwrap_or(t.len());
        return match &t[..end] {
            "renderer" => "renderer".into(),
            "gpu-process" => "gpu".into(),
            "utility" => {
                // --utility-sub-type=network.mojom.NetworkService -> "network"
                if let Some(j) = s.find("--utility-sub-type=") {
                    let u = &s[j + 19..];
                    let ue = u.find(' ').unwrap_or(u.len());
                    u[..ue].split('.').next().unwrap_or("utility").to_string()
                } else {
                    "utility".into()
                }
            }
            "zygote" => "zygote".into(),
            "crashpad-handler" => "crashpad".into(),
            other => other.to_string(),
        };
    }
    if s.contains("crashpad") {
        return "crashpad".into();
    }
    String::new()
}

/// All user pids sharing a comm (the app's full "family", across scopes —
/// chrome splits into 2+ scopes; the tree/freeze must treat it as ONE app).
fn comm_family(pid: u64) -> Vec<u64> {
    let target = comm(pid);
    let mut out = FAMILIES.with(|f| {
        let mut f = f.borrow_mut();
        let fresh = matches!(&*f, Some((t, _)) if t.elapsed() < FAMILY_TTL);
        if !fresh {
            *f = Some((std::time::Instant::now(), user_comms()));
        }
        f.as_ref()
            .and_then(|(_, m)| m.get(&target).cloned())
            .unwrap_or_default()
    });
    if out.is_empty() {
        out.push(pid);
    }
    out
}

/// One /proc pass grouping the user's pids by comm. Callers ask for many
/// families per tick (every window, every background group): scanning /proc
/// once per family made the watchdog O(apps × procs).
const FAMILY_TTL: std::time::Duration = std::time::Duration::from_millis(250);

thread_local! {
    static FAMILIES: std::cell::RefCell<Option<(std::time::Instant, BTreeMap<String, Vec<u64>>)>> =
        const { std::cell::RefCell::new(None) };
}

fn user_comms() -> BTreeMap<String, Vec<u64>> {
    use std::os::unix::fs::MetadataExt;
    let uid = current_uid();
    let self_pid = std::process::id() as u64;
    let mut map: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return map;
    };
    for e in entries.flatten() {
        let Some(p) = e.file_name().to_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        if p == self_pid {
            continue;
        }
        let Ok(md) = fs::metadata(e.path()) else {
            continue;
        };
        if md.uid() != uid {
            continue;
        }
        map.entry(comm(p)).or_default().push(p);
    }
    map
}

/// Unique freezable (cgpath, unit) pairs covering a process family.
/// When the family holds at least one `.scope` (windowed app), unrelated
/// `.service` units (e.g. a companion manager or AppImage supervisor) are not
/// dragged into the freeze set.
fn family_scopes(family: &[u64]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for p in family {
        if let Some((cg, u)) = proc_cgroup(*p) {
            if !out.iter().any(|(_, uu)| uu == &u) && scope_safe_to_freeze(&cg, &u) {
                out.push((cg, u));
            }
        }
    }
    if out.iter().any(|(_, u)| u.ends_with(".scope")) {
        out.retain(|(_, u)| u.ends_with(".scope"));
    }
    out
}

/// When `scopes` holds `.scope` units, drop any family PID belonging to a
/// `.service` unit so it does not fall through to `SIGSTOP` in `freeze_members`.
fn filter_family_for_scopes(family: Vec<u64>, scopes: &[(String, String)]) -> Vec<u64> {
    if !scopes.iter().any(|(_, u)| u.ends_with(".scope")) {
        return family;
    }
    family
        .into_iter()
        .filter(|&p| proc_cgroup(p).is_none_or(|(_, u)| !u.ends_with(".service")))
        .collect()
}

/// Background process groups (no window), grouped by comm, summed RSS.
struct BgRec {
    name: String,
    rss_mb: u64,
    swap_mb: u64,
    procs: usize,
    pid: u64, // biggest pid of the group (representative for actions)
    unit: String,
    mechanism: &'static str,
    frozen: bool,
}

/// Per-process swap usage (VmSwap, kB) — cheap status read.
fn swap_kb(pid: u64) -> u64 {
    status_kb(pid).1
}

fn collect_background_with_cache(
    by_pid: &BTreeMap<u64, Vec<Win>>,
    marks: &[u64],
    mut pss_cache: Option<&mut PssCache>,
) -> Vec<BgRec> {
    use std::os::unix::fs::MetadataExt;
    let uid = current_uid();
    let self_pid = std::process::id() as u64;
    // Comms that own a window live in the windowed section (their background
    // scope-mates are inside that row's tree) — never duplicated here.
    let windowed_comms: Vec<String> = by_pid
        .keys()
        .map(|p| comm(*p))
        .filter(|c| !EXCLUDE_COMMS.contains(&c.as_str()))
        .collect();
    let mut groups: BTreeMap<String, (u64, u64, Vec<u64>)> = BTreeMap::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        if windowed_set_contains(by_pid, pid) || pid == self_pid {
            continue;
        }
        let Ok(md) = fs::metadata(e.path()) else {
            continue;
        };
        if md.uid() != uid {
            continue;
        }
        let c = comm(pid);
        if EXCLUDE_COMMS.contains(&c.as_str()) || windowed_comms.contains(&c) {
            continue;
        }
        let r = rss_kb(pid);
        let g = groups.entry(c).or_insert((0, 0, Vec::new()));
        g.0 += r;
        g.1 += swap_kb(pid);
        g.2.push(pid);
    }
    let our_units = marker_units();
    let mut out: Vec<BgRec> = groups
        .into_iter()
        .filter_map(|(name, (rkb, skb, pids))| {
            let biggest = pids
                .iter()
                .max_by_key(|p| rss_kb(**p))
                .copied()
                .unwrap_or(0);
            // Filter tiny (<30 MiB) unfrozen groups BEFORE calling scope_safe_to_freeze
            // (which walks cgroup subtrees, comm/exe, and FUSE fds).
            let maybe_marked = marks.contains(&biggest) || !our_units.is_empty();
            if rkb + skb < MIN_BG_RSS_KB && !maybe_marked {
                return None;
            }
            let cg_info = proc_cgroup(biggest);
            let frozen_hint = match &cg_info {
                Some((cg, u)) => our_units.contains(u) || scope_frozen(cg),
                None => marks.contains(&biggest) && pid_stopped(biggest),
            };
            if rkb + skb < MIN_BG_RSS_KB && !frozen_hint {
                return None;
            }
            let (mechanism, unit, frozen) = match cg_info {
                Some((cg, u)) if scope_safe_to_freeze(&cg, &u) => {
                    let f = frozen_hint || scope_frozen(&cg) || our_units.contains(&u);
                    ("scope", u, f)
                }
                _ => (
                    "signal",
                    String::new(),
                    marks.contains(&biggest) && pid_stopped(biggest),
                ),
            };
            if rkb + skb < MIN_BG_RSS_KB && !frozen {
                return None;
            }
            let mem_kb = match pss_cache.as_deref_mut() {
                Some(cache) => family_mem_kb_cached(&pids, 0, cache),
                None => rkb,
            };
            if mem_kb + skb < MIN_BG_RSS_KB && !frozen {
                return None;
            }
            Some(BgRec {
                name,
                rss_mb: mem_kb / 1024,
                swap_mb: skb / 1024,
                procs: pids.len(),
                pid: biggest,
                unit,
                mechanism,
                frozen,
            })
        })
        .collect();
    out.sort_by(|a, b| (b.rss_mb + b.swap_mb).cmp(&(a.rss_mb + a.swap_mb)));
    out.truncate(40);
    out
}

fn collect_background(by_pid: &BTreeMap<u64, Vec<Win>>, marks: &[u64], use_pss: bool) -> Vec<BgRec> {
    if use_pss {
        let mut cache = PssCache::load();
        let out = collect_background_with_cache(by_pid, marks, Some(&mut cache));
        cache.save();
        out
    } else {
        collect_background_with_cache(by_pid, marks, None)
    }
}

fn windowed_set_contains(by_pid: &BTreeMap<u64, Vec<Win>>, pid: u64) -> bool {
    by_pid.contains_key(&pid)
}

/// System daemons: processes NOT owned by the session user, grouped by comm,
/// sorted by RSS. Informational only — we cannot (and must not) signal
/// foreign pids, so the UI renders no action buttons for these rows.
fn collect_system(by_pid: &BTreeMap<u64, Vec<Win>>) -> Vec<BgRec> {
    system_groups(by_pid).into_iter().map(|(r, _)| r).collect()
}

/// The top system groups with every pid of each: the history sums their
/// CPU (comm_family only knows the user's own pids).
fn system_groups(by_pid: &BTreeMap<u64, Vec<Win>>) -> Vec<(BgRec, Vec<u64>)> {
    use std::os::unix::fs::MetadataExt;
    let uid = current_uid();
    let self_pid = std::process::id() as u64;
    let windowed_comms: Vec<String> = by_pid
        .keys()
        .map(|p| comm(*p))
        .filter(|c| !EXCLUDE_COMMS.contains(&c.as_str()))
        .collect();
    let mut groups: BTreeMap<String, (u64, Vec<u64>)> = BTreeMap::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        if windowed_set_contains(by_pid, pid) || pid == self_pid {
            continue;
        }
        let Ok(md) = fs::metadata(e.path()) else {
            continue;
        };
        if md.uid() == uid {
            continue; // ours: already listed under Apps/Background
        }
        // Fast lockless kthread skip: kernel threads carry VmSize=0 in statm,
        // avoiding ~420 wasted /proc/PID/comm + /proc/PID/status opens per tick.
        let Some((r, _)) = statm_kb(pid) else {
            continue;
        };
        if r == 0 {
            continue;
        }
        let c = comm(pid);
        if EXCLUDE_COMMS.contains(&c.as_str()) || windowed_comms.contains(&c) {
            continue;
        }
        let g = groups.entry(c).or_insert((0, Vec::new()));
        g.0 += r;
        g.1.push(pid);
    }
    let mut out: Vec<(BgRec, Vec<u64>)> = groups
        .into_iter()
        .map(|(name, (rkb, pids))| {
            let rec = BgRec {
                name,
                rss_mb: rkb / 1024,
                swap_mb: 0, // system daemons: informational only, no swap tally
                procs: pids.len(),
                pid: pids.iter().copied().max().unwrap_or(0),
                unit: String::new(),
                mechanism: "signal",
                frozen: false,
            };
            (rec, pids)
        })
        .collect();
    out.sort_by(|a, b| b.0.rss_mb.cmp(&a.0.rss_mb));
    // Keep it short: this section shares the scroll viewport with the app
    // list — 6 top offenders usually fit without pushing it below the fold.
    out.truncate(6);
    out
}

/// `brief`: windowed apps only (no background/system scans) for the polls
/// while the card is closed: the veils and the pill need nothing else.
fn cmd_state(brief: bool) {
    println!("{}", build_state_json(brief));
}

fn build_state_json(brief: bool) -> String {
    let mons = monitors();
    let mut by_pid: BTreeMap<u64, Vec<Win>> = BTreeMap::new();
    for w in clients(&mons) {
        by_pid.entry(w.pid).or_default().push(w);
    }

    let our_marks = marker_pids();
    let our_units = marker_units();
    let global_drm = if brief || by_pid.is_empty() {
        BTreeMap::new()
    } else {
        gpu::global_drm_per_pid_kb()
    };
    let mut pss_cache = if brief { None } else { Some(PssCache::load()) };
    let mut apps = Vec::new();
    for (pid, wins) in &by_pid {
        let c = comm(*pid);
        if EXCLUDE_COMMS.contains(&c.as_str()) {
            continue;
        }
        // ONE row per app: PSS/procs cover the whole comm family (the
        // "background" scope-mates are inside this row's tree).
        let family = comm_family(*pid);
        let scopes = family_scopes(&family);
        let drm_kb = if brief { 0 } else { drm_family_kb_from(&family, &global_drm) };
        let rss_total_kb: u64 = if brief {
            family.iter().map(|p| rss_kb(*p)).sum()
        } else if let Some(cache) = pss_cache.as_mut() {
            family_mem_kb_cached(&family, drm_kb, cache)
        } else {
            family_mem_kb(&family, drm_kb)
        };
        let gpu_mb = drm_kb / 1024;
        let swap_mb: u64 = if brief {
            0
        } else {
            let cg_swap_mb = scopes
                .iter()
                .map(|(cg, _)| read_trim(&format!("{CGROOT}{cg}/memory.swap.current")).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0))
                .sum::<u64>()
                / (1024 * 1024);
            let vm_swap_mb = family_vm_swap_kb(&family) / 1024;
            cg_swap_mb.max(vm_swap_mb)
        };
        let (mechanism, unit, frozen) = if !scopes.is_empty() {
            // Frozen = kernel says so OR we marked the unit (covers the
            // async freeze transition, when RSS may already be squeezed
            // below the listing floor and the row would otherwise vanish).
            let f = scopes.iter().any(|(cg, _)| scope_frozen(cg))
                || scopes.iter().any(|(_, u)| our_units.contains(u));
            ("scope", scopes[0].1.clone(), f)
        } else {
            // Signal mechanism: only report apps WE stopped (self-stopped
            // processes like updaters must not show up as paused).
            let marked = our_marks.contains(pid) && pid_stopped(*pid);
            let u = proc_cgroup(*pid).map(|(_, u)| u).unwrap_or_default();
            ("signal", u, marked)
        };
        // Windowed apps ALWAYS list: their window is on screen. No RSS floor
        // — a just-thawed app sits below it while its pages fault back in
        // from swap, and hiding the row then makes it "vanish after resume".
        apps.push((
            *pid,
            wins,
            mechanism,
            rss_total_kb / 1024,
            gpu_mb,
            swap_mb,
            frozen,
            unit,
            family.len(),
        ));
    }
    apps.sort_by(|a, b| (b.3 + b.4).cmp(&(a.3 + a.4)));
    apps.truncate(MAX_APPS);

    let mut out = String::from("\"apps\":[");
    let mut first = true;
    for (pid, wins, mechanism, rss_mb, gpu_mb, swap_mb, frozen, unit, nprocs) in &apps {
        if !first {
            out.push(',');
        }
        first = false;
        let wins_json: Vec<String> = wins.iter().take(64).map(win_json).collect();
        let c = comm(*pid);
        out.push_str(&format!(
            "{{\"pid\":{pid},\"start\":{},\"name\":\"{}\",\"title\":\"{}\",\"class\":\"{}\",\"rss_mb\":{rss_mb},\"gpu_mb\":{gpu_mb},\"swap_mb\":{swap_mb},\"unit\":\"{}\",\"mechanism\":\"{mechanism}\",\"frozen\":{frozen},\"windows\":{},\"procs\":{nprocs},\"wins\":[{}]}}",
            start_time(*pid).unwrap_or(0),
            json_escape(&c),
            json_escape(&wins[0].title),
            json_escape(&wins[0].class),
            json_escape(unit),
            wins.len(),
            wins_json.join(",")
        ));
    }
    out.push(']');

    let background = if brief {
        Vec::new()
    } else {
        collect_background_with_cache(&by_pid, &our_marks, pss_cache.as_mut())
    };
    if let Some(cache) = pss_cache.as_ref() {
        cache.save();
    }
    let mut bg_json = String::from("\"background\":[");
    let mut first = true;
    for b in &background {
        if !first {
            bg_json.push(',');
        }
        first = false;
        bg_json.push_str(&format!(
            "{{\"pid\":{},\"start\":{},\"name\":\"{}\",\"rss_mb\":{},\"swap_mb\":{},\"procs\":{},\"unit\":\"{}\",\"mechanism\":\"{}\",\"frozen\":{}}}",
            b.pid,
            start_time(b.pid).unwrap_or(0),
            json_escape(&b.name),
            b.rss_mb,
            b.swap_mb,
            b.procs,
            json_escape(&b.unit),
            b.mechanism,
            b.frozen
        ));
    }
    bg_json.push(']');

    // System daemons (not ours): same row shape, no actionable fields.
    let system = if brief { Vec::new() } else { collect_system(&by_pid) };
    let mut sys_json = String::from("\"system\":[");
    let mut first = true;
    for s in &system {
        if !first {
            sys_json.push(',');
        }
        first = false;
        sys_json.push_str(&format!(
            "{{\"pid\":{},\"start\":{},\"name\":\"{}\",\"rss_mb\":{},\"procs\":{}}}",
            s.pid,
            start_time(s.pid).unwrap_or(0),
            json_escape(&s.name),
            s.rss_mb,
            s.procs
        ));
    }
    sys_json.push(']');

    // A fullscreen window on a monitor's active workspace covers it: the
    // card hides veils there unless that window is itself frozen.
    let mons_json: Vec<String> = mons
        .iter()
        .map(|m| {
            let fs = by_pid
                .values()
                .flatten()
                .find(|c| c.fullscreen && c.ws == m.ws && c.monitor == m.name)
                .map(|c| c.address.clone())
                .unwrap_or_default();
            format!(
                "{{\"id\":{},\"name\":\"{}\",\"active_ws\":{},\"special_ws\":{},\"special_name\":\"{}\",\"x\":{},\"y\":{},\"focused\":{},\"w\":{},\"h\":{},\"fullscreen\":{},\"fs_addr\":\"{}\"}}",
                m.id,
                json_escape(&m.name),
                m.ws,
                m.special_ws,
                json_escape(&m.special_name),
                m.x,
                m.y,
                m.focused,
                m.w,
                m.h,
                !fs.is_empty(),
                json_escape(&fs)
            )
        })
        .collect();

    let (total, avail, psi, psi_full, swap_total, swap_used) = mem_info();
    let file_cache = file_cache_mb();
    let (zswap_avail, zswap_on, zram_backed) = zswap_status();
    let comp = comp_stats();
    let comp_json = comp
        .as_ref()
        .map(|c| c.to_json().to_string())
        .unwrap_or_else(|| "null".to_string());
    let swap_disk_used = disk_swap_used_mb();
    let uma_gpu = uma_gpu_mb();
    let (avail_pct, eff_avail_pct, critical) = pressure_details(total, avail, psi, psi_full);
    let now_json = match now_from_history() {
        Some((c, m)) => format!("{{\"cpu\":{c:.1},\"mem\":{m:.1}}}"),
        None => "null".to_string(),
    };
    let prefs = read_prefs().to_string();

    // Suggestions: evidence-based, each with an optional one-click action.
    let mut sug: Vec<String> = Vec::new();
    for b in &background {
        // Fully-swapped sleeper: the idle-llama-server pattern. Tiny RSS,
        // big swap — closing it returns the swap immediately.
        if !b.frozen && b.swap_mb >= 200 && b.rss_mb <= 100 {
            let Some(st) = start_time(b.pid) else { continue };
            sug.push(
                json!({
                    "kind": "sleeper",
                    "name": cap_str(&b.name),
                    "swap_mb": b.swap_mb,
                    "text": format!(
                        "{} has {} MB asleep in swap; closing it frees that memory",
                        cap_str(&b.name),
                        b.swap_mb
                    ),
                    "action": "kill",
                    "pid": b.pid,
                    "start": st
                })
                .to_string(),
            );
        }
    }
    // Governor at work: say what is being held back, so slow builds are
    // explained instead of looking broken.
    let gov_raw = governor::status_json_cached();
    let gov: Value = json::from_str(&gov_raw).unwrap_or(Value::Null);
    if let Some(lim) = gov.get("limited").and_then(|v| v.as_array()) {
        if !lim.is_empty() {
            let names: Vec<String> = lim
                .iter()
                .take(3)
                .filter_map(|e| Some(format!("{} ≤{} MB", cap_str(e.get("name")?.as_str()?), e.get("high_mb")?.as_u64()?)))
                .collect();
            sug.push(
                json!({
                    "kind": "governor",
                    "count": lim.len(),
                    "names": names.join(", "),
                    "text": format!(
                        "Holding back {} background process(es) to keep the desktop smooth: {}",
                        lim.len(),
                        names.join(", ")
                    ),
                    "action": "none",
                    "pid": 0
                })
                .to_string(),
            );
        }
    }
    if avail_pct < 25.0 {
        sug.push(
            "{\"kind\":\"pressure\",\"text\":\"Memory pressure is high: pause the apps you are not using\",\"action\":\"none\",\"pid\":0}".to_string(),
        );
    }
    let sug_json = format!("\"suggestions\":[{}]", sug.join(","));
    let parked_json = park::cached_entries_json();
    let gov_json = if gov.is_null() { "null".to_string() } else { gov.to_string() };
    let swappiness = vm_swappiness();
    let default_max_ram = governor::MemProfile::for_total_mb(total).default_max_ram_pct;
    format!(
        "{{\"engine\":\"rust\",\"brief\":{brief},\"mem\":{{\"total_mb\":{total},\"avail_mb\":{avail},\"file_cache_mb\":{file_cache},\"effective_avail_pct\":{eff_avail_pct:.1},\"psi_some10\":{psi:.2},\"swap_total_mb\":{swap_total},\"swap_used_mb\":{swap_used},\"swap_disk_used_mb\":{swap_disk_used},\"uma_gpu_mb\":{uma_gpu},\"comp\":{comp_json},\"swappiness\":{swappiness}}},\"pressure\":{{\"avail_pct\":{avail_pct:.1},\"critical\":{critical},\"default_max_ram\":{default_max_ram}}},\"zswap\":{{\"available\":{zswap_avail},\"enabled\":{zswap_on},\"zram\":{zram_backed}}},\"governor\":{gov_json},\"now\":{now_json},\"prefs\":{prefs},\"monitors\":[{}],{out},{bg_json},{sys_json},{sug_json},\"parked\":{parked_json}}}",
        mons_json.join(",")
    )
}

/// All window clients whose pid belongs to the same app (scope mates).
fn app_windows(pid: u64) -> Vec<Win> {
    let mons = monitors();
    let members: Vec<u64> = match proc_cgroup(pid) {
        Some((cgpath, unit)) if scope_safe_to_freeze(&cgpath, &unit) => scope_all_procs(&cgpath).unwrap_or_default(),
        _ => vec![pid],
    };
    clients(&mons)
        .into_iter()
        .filter(|w| members.contains(&w.pid))
        .collect()
}

/// A command's process argument: `PID` or `PID:START`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Target {
    pid: u64,
    start: Option<u64>,
}

fn parse_target(arg: &str) -> Option<Target> {
    let (p, s) = match arg.split_once(':') {
        Some((p, s)) => (p, Some(s)),
        None => (arg, None),
    };
    if p.is_empty() || !p.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let pid: u64 = p.parse().ok().filter(|p| *p > 1 && *p <= i32::MAX as u64)?;
    let start = match s {
        Some(s) if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) => Some(s.parse().ok()?),
        Some(_) => return None,
        None => None,
    };
    Some(Target { pid, start })
}

/// The pid must still name the process the caller saw: pinned with a pidfd
/// first, then compared by start time. Returns the pin (keep it alive while
/// acting on the pid) and the verified start time; exits 3 (doing nothing)
/// when the process is gone or the pid was reused.
fn verify(t: Target) -> (sys::Pidfd, u64) {
    let pinned = sys::Pidfd::open(t.pid);
    let now = start_time(t.pid);
    match (pinned, now) {
        (Ok(fd), Some(now)) if t.start.is_none_or(|s| s == now) => (fd, now),
        _ => {
            eprintln!("task-manager: pid {} is gone or was reused; nothing done", t.pid);
            std::process::exit(3);
        }
    }
}

/// comm straight from /proc (no memo): identity re-checks.
fn fresh_comm(pid: u64) -> String {
    read_trim(&format!("/proc/{pid}/comm")).unwrap_or_default()
}

/// Never a freeze target, whatever the caller asks: init, foreign pids, the
/// compositor/shell/audio/terminals, Hyprland's dialogs, the session and
/// our own daemon. `cgpath` None (unreadable) fails closed.
fn protected_pure(pid: u64, owned: bool, comm: &str, cgpath: Option<&str>) -> bool {
    pid <= 1
        || !owned
        || EXCLUDE_COMMS.contains(&comm)
        || governor::PROTECT_COMMS.contains(&comm)
        || match cgpath {
            None => true,
            Some(cg) => {
                cg.contains("/session.slice/") || cg.ends_with("/init.scope") || cg.contains("omarchy-task-manager")
            }
        }
}

fn is_protected_pid(pid: u64) -> bool {
    protected_pure(pid, owned_by_us(pid), &fresh_comm(pid), proc_cgroup(pid).map(|(cg, _)| cg).as_deref())
        || is_shell_process(pid)
}

/// Refuse a protected target at the action boundary (exit 4, nothing done).
fn refuse_protected(pid: u64) {
    if is_protected_pid(pid) {
        eprintln!("task-manager: pid {pid} is protected; nothing done");
        std::process::exit(4);
    }
}

/// The kernel/IPC side of a freeze; faked in tests. Every step is separate
/// so `freeze_members` can roll one back when its record cannot be kept.
trait FreezeOps {
    /// Write cgroup.freeze. True only when the write took.
    fn set_frozen(&mut self, cg: &str, on: bool) -> bool;
    /// Record a frozen scope in frozen.json (under the held state lock),
    /// returning its pause generation (None on lock/read/capacity/write failure).
    fn mark_scope(&mut self, cg: &str) -> Option<u64>;
    /// Every process the scope's freeze covers (its whole subtree).
    fn members(&mut self, cg: &str) -> Vec<u64>;
    /// SIGSTOP one family member (pinned, re-verified): its start time.
    fn stop(&mut self, pid: u64, comm: &str) -> Option<u64>;
    /// SIGCONT a member stopped by `stop` (rollback).
    fn cont(&mut self, pid: u64, st: u64) -> bool;
    /// Record a stopped pid in frozen.json (under the held state lock),
    /// returning its pause generation (None on failure).
    fn mark_pid(&mut self, pid: u64, st: u64) -> Option<u64>;
    /// Drain a FROZEN scope to zram and hold it at the floor.
    fn drain_and_squeeze(&mut self, cg: &str, deadline: std::time::Instant);
}

struct LiveOps {
    /// Detached background drain in long-running `cmd_watch`; synchronous drain
    /// in one-shot `cmd_freeze` so manual Pause actually reclaims before `main()` exits.
    async_drain: bool,
    /// True only for memory-critical watchdog freezes (may use full swap).
    /// Manual/non-critical pauses drain strictly into ZRAM (never spill to SSD).
    emergency: bool,
}

impl FreezeOps for LiveOps {
    fn set_frozen(&mut self, cg: &str, on: bool) -> bool {
        cg_write(cg, "cgroup.freeze", if on { "1" } else { "0" })
    }
    fn mark_scope(&mut self, cg: &str) -> Option<u64> {
        marker_add_scope_gen(cg)
    }
    fn members(&mut self, cg: &str) -> Vec<u64> {
        scope_all_procs(cg).unwrap_or_default()
    }
    fn stop(&mut self, pid: u64, comm: &str) -> Option<u64> {
        let fd = sys::Pidfd::open(pid).ok()?;
        // Pinned: re-check identity and protection on that exact process.
        if fresh_comm(pid) != comm || is_protected_pid(pid) {
            return None;
        }
        let st = start_time(pid)?;
        fd.signal(sys::SIGSTOP).then_some(st)
    }
    fn cont(&mut self, pid: u64, st: u64) -> bool {
        signal(pid, Some(st), sys::SIGCONT)
    }
    fn mark_pid(&mut self, pid: u64, st: u64) -> Option<u64> {
        marker_add_pid_gen(pid, st)
    }
    fn drain_and_squeeze(&mut self, cg: &str, deadline: std::time::Instant) {
        // Drain ONLY anonymous pages (swappiness=max), and NEVER write a
        // synchronous `memory.high = 48 MiB` squeeze (at `vm.swappiness=1`,
        // `memory.high` strips `.text`/`.pak`/FUSE file pages and risks SIGBUS).
        let floor = governor::MemProfile::current().freeze_floor_bytes();
        let zram_only = !self.emergency;
        if self.async_drain {
            let cg_owned = cg.to_string();
            let _ = std::thread::Builder::new()
                .name("tm-drain".into())
                .spawn(move || {
                    let freed = drain_frozen(&cg_owned, floor, deadline, zram_only);
                    if freed > 0 {
                        eprintln!("freeze: drained {} MB anon from {}", freed >> 20, unit_of(&cg_owned));
                    }
                });
        } else {
            let freed = drain_frozen(cg, floor, deadline, zram_only);
            if freed > 0 {
                eprintln!("freeze: drained {} MB anon from {}", freed >> 20, unit_of(cg));
            }
        }
    }
}

/// Freeze an app family (cgroup freezer per scope, signals outside scopes).
///
/// Phase 1 runs under the state lock (no lock within LOCK_WAIT: nothing is
/// done at all): `prepare` (ANR suppression and the caller's
/// re-verification; None aborts) and then every freeze write with its
/// marker, so a calm watch can never observe a suppressed dialog without
/// the marker that justifies it. A freeze or stop whose frozen.json record
/// cannot be written is rolled back at once (thawed / SIGCONT): an
/// untracked frozen app is never left behind. Only scopes whose freeze
/// TOOK cover their members; the members of a scope that failed to freeze
/// fall back to SIGSTOP like scope-less ones. Phase 2 drains and squeezes
/// the scopes that are really frozen (squeeze_high re-checks under the
/// lock), nothing else.
fn freeze_members(
    ops: &mut impl FreezeOps,
    comm: &str,
    prepare: impl FnOnce() -> Option<(Vec<u64>, Vec<(String, String)>)>,
) -> Marker {
    let mut stopped = Marker::default();
    {
        let Some(_g) = state_lock() else {
            return stopped;
        };
        let Some((family, scopes)) = prepare() else {
            return stopped;
        };
        for (cg, _) in &scopes {
            if !ops.set_frozen(cg, true) {
                continue;
            }
            // Not recorded: thaw it back; could not thaw it either: at least
            // track it with a second attempt.
            let gen = ops.mark_scope(cg).or_else(|| (!ops.set_frozen(cg, false)).then(|| ops.mark_scope(cg)).flatten());
            if let Some(g) = gen {
                stopped.scopes.push(cg.clone());
                stopped.scope_gen.insert(cg.clone(), g);
            } else {
                eprintln!("task-manager: could not record the freeze of {}; thawed it back", unit_of(cg));
            }
        }
        let scoped: std::collections::BTreeSet<u64> =
            stopped.scopes.clone().iter().flat_map(|cg| ops.members(cg)).collect();
        for p in &family {
            if scoped.contains(p) {
                continue;
            }
            let Some(st) = ops.stop(*p, comm) else { continue };
            let gen = ops.mark_pid(*p, st).or_else(|| (!ops.cont(*p, st)).then(|| ops.mark_pid(*p, st)).flatten());
            if let Some(g) = gen {
                stopped.pids.push((*p, st));
                stopped.pid_gen.insert(*p, g);
            } else {
                eprintln!("task-manager: could not record the stop of pid {p}; resumed it");
            }
        }
    }
    let deadline = std::time::Instant::now() + FREEZE_DRAIN_DEADLINE;
    for cg in &stopped.scopes {
        ops.drain_and_squeeze(cg, deadline);
    }
    stopped
}

/// Bounded drain loop for a frozen leaf: up to FREEZE_DRAIN_CHUNKS reclaim
/// chunks while it holds more than `floor`, stopping at `deadline`, when
/// a chunk frees nothing, or (for non-emergency `zram_only` pauses) when fast
/// zram has < 128 MiB free so manual pauses never spill cold pages to SSD.
fn drain_frozen(cgpath: &str, floor: u64, deadline: std::time::Instant, zram_only: bool) -> u64 {
    let mut total = 0;
    for _ in 0..FREEZE_DRAIN_CHUNKS {
        if !scope_frozen(cgpath) {
            break;
        }
        let cur = mem_current(cgpath);
        if cur <= floor || std::time::Instant::now() >= deadline {
            break;
        }
        let mut chunk = (cur - floor).min(FREEZE_DRAIN_CHUNK);
        if zram_only {
            let zfree = zram_free_mb();
            if zfree <= 128 {
                break;
            }
            // Cap each chunk to free zram above the 128 MiB reserve so a 256 MiB
            // reclaim cannot overflow zram into disk swap.
            chunk = chunk.min((zfree - 128) << 20);
            if chunk == 0 {
                break;
            }
        }
        let res = cg_reclaim(cgpath, chunk, SWAPPINESS_ANON_ONLY);
        let moved = res.swapped.max(res.freed);
        total += moved;
        if moved == 0 {
            break;
        }
    }
    total
}

/// Nothing frozen by us any more (scopes or stopped pids), after dropping
/// marker entries the kernel contradicts. False when frozen.json cannot be
/// read (only a confirmed missing/empty file means nothing is frozen).
fn nothing_frozen() -> bool {
    reconcile_markers();
    matches!(marker_load(), Some(m) if m.scopes.is_empty() && m.pids.is_empty())
}

/// A scope the kernel reports thawed: gone, or freeze=0 with no
/// `frozen 1` left in cgroup.events.
fn scope_is_thawed(cg: &str) -> bool {
    if cg_exists(cg) == Some(false) {
        return true;
    }
    let freeze = read_trim(&format!("{CGROOT}{cg}/cgroup.freeze"));
    let events = read_trim(&format!("{CGROOT}{cg}/cgroup.events"));
    matches!((freeze.as_deref(), events), (Some("0"), Some(ev)) if !ev.lines().any(|l| l.trim() == "frozen 1"))
        || cg_exists(cg) == Some(false)
}

/// One scope: restore memory.high and any governor-owned pre-thaw knobs
/// (`cpu.idle`, `cpu.uclamp.max`, `timerslack_ns`) BEFORE freeze=0 so the
/// very first wakeup never stalls 100 ms on NO_HZ CPUs or decompresses ZRAM
/// on E-cores — with zero unowned kernel writes.
fn thaw_scope_confirmed(cg: &str, m: &Marker) -> bool {
    if cg_exists(cg) == Some(false) {
        return true;
    }
    // The user's own memory.high back BEFORE resuming.
    let high_ok = restore_scope_high(cg, m);
    governor::restore_scope_pre_thaw(cg);
    cg_write(cg, "cgroup.freeze", "0");
    let thawed = (0..10).any(|i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        scope_is_thawed(cg)
    });
    high_ok && thawed
}

/// Thaw an app family. Under the state lock (none: nothing done): every
/// scope of the family (and every marked scope holding a member) gets its
/// memory.high back and is thawed; every marked pid of the family gets
/// SIGCONT; frozen.json is re-read and loses only the entries confirmed
/// thawed or gone. Unmarked stopped stragglers are resumed too.
fn thaw_family(pid: u64) -> bool {
    let c = fresh_comm(pid);
    let family = comm_family(pid);
    let Some(_g) = state_lock() else {
        return false;
    };
    let Some(m) = marker_load() else {
        return false;
    };
    let mut cgs: Vec<String> = family_scopes(&family).into_iter().map(|(cg, _)| cg).collect();
    for p in &family {
        if let Some((cg, _)) = proc_cgroup(*p) {
            if let Some(owner) = m.scopes.iter().find(|s| cg == **s || cg.starts_with(&format!("{s}/"))) {
                if !cgs.contains(owner) {
                    cgs.push(owner.clone());
                }
            }
        }
    }
    let done_scopes: Vec<String> = cgs.iter().filter(|cg| thaw_scope_confirmed(cg, &m)).cloned().collect();
    let done_pids: Vec<(u64, u64)> = m
        .pids
        .iter()
        .filter(|(p, _)| family.contains(p))
        .filter(|(p, st)| cont_pid_confirmed(*p, *st))
        .copied()
        .collect();
    for p in &family {
        // CONT is a no-op for running processes; stopped stragglers (or a
        // scope-less family) resume.
        if !m.pids.iter().any(|(q, _)| q == p) && (cgs.is_empty() || pid_stopped(*p)) {
            signal_member(*p, &c, sys::SIGCONT);
        }
    }
    let ok = done_scopes.len() == cgs.len() && done_pids.len() == m.pids.iter().filter(|(p, _)| family.contains(p)).count();
    marker_update(|mm| {
        mm.scopes.retain(|cg| !done_scopes.contains(cg));
        mm.pids.retain(|x| !done_pids.contains(x));
    })
    .is_some()
        && ok
}

pub(crate) fn is_freeze_excluded(comm: &str) -> bool {
    EXCLUDE_COMMS.contains(&comm) || governor::PROTECT_COMMS.contains(&comm)
}

pub(crate) fn proc_uid(pid: u64) -> Option<u32> {
    let status = read_capped(&format!("/proc/{pid}/status"), CAP_STATUS)?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

pub(crate) fn freeze_exact_scope(
    pid: u64,
    st: u64,
    comm: &str,
    scope_cg: Option<&str>,
    scope_pids: &[u64],
) -> bool {
    let scopes: Vec<(String, String)> = scope_cg
        .map(|cg| {
            let name = cg.rsplit('/').next().unwrap_or(cg).to_string();
            vec![(cg.to_string(), name)]
        })
        .unwrap_or_default();
    let got = freeze_members(&mut LiveOps { async_drain: true, emergency: false }, comm, || {
        let _ = anr::suppress_once();
        if start_time(pid) != Some(st) || is_protected_pid(pid) {
            return None;
        }
        let fam = if scopes.is_empty() {
            scope_pids.to_vec()
        } else {
            Vec::new()
        };
        Some((fam, scopes.clone()))
    });
    let ok = !got.scopes.is_empty() || !got.pids.is_empty();
    if !ok {
        anr::restore_if_unwatched();
    }
    ok
}

pub(crate) fn thaw_specific_scope(cg: &str) -> bool {
    let Some(_g) = state_lock() else {
        return false;
    };
    let Some(m) = marker_load() else {
        return false;
    };
    let ok = thaw_scope_confirmed(cg, &m);
    if ok {
        let _ = marker_update(|mm| {
            mm.scopes.retain(|s| s != cg);
        });
        anr::restore_if_unwatched();
    }
    ok
}

pub(crate) fn thaw_exact_pids(pid: u64, start: u64) -> bool {
    let Some(_g) = state_lock() else {
        return false;
    };
    let ok = cont_pid_confirmed(pid, start);
    if ok {
        let _ = marker_update(|mm| {
            mm.pids.retain(|&(p, s)| !(p == pid && s == start));
        });
        anr::restore_if_unwatched();
    }
    ok
}

pub(crate) fn drain_scope_zram_only(cg: &str) -> u64 {
    let (total, _, _, _, _, _) = mem_info();
    let floor = governor::MemProfile::for_total_mb(total).freeze_floor_mb << 20;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    drain_frozen(cg, floor, deadline, true)
}

fn cmd_freeze(t: Target) {
    let (_pin, st) = verify(t);
    refuse_protected(t.pid);
    let c0 = fresh_comm(t.pid);
    let mut changed = false;
    let got = freeze_members(&mut LiveOps { async_drain: false, emergency: false }, &c0, || {
        // The ANR dialog goes off BEFORE the app stops answering pings.
        if !anr::suppress_once() {
            eprintln!("task-manager: could not switch the ANR dialog off; freezing anyway");
        }
        // The IPC above took time: the pinned pid must still be the same
        // (unprotected) process before its family is resolved or signalled.
        if start_time(t.pid) != Some(st) || fresh_comm(t.pid) != c0 || is_protected_pid(t.pid) {
            eprintln!("task-manager: pid {} changed while preparing; nothing done", t.pid);
            changed = true;
            return None;
        }
        let family_raw = comm_family(t.pid);
        let scopes = family_scopes(&family_raw);
        let family = filter_family_for_scopes(family_raw, &scopes);
        Some((family, scopes))
    });
    if got.scopes.is_empty() && got.pids.is_empty() {
        // Aborted (lock, identity, rollback): never leave the ANR dialog off
        // when no watchdog will put it back.
        anr::restore_if_unwatched();
        std::process::exit(if changed { 3 } else { 1 });
    }
}

fn cmd_thaw(t: Target) {
    let _ = verify(t);
    let ok = thaw_family(t.pid);
    anr::restore_if_unwatched();
    if !ok {
        eprintln!("task-manager: pid {} did not confirm thawed; kept recorded", t.pid);
        std::process::exit(1);
    }
}

fn cmd_focus(t: Target) {
    let _ = verify(t);
    if let Some(w) = app_windows(t.pid).first() {
        if hypr::valid_address(&w.address) {
            hypr::dispatch(&format!(r#"hl.dsp.focus({{ window = "address:{}" }})"#, w.address));
        }
    }
}

fn cmd_kill(t: Target) {
    let _ = verify(t);
    let c = comm(t.pid);
    // Pin every member BEFORE anything changes: the TERM/KILL below then go
    // to these exact processes, whatever pids the kernel hands out meanwhile.
    let pinned: Vec<sys::Pidfd> = comm_family(t.pid)
        .into_iter()
        .filter_map(|p| {
            let fd = sys::Pidfd::open(p).ok()?;
            (comm(p) == c && owned_by_us(p)).then_some(fd)
        })
        .collect();
    // A frozen process cannot handle SIGTERM until resumed.
    thaw_family(t.pid);
    for fd in &pinned {
        fd.signal(sys::SIGTERM);
    }
    kill_survivors(&pinned);
    anr::restore_if_unwatched();
}

/// starttime (field 22) from the text of /proc/PID/stat; None for zombies.
fn parse_starttime(stat: &str) -> Option<u64> {
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    if matches!(f.first(), Some(&"Z") | Some(&"X")) {
        return None; // dead, waiting to be reaped
    }
    f.get(19)?.parse().ok()
}

/// Start time (clock ticks since boot) from /proc/PID/stat: tells a pid
/// that is still ours from one the kernel reused after we signalled it.
fn start_time(pid: u64) -> Option<u64> {
    parse_starttime(&read_capped(&format!("/proc/{pid}/stat"), CAP_STATUS)?)
}

/// A hung app ignores SIGTERM (its handler runs on the stuck main loop):
/// give it a grace period to exit cleanly, then SIGKILL whatever is left,
/// through the same pidfds.
fn kill_survivors(pinned: &[sys::Pidfd]) {
    const GRACE: std::time::Duration = std::time::Duration::from_millis(2500);
    let deadline = std::time::Instant::now() + GRACE;
    while pinned.iter().any(|fd| !fd.exited(0)) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    for fd in pinned.iter().filter(|fd| !fd.exited(0)) {
        fd.signal(sys::SIGKILL);
    }
}

// ---------- single-thread (subprocess) control ----------
// Browser tabs live in renderer pids INSIDE the app's scope, so the scope
// freezer cannot touch one process alone: freeze the scope and the whole
// browser pauses. Single-pid control therefore always uses signals + marker
// files, exactly like the no-scope fallback, and never touches memory.high.

/// Pause ONE subprocess (e.g. a hung browser tab/renderer).
fn cmd_freeze_pid(t: Target) {
    let (pin, st) = verify(t);
    refuse_protected(t.pid);
    if pid_stopped(t.pid) {
        return;
    }
    let c0 = fresh_comm(t.pid);
    // Suppression, re-verification, stop and marker in one locked step; a
    // stop whose marker cannot be written is resumed at once.
    let code = match state_lock() {
        None => 1,
        Some(_g) => {
            if !anr::suppress_once() {
                eprintln!("task-manager: could not switch the ANR dialog off; pausing anyway");
            }
            if start_time(t.pid) != Some(st) || fresh_comm(t.pid) != c0 || is_protected_pid(t.pid) {
                eprintln!("task-manager: pid {} changed while preparing; nothing done", t.pid);
                3
            } else if !pin.signal(sys::SIGSTOP) {
                1
            } else if marker_add_pid(t.pid, st) {
                0
            } else {
                pin.signal(sys::SIGCONT);
                eprintln!("task-manager: could not record the pause of pid {}; resumed it", t.pid);
                1
            }
        }
    };
    if code != 0 {
        anr::restore_if_unwatched();
        std::process::exit(code);
    }
}

/// Resume ONE subprocess paused with freeze-pid (or by anyone: CONT is a
/// no-op for a running process). Its marker goes only once it is confirmed
/// running (or gone).
fn cmd_thaw_pid(t: Target) {
    let (_pin, st) = verify(t);
    let ok = match state_lock() {
        None => false,
        Some(_g) => cont_pid_confirmed(t.pid, st) && marker_remove(t.pid),
    };
    anr::restore_if_unwatched();
    if !ok {
        std::process::exit(1);
    }
}

/// Close ONE subprocess: CONT first (a stopped process cannot die cleanly),
/// then SIGTERM (SIGKILL after a grace period). Killing a renderer shows the
/// browser's per-tab crash page, which is what the user wants for a hung tab.
fn cmd_kill_pid(t: Target) {
    let (fd, st) = verify(t);
    if start_time(t.pid) != Some(st) {
        return;
    }
    fd.signal(sys::SIGCONT);
    fd.signal(sys::SIGTERM);
    kill_survivors(&[fd]);
    // Gone (or confirmed running) entries leave frozen.json.
    reconcile_markers();
    anr::restore_if_unwatched();
}

// ---------- live history (written by `watch`, read by state/history) ----------
const HISTORY: &str = "history.json";
const PSS_CACHE: &str = "pss_cache.json";
const PREFS: &str = "prefs.json";
const EMPTY_HISTORY: &str = "{\"ts\":[],\"cpu\":[],\"mem\":[],\"gpu\":null,\"cores\":[],\"apps\":{}}";

/// Writable UI prefs: (key, kind). Kinds: bool, mode, sort, px, ram, cpu.
const PREF_KEYS: &[(&str, &str)] = &[
    ("barStats", "bool"),
    ("showGraphs", "bool"),
    ("graphDetail", "bool"),
    ("sparklines", "bool"),
    ("veils", "bool"),
    ("watchdog", "bool"),
    // Open the full card on a memory emergency (off: a 2x EGL window is the
    // last thing an OOM collapse needs).
    ("autoOpenOnPressure", "bool"),
    ("barMode", "mode"),
    ("cardW", "px"),
    ("cardH", "px"),
    ("sortBy", "sort"),
    ("watchMaxRam", "ram"),
    ("watchMaxCpu", "cpu"),
    ("engine", "engine"),
    ("governorProfile", "gov_profile"),
    ("govReclaim", "bool"),
    ("govAppNap", "bool"),
    // Performance Lab (v0.6): rootless runtime knobs, restored on toggle-off,
    // on focus and on exit. Defaults live in governor::LabPrefs.
    ("govIoQos", "bool"),
    ("govTimerslack", "bool"),
    ("govFrameGuard", "bool"),
    ("govFocusBoost", "bool"),
    ("govSessionBoost", "session_boost"),
    ("disableOptimizations", "bool"),
    ("smoothGraphs", "bool"),
    ("graphStyle", "graph_style"),
    ("anrMode", "anr_mode"),
    ("parkRelaunchMode", "park_relaunch"),
    ("monitorSurface", "surface"),
    ("monitorLabels", "bool"),
    ("checkUpdates", "bool"),
    ("memRules", "rules_map"),
];

pub fn valid_rule_comm(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 15
        && !governor::GENERIC_COMMS.contains(&s)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

pub fn validate_mem_rules(v: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(obj) = v.as_object() else {
        return out;
    };
    for (k, val) in obj.iter().take(32) {
        if !valid_rule_comm(k) {
            continue;
        }
        if let Some(mode) = val.as_str().filter(|m| matches!(*m, "pin" | "eager")) {
            out.insert(k.clone(), mode.to_string());
        }
    }
    out
}

pub fn mem_rules() -> BTreeMap<String, String> {
    let prefs = read_prefs();
    prefs.get("memRules").map(validate_mem_rules).unwrap_or_default()
}

/// Validate one pref value; Some(json value) when acceptable.
fn pref_value(kind: &str, value: &str) -> Option<Value> {
    match kind {
        "bool" => match value {
            "1" | "true" => Some(json!(true)),
            "0" | "false" => Some(json!(false)),
            _ => None,
        },
        // Tri-state pill display: off / numbers / numbers+graph.
        "mode" => ["off", "numbers", "graph"].contains(&value).then(|| json!(value)),
        "sort" => ["ram", "cpu", "name"].contains(&value).then(|| json!(value)),
        // Which engine the card runs: auto (Rust when built) or light (Python).
        "engine" => ["auto", "light"].contains(&value).then(|| json!(value)),
        // Memory governor profile: auto (RAM-adaptive) / proactive / conservative / off.
        "gov_profile" => ["auto", "proactive", "conservative", "off"].contains(&value).then(|| json!(value)),
        // Compositor session.slice P-core boost: auto (off on <=2 P-cores) / on / off.
        "session_boost" => ["auto", "on", "off"].contains(&value).then(|| json!(value)),
        // ANR guard mode: auto (tolerant on <=16 GB + suppress on freeze/pressure) / freeze / off.
        "anr_mode" => ["auto", "freeze", "off"].contains(&value).then(|| json!(value)),
        "park_relaunch" => ["restore", "ask"].contains(&value).then(|| json!(value)),
        // Visual monitor window surface: glass / solid / clear.
        "surface" => ["glass", "solid", "clear"].contains(&value).then(|| json!(value)),
        // Graph frame/background style: clean / border / fill / both.
        "graph_style" => ["clean", "border", "fill", "both"].contains(&value).then(|| json!(value)),
        // Persisted card geometry (px, sanity-clamped), kept as a string.
        "px" => value
            .parse::<u32>()
            .ok()
            .filter(|n| (300..=3000).contains(n))
            .map(|n| json!(n.to_string())),
        // Watchdog thresholds (%): RAM used 50..=99; CPU 0 (off) or 50..=99.
        "ram" => value.parse::<u32>().ok().filter(|n| (50..=99).contains(n)).map(|n| json!(n)),
        "cpu" => value
            .parse::<u32>()
            .ok()
            .filter(|n| *n == 0 || (50..=99).contains(n))
            .map(|n| json!(n)),
        _ => None,
    }
}

/// Prefs as stored, keeping only known keys with values of the right shape
/// (the file is re-validated on every read, never echoed raw).
/// Uses a 500 ms memo TTL so `watch` ticks avoid re-opening the state directory
/// ~20 times per tick.
fn read_prefs() -> Value {
    read_prefs_impl(false)
}

fn read_prefs_fresh() -> Value {
    read_prefs_impl(true)
}

fn with_prefs<T>(f: impl FnOnce(&Value) -> T) -> T {
    let rc = read_prefs_rc(false);
    f(&rc)
}

fn read_prefs_impl(force: bool) -> Value {
    (*read_prefs_rc(force)).clone()
}

fn read_prefs_rc(force: bool) -> std::rc::Rc<Value> {
    thread_local! {
        static PREFS_MEMO: std::cell::RefCell<
            Option<(std::time::Instant, Option<(u64, i64, i64, u64)>, std::rc::Rc<Value>)>,
        > = const { std::cell::RefCell::new(None) };
    }
    if !force {
        let ttl_hit = PREFS_MEMO.with(|c| {
            c.borrow()
                .as_ref()
                .filter(|(at, _, _)| at.elapsed() < std::time::Duration::from_millis(500))
                .map(|(_, _, v)| std::rc::Rc::clone(v))
        });
        if let Some(v) = ttl_hit {
            return v;
        }
    }
    let dir = state_dir();
    let meta_key = dir.as_ref().and_then(|d| d.meta_key(PREFS));
    let now = std::time::Instant::now();
    let hit = PREFS_MEMO.with(|c| {
        let mut c = c.borrow_mut();
        if let Some((at, k, v)) = c.as_mut() {
            if *k == meta_key {
                *at = now;
                return Some(std::rc::Rc::clone(v));
            }
        }
        None
    });
    if let Some(v) = hit {
        return v;
    }
    let raw = dir.and_then(|d| d.read_string(PREFS)).unwrap_or_default();
    let v = json::from_str(&raw).unwrap_or(Value::Null);
    let mut out = json!({});
    for (k, kind) in PREF_KEYS {
        let Some(x) = v.get(k) else { continue };
        if *kind == "rules_map" {
            let clean = validate_mem_rules(x);
            if !clean.is_empty() {
                let mut m = json::Map::new();
                for (rk, rv) in clean {
                    m.insert(rk, Value::String(rv));
                }
                out[*k] = Value::Object(m);
            }
            continue;
        }
        let ok = match (*kind, x) {
            ("bool", Value::Bool(_)) => true,
            (
                "mode" | "sort" | "px" | "engine" | "gov_profile" | "session_boost" | "anr_mode" | "park_relaunch" | "surface" | "graph_style",
                Value::String(s),
            ) => pref_value(kind, s).is_some(),
            ("ram" | "cpu", n) => n.as_u64().is_some_and(|n| pref_value(kind, &n.to_string()).is_some()),
            _ => false,
        };
        if ok {
            out[*k] = x.clone();
        }
    }
    let rc = std::rc::Rc::new(out);
    PREFS_MEMO.with(|c| *c.borrow_mut() = Some((now, meta_key, std::rc::Rc::clone(&rc))));
    rc
}

/// utime+stime jiffies for a pid (robust against spaces/parens in comm).
fn proc_jiffies(pid: u64) -> u64 {
    let Some(text) = read_capped(&format!("/proc/{pid}/stat"), CAP_STATUS) else {
        return 0;
    };
    let Some(rp) = text.rfind(')') else {
        return 0;
    };
    let f: Vec<&str> = text.get(rp + 1..).unwrap_or("").split_whitespace().collect();
    let u: u64 = f.get(11).and_then(|s| s.parse().ok()).unwrap_or(0);
    let s: u64 = f.get(12).and_then(|s| s.parse().ok()).unwrap_or(0);
    u + s
}

/// (busy, total, per-core (busy,total)) from /proc/stat.
fn cpu_times() -> (u64, u64, Vec<(u64, u64)>) {
    let Some(text) = read_trim("/proc/stat") else {
        return (0, 0, Vec::new());
    };
    let mut total = (0u64, 0u64);
    let mut cores = Vec::new();
    for line in text.lines() {
        let is_total = line.starts_with("cpu ");
        let is_core =
            line.len() > 4 && line.starts_with("cpu") && line.as_bytes()[3].is_ascii_digit();
        if !is_total && !is_core {
            continue;
        }
        let v: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|s| s.parse().ok())
            .collect();
        if v.len() < 5 {
            continue;
        }
        let busy = v[0] + v[1] + v[2] + v[5] + v[6] + v.get(7).copied().unwrap_or(0);
        let all = busy + v[3] + v[4];
        if is_total {
            total = (busy, all);
        } else {
            cores.push((busy, all));
        }
    }
    (total.0, total.1, cores)
}

const HIST_LEN: usize = 120; // 2s cadence -> 4 minutes

struct Hist {
    ts: Vec<u64>,
    cpu: Vec<f32>,
    mem: Vec<f32>,
    cores: Vec<Vec<f32>>,
    apps: BTreeMap<String, (Vec<f32>, Vec<f32>)>, // key -> (rss_mb, cpu_pct)
    last_seen: BTreeMap<String, usize>,
    tick: usize,
}

impl Hist {
    fn new() -> Self {
        Self {
            ts: Vec::new(),
            cpu: Vec::new(),
            mem: Vec::new(),
            cores: Vec::new(),
            apps: BTreeMap::new(),
            last_seen: BTreeMap::new(),
            tick: 0,
        }
    }

    fn push(&mut self, cpu: f32, mem: f32, cores: Vec<f32>, apps: Vec<(String, f32, f32)>) {
        self.tick += 1;
        self.ts.push(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        );
        self.cpu.push(cpu);
        self.mem.push(mem);
        self.cores.push(cores);
        for (k, rss, c) in apps {
            let e = self.apps.entry(k.clone()).or_insert_with(|| {
                let pad = self.ts.len().saturating_sub(1);
                (vec![0.0; pad], vec![0.0; pad])
            });
            e.0.push(rss);
            e.1.push(c);
            self.last_seen.insert(k, self.tick);
        }
        // keep every app series aligned with ts
        for e in self.apps.values_mut() {
            while (e.0.len() as usize) < self.ts.len() {
                e.0.push(*e.0.last().unwrap_or(&0.0));
                e.1.push(0.0);
            }
        }
        // prune apps gone for 30+ samples
        let cur = self.tick;
        let seen = &self.last_seen;
        self.apps
            .retain(|k, _| cur - seen.get(k).copied().unwrap_or(0) < 30);
        // cap length
        if self.ts.len() > HIST_LEN {
            let drop = self.ts.len() - HIST_LEN;
            self.ts.drain(0..drop);
            self.cpu.drain(0..drop);
            self.mem.drain(0..drop);
            self.cores.drain(0..drop);
            for e in self.apps.values_mut() {
                e.0.drain(0..drop.min(e.0.len()));
                e.1.drain(0..drop.min(e.1.len()));
            }
        }
    }

    fn to_json(&self) -> String {
        use std::fmt::Write as _;
        fn push_f32s(out: &mut String, v: &[f32]) {
            for (i, &x) in v.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{x:.1}");
            }
        }
        let mut out = String::with_capacity(4096 + self.apps.len() * 512);
        out.push_str("{\"ts\":[");
        for (i, &t) in self.ts.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{t}");
        }
        out.push_str("],\"cpu\":[");
        push_f32s(&mut out, &self.cpu);
        out.push_str("],\"mem\":[");
        push_f32s(&mut out, &self.mem);
        out.push_str("],\"gpu\":null,\"cores\":[");
        for (i, c) in self.cores.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('[');
            push_f32s(&mut out, c);
            out.push(']');
        }
        out.push_str("],\"apps\":{");
        for (i, (k, (rss, cpu))) in self.apps.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('"');
            out.push_str(&json_escape(k));
            out.push_str("\":{\"rss\":[");
            push_f32s(&mut out, rss);
            out.push_str("],\"cpu\":[");
            push_f32s(&mut out, cpu);
            out.push_str("]}");
        }
        out.push_str("}}");
        out
    }
}

/// In-process latest `(cpu, mem, ts_s)` updated by `sample_history` so
/// `build_state_json` inside `watch --stream` never re-reads/parses `history.json`.
static LAST_NOW: std::sync::Mutex<Option<(f32, f32, u64)>> = std::sync::Mutex::new(None);

fn record_last_now(cpu: f32, mem: f32) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut g) = LAST_NOW.lock() {
        *g = Some((cpu, mem, ts));
    }
}

/// Latest instantaneous values from the history tail (RAM first, file fallback for CLI).
fn now_from_history() -> Option<(f32, f32)> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    if let Ok(g) = LAST_NOW.lock() {
        if let Some((c, m, ts)) = *g {
            if now.saturating_sub(ts) <= 15 {
                return Some((c, m));
            }
        }
    }
    let text = runtime()?.read_string(HISTORY)?;
    let v = json::from_str(&text).ok()?;
    let cpu = v.get("cpu")?.as_array()?.last()?.as_f64()? as f32;
    let mem = v.get("mem")?.as_array()?.last()?.as_f64()? as f32;
    let ts = v.get("ts")?.as_array()?.last()?.as_u64()?;
    if now.saturating_sub(ts) > 15 {
        return None; // daemon dead or stale
    }
    Some((cpu, mem))
}

/// Per-process rows for the tree view: the WHOLE family (same comm), so
/// background scope-mates appear inside the app's tree.
fn cmd_procs(t: Target) {
    let _ = verify(t);
    let pid = t.pid;
    let members = comm_family(pid);
    let drm_by_pid = drm_per_pid_kb(&members);
    // Hierarchy beats raw size: the browser main process first, then
    // renderers by PSS+GPU (the actual tab cost), then service roles, with
    // zygote/crashpad anchors last. Processes with no role (every non-Chromium
    // app) share rank 1 and stay purely memory-ordered, as before.
    let mut rows: Vec<(u64, String, u64, u64, String, String)> = members
        .iter()
        .map(|p| {
            let state = read_capped(&format!("/proc/{p}/stat"), CAP_STATUS)
                .and_then(|t| t.rfind(')').and_then(|rp| t.get(rp + 1..).map(str::to_string)))
                .and_then(|rest| rest.split_whitespace().next().and_then(|s| s.chars().next()))
                .filter(|c| c.is_ascii_alphabetic())
                .map(|c| c.to_string())
                .unwrap_or_else(|| "?".into());
            let pid_drm_kb = drm_by_pid.get(p).copied().unwrap_or(0);
            let mem_kb = family_mem_kb(&[*p], pid_drm_kb);
            (
                *p,
                comm(*p),
                mem_kb / 1024,
                pid_drm_kb / 1024,
                state,
                if *p == pid {
                    "browser".to_string()
                } else {
                    proc_role(*p)
                },
            )
        })
        .collect();
    fn role_rank(r: &str) -> u8 {
        match r {
            "browser" => 0,
            "renderer" => 1,
            "gpu" => 2,
            "network" => 3,
            "audio" => 4,
            "utility" | "storage" => 5,
            "zygote" => 6,
            "crashpad" => 7,
            _ => 1, // unknown roles sort with renderers, sized
        }
    }
    rows.sort_by(|a, b| role_rank(&a.5).cmp(&role_rank(&b.5)).then((b.2 + b.3).cmp(&(a.2 + a.3))));
    rows.truncate(40);
    let json: Vec<String> = rows
        .iter()
        .map(|(p, c, r, g, s, role)| {
            format!(
                "{{\"pid\":{p},\"start\":{},\"comm\":\"{}\",\"role\":\"{}\",\"rss_mb\":{r},\"gpu_mb\":{g},\"state\":\"{s}\"}}",
                start_time(*p).unwrap_or(0),
                json_escape(c),
                json_escape(role)
            )
        })
        .collect();
    println!("[{}]", json.join(","));
}

/// Read `/proc/PID/cmdline` as a clean single-line string (NUL -> space,
/// control characters stripped, length-capped).
fn read_cmdline_clean(pid: u64, cap: usize) -> String {
    let Some(bytes) = safefs::read_kernel(&format!("/proc/{pid}/cmdline"), CAP_CMDLINE.min(4096)) else {
        return String::new();
    };
    let mut out = String::with_capacity(bytes.len().min(cap));
    let mut prev_sp = true;
    for b in bytes {
        let ch = if b == 0 || b == b'\n' || b == b'\r' || b == b'\t' {
            ' '
        } else if b >= 0x20 && b != 0x7f {
            b as char
        } else {
            continue;
        };
        if ch == ' ' {
            if prev_sp {
                continue;
            }
            prev_sp = true;
        } else {
            prev_sp = false;
        }
        out.push(ch);
        if out.len() >= cap {
            break;
        }
    }
    out.trim_end().to_string()
}

/// Parse detailed `/proc/PID/stat` fields:
/// `(state, ppid, minflt, majflt, utime, stime, nice, threads, starttime)`.
fn parse_proc_stat_detail(text: &str) -> Option<(String, u64, u64, u64, u64, u64, i64, u64, u64)> {
    let rp = text.rfind(')')?;
    let rest = text.get(rp + 2..)?;
    let mut it = rest.split_whitespace();
    let state = it
        .next()
        .and_then(|s| s.chars().next())
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".into());
    let f: Vec<&str> = it.collect();
    // After state (field 3): f[0]=ppid(4), f[6]=minflt(10), f[8]=majflt(12),
    // f[10]=utime(14), f[11]=stime(15), f[15]=nice(19), f[16]=num_threads(20), f[18]=starttime(22).
    if f.len() < 19 {
        return None;
    }
    let u = |i: usize| f[i].parse::<u64>().unwrap_or(0);
    let nice = f[15].parse::<i64>().unwrap_or(0);
    Some((state, u(0), u(6), u(8), u(10), u(11), nice, u(16), u(18)))
}

/// Parse `/proc/PID/smaps_rollup` detailed memory breakdown (kB):
/// `(pss, uss, shared, swap_pss)`.
fn parse_smaps_rollup_detail(text: &str) -> Option<(u64, u64, u64, u64)> {
    let mut pss = None;
    let mut priv_c = 0u64;
    let mut priv_d = 0u64;
    let mut sh_c = 0u64;
    let mut sh_d = 0u64;
    let mut swap_pss = 0u64;
    for l in text.lines() {
        let num = |prefix: &str| -> Option<u64> {
            l.strip_prefix(prefix)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        };
        if let Some(v) = num("Pss:") {
            pss = Some(v);
        } else if let Some(v) = num("Private_Clean:") {
            priv_c = v;
        } else if let Some(v) = num("Private_Dirty:") {
            priv_d = v;
        } else if let Some(v) = num("Shared_Clean:") {
            sh_c = v;
        } else if let Some(v) = num("Shared_Dirty:") {
            sh_d = v;
        } else if let Some(v) = num("SwapPss:") {
            swap_pss = v;
        }
    }
    pss.map(|p| (p, priv_c.saturating_add(priv_d), sh_c.saturating_add(sh_d), swap_pss))
}

/// Parse detailed `/proc/PID/status` fields:
/// `(rss_kb, swap_kb, anon_kb, file_kb, shmem_kb, vol_ctxt, nonvol_ctxt)`.
fn parse_status_detail(text: &str) -> (u64, u64, u64, u64, u64, u64, u64) {
    let field = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (
        field("VmRSS:"),
        field("VmSwap:"),
        field("RssAnon:"),
        field("RssFile:"),
        field("RssShmem:"),
        field("voluntary_ctxt_switches:"),
        field("nonvoluntary_ctxt_switches:"),
    )
}

/// Parse `/proc/PID/io`: `(rchar, wchar, syscr, syscw, read_bytes, write_bytes)`.
fn read_proc_io_detail(pid: u64) -> Option<(u64, u64, u64, u64, u64, u64)> {
    let text = read_capped(&format!("/proc/{pid}/io"), CAP_STATUS)?;
    let field = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    Some((
        field("rchar:"),
        field("wchar:"),
        field("syscr:"),
        field("syscw:"),
        field("read_bytes:"),
        field("write_bytes:"),
    ))
}

fn proc_fd_count(pid: u64) -> Option<u64> {
    let rd = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    Some(rd.take(8192).count() as u64)
}

fn is_dedicated_unit(unit: &str) -> bool {
    (unit.ends_with(".service") || unit.ends_with(".scope"))
        && !unit.starts_with("session-")
        && !unit.starts_with("user@")
        && unit != "init.scope"
}

fn is_protected_comm(name: &str) -> bool {
    EXCLUDE_COMMS.contains(&name) || governor::PROTECT_COMMS.contains(&name)
}

fn parse_search_terms(raw: &str) -> Vec<String> {
    raw.chars()
        .take(256)
        .collect::<String>()
        .split('+')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .take(8)
        .collect()
}

/// PIDs of our own process plus any immediate wrapper ancestors (`sh`, `timeout`,
/// `task-manager-launch.sh`) whose cmdline invokes `task-manager`, so search and
/// `inspect --name` never match their own CLI arguments.
fn self_wrapper_pids() -> std::collections::BTreeSet<u64> {
    let mut skip = std::collections::BTreeSet::new();
    let mut cur = std::process::id() as u64;
    skip.insert(cur);
    for _ in 0..4 {
        let ppid = read_capped(&format!("/proc/{cur}/stat"), CAP_STATUS)
            .and_then(|s| parse_proc_stat_detail(&s))
            .map(|d| d.1)
            .unwrap_or(0);
        if ppid <= 1 || !skip.insert(ppid) {
            break;
        }
        let cmdl = read_cmdline_clean(ppid, 256);
        if !cmdl.contains("task-manager") {
            skip.remove(&ppid);
            break;
        }
        cur = ppid;
    }
    skip
}

/// Search ALL processes without the 30 MiB floor or EXCLUDE_COMMS hiding so
/// small/helper daemons (like `omarchy-ambient`) are always discoverable and
/// inspectable by comm, unit, cmdline, or PID. Supports `+`-separated multi-term
/// OR queries (e.g. `ambient + ttfx`).
fn cmd_search(raw_query: &str) {
    use std::os::unix::fs::MetadataExt;
    let terms = parse_search_terms(raw_query);
    if terms.is_empty() {
        println!("{{\"background\":[],\"system\":[]}}");
        return;
    }
    let uid = current_uid();
    let skip_pids = self_wrapper_pids();
    let mons = monitors();
    let mut by_pid: BTreeMap<u64, Vec<Win>> = BTreeMap::new();
    for w in clients(&mons) {
        by_pid.entry(w.pid).or_default().push(w);
    }
    let windowed_comms: Vec<String> = by_pid
        .keys()
        .map(|p| comm(*p))
        .filter(|c| !EXCLUDE_COMMS.contains(&c.as_str()))
        .collect();
    let marks = marker_pids();
    let our_units = marker_units();

    let Ok(entries) = fs::read_dir("/proc") else {
        println!("{{\"background\":[],\"system\":[]}}");
        return;
    };
    // key -> (rkb, skb, pids, matched_cmdline, matched_unit)
    let mut bg_groups: BTreeMap<String, (u64, u64, Vec<u64>, String, String)> = BTreeMap::new();
    let mut sys_groups: BTreeMap<String, (u64, u64, Vec<u64>, String, String)> = BTreeMap::new();

    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        if skip_pids.contains(&pid) || windowed_set_contains(&by_pid, pid) {
            continue;
        }
        let Ok(md) = fs::metadata(e.path()) else {
            continue;
        };
        let owned = md.uid() == uid;
        let c = comm(pid);
        if owned && windowed_comms.contains(&c) {
            continue;
        }
        let c_low = c.to_lowercase();
        let pid_str = pid.to_string();
        let mut matched = terms.iter().any(|t| c_low.contains(t) || pid_str.contains(t));
        let unit = proc_cgroup(pid).map(|(_, u)| u).unwrap_or_default();
        if !matched && !unit.is_empty() {
            let u_low = unit.to_lowercase();
            matched = terms.iter().any(|t| u_low.contains(t));
        }
        let mut cmdl = String::new();
        if !matched {
            cmdl = read_cmdline_clean(pid, 320);
            let cmd_low = cmdl.to_lowercase();
            matched = terms.iter().any(|t| cmd_low.contains(t));
        }
        if !matched {
            continue;
        }
        if cmdl.is_empty() {
            cmdl = read_cmdline_clean(pid, 320);
        }
        let (r, s, _) = status_kb(pid);
        let map = if owned { &mut bg_groups } else { &mut sys_groups };
        let g = map
            .entry(c)
            .or_insert_with(|| (0, 0, Vec::new(), String::new(), String::new()));
        g.0 = g.0.saturating_add(r);
        g.1 = g.1.saturating_add(s);
        g.2.push(pid);
        if g.3.is_empty() || cmdl.len() > g.3.len() {
            g.3 = cmdl;
        }
        if g.4.is_empty() && !unit.is_empty() {
            g.4 = unit;
        }
    }

    let global_drm = gpu::global_drm_per_pid_kb();
    let mut bg_rows: Vec<(u64, String)> = Vec::new();
    for (name, (_rkb, skb, pids, cmdl, unit_hint)) in bg_groups {
        let biggest = pids
            .iter()
            .max_by_key(|p| rss_kb(**p))
            .copied()
            .unwrap_or(0);
        let cg_info = proc_cgroup(biggest);
        let prot = is_protected_comm(&name);
        let (mechanism, unit, frozen) = match cg_info {
            Some((cg, u)) if !prot && scope_safe_to_freeze(&cg, &u) => {
                let f = scope_frozen(&cg) || our_units.contains(&u);
                ("scope", u, f)
            }
            Some((_, u)) => (
                if prot { "none" } else { "signal" },
                u,
                !prot && marks.contains(&biggest) && pid_stopped(biggest),
            ),
            None => (
                if prot { "none" } else { "signal" },
                unit_hint,
                !prot && marks.contains(&biggest) && pid_stopped(biggest),
            ),
        };
        let drm_kb = drm_family_kb_from(&pids, &global_drm);
        let pss_kb = family_mem_kb(&pids, drm_kb);
        let st = start_time(biggest).unwrap_or(0);
        let sort_key = pss_kb.saturating_add(drm_kb).saturating_add(skb);
        bg_rows.push((
            sort_key,
            format!(
                "{{\"name\":\"{}\",\"hkey\":\"bg:{}\",\"rss_mb\":{},\"rss_kb\":{},\"swap_mb\":{},\"gpu_mb\":{},\"procs\":{},\"pid\":{},\"start\":{},\"unit\":\"{}\",\"mechanism\":\"{}\",\"frozen\":{},\"protected\":{},\"cmdline\":\"{}\"}}",
                json_escape(&name),
                json_escape(&name),
                pss_kb / 1024,
                pss_kb,
                skb / 1024,
                drm_kb / 1024,
                pids.len(),
                biggest,
                st,
                json_escape(&unit),
                mechanism,
                frozen,
                prot,
                json_escape(&cap_str(&cmdl))
            ),
        ));
    }
    bg_rows.sort_by(|a, b| b.0.cmp(&a.0));
    bg_rows.truncate(40);

    let mut sys_rows: Vec<(u64, String)> = Vec::new();
    for (name, (rkb, skb, pids, cmdl, unit_hint)) in sys_groups {
        let biggest = pids
            .iter()
            .max_by_key(|p| rss_kb(**p))
            .copied()
            .unwrap_or(0);
        let st = start_time(biggest).unwrap_or(0);
        sys_rows.push((
            rkb.saturating_add(skb),
            format!(
                "{{\"name\":\"{}\",\"hkey\":\"sys:{}\",\"rss_mb\":{},\"rss_kb\":{},\"swap_mb\":{},\"procs\":{},\"pid\":{},\"start\":{},\"unit\":\"{}\",\"protected\":true,\"cmdline\":\"{}\"}}",
                json_escape(&name),
                json_escape(&name),
                rkb / 1024,
                rkb,
                skb / 1024,
                pids.len(),
                biggest,
                st,
                json_escape(&unit_hint),
                json_escape(&cap_str(&cmdl))
            ),
        ));
    }
    sys_rows.sort_by(|a, b| b.0.cmp(&a.0));
    sys_rows.truncate(20);

    let bg_j: Vec<String> = bg_rows.into_iter().map(|(_, s)| s).collect();
    let sys_j: Vec<String> = sys_rows.into_iter().map(|(_, s)| s).collect();
    println!("{{\"background\":[{}],\"system\":[{}]}}", bg_j.join(","), sys_j.join(","));
}

/// Deep live telemetry for a single process/family/service (used by the
/// clickable sparkline Process Inspector & large historical graph).
fn cmd_inspect(t: Target) {
    use std::os::unix::fs::MetadataExt;
    let pid = t.pid;
    let Ok(md) = fs::metadata(format!("/proc/{pid}")) else {
        println!("{{\"ok\":false}}");
        return;
    };
    let live_start = start_time(pid).unwrap_or(0);
    if let Some(want_start) = t.start {
        if live_start == 0 || live_start != want_start {
            println!("{{\"ok\":false}}");
            return;
        }
    }
    let my_uid = current_uid();
    let proc_uid = md.uid();
    let owned = proc_uid == my_uid;
    let lead_comm = comm(pid);
    let cg_info = proc_cgroup(pid);
    let (cgpath, unit) = cg_info.clone().unwrap_or_default();

    // Collect full member set: if inside a dedicated systemd service/scope
    // (like `omarchy-ambient.service`), include every PID in that unit so
    // helper children (`bash`, `inotifywait`, `omarchy-ambient-vdirect`) are
    // all accounted for together; union with `comm_family` for multi-scope apps.
    let mut member_set = std::collections::BTreeSet::new();
    member_set.insert(pid);
    if !unit.is_empty() && is_dedicated_unit(&unit) {
        if let Some(u_pids) = unit_procs_opt(&cgpath) {
            for p in u_pids.into_iter().take(512) {
                member_set.insert(p);
            }
        }
    }
    if owned {
        for p in comm_family(pid).into_iter().take(512) {
            member_set.insert(p);
        }
    } else if let Ok(entries) = fs::read_dir("/proc") {
        for e in entries.flatten() {
            let Some(p) = e.file_name().to_str().and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            if member_set.len() >= 512 {
                break;
            }
            if let Ok(m) = fs::metadata(e.path()) {
                if m.uid() == proc_uid && comm(p) == lead_comm {
                    member_set.insert(p);
                }
            }
        }
    }
    let members: Vec<u64> = member_set.into_iter().collect();
    let drm_by_pid = drm_per_pid_kb(&members);

    let (_, total_jiffies, _) = cpu_times();
    let clk = sys::clk_tck();
    let ncpu = std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1);
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let sys_uptime_s = read_trim("/proc/uptime")
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0);

    let lead_stat = read_capped(&format!("/proc/{pid}/stat"), CAP_STATUS)
        .and_then(|s| parse_proc_stat_detail(&s));
    let (lead_state, lead_ppid, lead_nice) = lead_stat
        .as_ref()
        .map(|s| (s.0.clone(), s.1, s.6))
        .unwrap_or_else(|| ("?".into(), 0, 0));
    let uptime_s = if live_start > 0 && clk > 0 {
        (sys_uptime_s - (live_start as f64 / clk as f64)).max(0.0) as u64
    } else {
        0
    };

    let exe = fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok())
        .map(|s| cap_str(&s))
        .unwrap_or_default();
    let lead_cmdline = read_cmdline_clean(pid, 480);
    let oom_score = read_trim(&format!("/proc/{pid}/oom_score"))
        .and_then(|s| s.parse::<i64>().ok());
    let oom_score_adj = read_trim(&format!("/proc/{pid}/oom_score_adj"))
        .and_then(|s| s.parse::<i64>().ok());
    let timerslack_ns = read_trim(&format!("/proc/{pid}/timerslack_ns"))
        .and_then(|s| s.parse::<u64>().ok());

    let mem_high_mb: Option<u64> = if !cgpath.is_empty() && cg_path_ok(&cgpath) {
        read_trim(&format!("{CGROOT}{cgpath}/memory.high"))
            .and_then(|s| s.parse::<u64>().ok())
            .map(|b| b / (1024 * 1024))
    } else {
        None
    };

    let prot = !owned || is_protected_comm(&lead_comm);
    let marks = if owned { marker_pids() } else { Vec::new() };
    let our_units = if owned { marker_units() } else { Vec::new() };
    let (mechanism, frozen) = if prot {
        ("none", false)
    } else if !cgpath.is_empty() && scope_safe_to_freeze(&cgpath, &unit) {
        ("scope", scope_frozen(&cgpath) || our_units.contains(&unit))
    } else {
        ("signal", marks.contains(&pid) && pid_stopped(pid))
    };

    // Aggregate across all members.
    let mut sum_threads = 0u64;
    let mut sum_utime = 0u64;
    let mut sum_stime = 0u64;
    let mut sum_minflt = 0u64;
    let mut sum_majflt = 0u64;
    let mut sum_rss = 0u64;
    let mut sum_pss = 0u64;
    let mut sum_uss = 0u64;
    let mut sum_shared = 0u64;
    let mut sum_anon = 0u64;
    let mut sum_file = 0u64;
    let mut sum_shmem = 0u64;
    let mut sum_swap = 0u64;
    let mut sum_swap_pss = 0u64;
    let mut sum_vctxt = 0u64;
    let mut sum_nvctxt = 0u64;
    let mut sum_gpu_kb = 0u64;
    let mut any_io = false;
    let mut sum_rchar = 0u64;
    let mut sum_wchar = 0u64;
    let mut sum_syscr = 0u64;
    let mut sum_syscw = 0u64;
    let mut sum_rbytes = 0u64;
    let mut sum_wbytes = 0u64;
    let mut any_fd = false;
    let mut sum_fd = 0u64;

    struct MRow {
        pid: u64,
        ppid: u64,
        start: u64,
        comm: String,
        role: String,
        state: String,
        threads: u64,
        nice: i64,
        rss_kb: u64,
        pss_kb: u64,
        swap_kb: u64,
        gpu_mb: u64,
        cpu_jiffies: u64,
        fd_count: Option<u64>,
        cmdline: String,
    }
    let mut mrows: Vec<MRow> = Vec::with_capacity(members.len());

    for &p in &members {
        let st_d = read_capped(&format!("/proc/{p}/stat"), CAP_STATUS)
            .and_then(|s| parse_proc_stat_detail(&s));
        let (st, ppid, minf, majf, ut, stime, ni, th, pstart) = st_d
            .unwrap_or_else(|| ("?".into(), 0, 0, 0, 0, 0, 0, 1, start_time(p).unwrap_or(0)));
        sum_threads = sum_threads.saturating_add(th);
        sum_utime = sum_utime.saturating_add(ut);
        sum_stime = sum_stime.saturating_add(stime);
        sum_minflt = sum_minflt.saturating_add(minf);
        sum_majflt = sum_majflt.saturating_add(majf);

        let (rss, swp, anon, file, shmem, vctx, nvctx) = read_capped(&format!("/proc/{p}/status"), CAP_STATUS)
            .map(|s| parse_status_detail(&s))
            .unwrap_or((0, 0, 0, 0, 0, 0, 0));
        let smaps = read_capped(&format!("/proc/{p}/smaps_rollup"), CAP_STATUS)
            .and_then(|s| parse_smaps_rollup_detail(&s));
        let (pss, uss, shared, swp_pss) = smaps.unwrap_or((rss, rss.saturating_sub(shmem), shmem, swp));
        let pid_gpu_kb = drm_by_pid.get(&p).copied().unwrap_or(0);

        sum_rss = sum_rss.saturating_add(rss);
        sum_pss = sum_pss.saturating_add(pss);
        sum_uss = sum_uss.saturating_add(uss);
        sum_shared = sum_shared.saturating_add(shared);
        sum_anon = sum_anon.saturating_add(anon);
        sum_file = sum_file.saturating_add(file);
        sum_shmem = sum_shmem.saturating_add(shmem);
        sum_swap = sum_swap.saturating_add(swp);
        sum_swap_pss = sum_swap_pss.saturating_add(swp_pss);
        sum_vctxt = sum_vctxt.saturating_add(vctx);
        sum_nvctxt = sum_nvctxt.saturating_add(nvctx);
        sum_gpu_kb = sum_gpu_kb.saturating_add(pid_gpu_kb);

        if let Some((rc, wc, sr, sw, rb, wb)) = read_proc_io_detail(p) {
            any_io = true;
            sum_rchar = sum_rchar.saturating_add(rc);
            sum_wchar = sum_wchar.saturating_add(wc);
            sum_syscr = sum_syscr.saturating_add(sr);
            sum_syscw = sum_syscw.saturating_add(sw);
            sum_rbytes = sum_rbytes.saturating_add(rb);
            sum_wbytes = sum_wbytes.saturating_add(wb);
        }
        let fdc = proc_fd_count(p);
        if let Some(n) = fdc {
            any_fd = true;
            sum_fd = sum_fd.saturating_add(n);
        }
        let role = proc_role(p);
        mrows.push(MRow {
            pid: p,
            ppid,
            start: pstart,
            comm: comm(p),
            role,
            state: st,
            threads: th,
            nice: ni,
            rss_kb: rss,
            pss_kb: pss,
            swap_kb: swp,
            gpu_mb: pid_gpu_kb / 1024,
            cpu_jiffies: ut.saturating_add(stime),
            fd_count: fdc,
            cmdline: read_cmdline_clean(p, 200),
        });
    }

    mrows.sort_by(|a, b| {
        let ap = if a.pid == pid { 0u8 } else { 1 };
        let bp = if b.pid == pid { 0u8 } else { 1 };
        ap.cmp(&bp)
            .then((b.pss_kb + b.gpu_mb * 1024).cmp(&(a.pss_kb + a.gpu_mb * 1024)))
    });
    mrows.truncate(48);

    let hkey = if owned {
        if !unit.is_empty() {
            unit.clone()
        } else {
            format!("bg:{lead_comm}")
        }
    } else {
        format!("sys:{lead_comm}")
    };

    let opt_u64 = |v: Option<u64>| v.map(|x| x.to_string()).unwrap_or_else(|| "null".into());
    let opt_i64 = |v: Option<i64>| v.map(|x| x.to_string()).unwrap_or_else(|| "null".into());

    let members_json: Vec<String> = mrows
        .iter()
        .map(|m| {
            format!(
                "{{\"pid\":{},\"ppid\":{},\"start\":{},\"comm\":\"{}\",\"role\":\"{}\",\"state\":\"{}\",\"threads\":{},\"nice\":{},\"rss_kb\":{},\"pss_kb\":{},\"swap_kb\":{},\"gpu_mb\":{},\"cpu_jiffies\":{},\"fd_count\":{},\"cmdline\":\"{}\"}}",
                m.pid,
                m.ppid,
                m.start,
                json_escape(&m.comm),
                json_escape(&m.role),
                json_escape(&m.state),
                m.threads,
                m.nice,
                m.rss_kb,
                m.pss_kb,
                m.swap_kb,
                m.gpu_mb,
                m.cpu_jiffies,
                opt_u64(m.fd_count),
                json_escape(&m.cmdline)
            )
        })
        .collect();

    let utime_s = sum_utime as f64 / clk.max(1) as f64;
    let stime_s = sum_stime as f64 / clk.max(1) as f64;
    println!(
        "{{\"ok\":true,\"ts_ms\":{ts_ms},\"total_jiffies\":{total_jiffies},\"clk_tck\":{clk},\"ncpu\":{ncpu},\"pid\":{pid},\"ppid\":{lead_ppid},\"start\":{live_start},\"uid\":{proc_uid},\"name\":\"{}\",\"hkey\":\"{}\",\"exe\":\"{}\",\"cmdline\":\"{}\",\"unit\":\"{}\",\"cgroup\":\"{}\",\"state\":\"{}\",\"frozen\":{frozen},\"protected\":{prot},\"owned\":{owned},\"mechanism\":\"{mechanism}\",\"uptime_s\":{uptime_s},\"nice\":{lead_nice},\"threads\":{sum_threads},\"procs\":{},\"cpu_jiffies\":{},\"utime_s\":{utime_s:.2},\"stime_s\":{stime_s:.2},\"voluntary_ctxt\":{sum_vctxt},\"nonvoluntary_ctxt\":{sum_nvctxt},\"timerslack_ns\":{},\"rss_kb\":{sum_rss},\"pss_kb\":{sum_pss},\"uss_kb\":{sum_uss},\"shared_kb\":{sum_shared},\"anon_kb\":{sum_anon},\"file_kb\":{sum_file},\"shmem_kb\":{sum_shmem},\"swap_kb\":{sum_swap},\"swap_pss_kb\":{sum_swap_pss},\"gpu_mb\":{},\"minflt\":{sum_minflt},\"majflt\":{sum_majflt},\"oom_score\":{},\"oom_score_adj\":{},\"mem_high_mb\":{},\"io_read_bytes\":{},\"io_write_bytes\":{},\"io_rchar\":{},\"io_wchar\":{},\"io_syscr\":{},\"io_syscw\":{},\"fd_count\":{},\"members\":[{}]}}",
        json_escape(&lead_comm),
        json_escape(&hkey),
        json_escape(&exe),
        json_escape(&lead_cmdline),
        json_escape(&unit),
        json_escape(&cap_str(&cgpath)),
        json_escape(&lead_state),
        members.len(),
        sum_utime.saturating_add(sum_stime),
        opt_u64(timerslack_ns),
        sum_gpu_kb / 1024,
        opt_i64(oom_score),
        opt_i64(oom_score_adj),
        opt_u64(mem_high_mb),
        opt_u64(any_io.then_some(sum_rbytes)),
        opt_u64(any_io.then_some(sum_wbytes)),
        opt_u64(any_io.then_some(sum_rchar)),
        opt_u64(any_io.then_some(sum_wchar)),
        opt_u64(any_io.then_some(sum_syscr)),
        opt_u64(any_io.then_some(sum_syscw)),
        opt_u64(any_fd.then_some(sum_fd)),
        members_json.join(",")
    );
}

/// Follow-by-name inspect: resolves the best live PID matching `raw_name`
/// (exact comm > exact unit > comm substring > unit/cmdline substring, owned
/// preferred, highest RSS tiebreak) and runs `cmd_inspect`. When no matching
/// process is currently alive, emits `{"ok":false,"waiting":true,"query":...}`
/// so the inspector preserves history across restarts and re-attaches seamlessly.
fn cmd_inspect_by_name(raw_name: &str) {
    use std::os::unix::fs::MetadataExt;
    let q: String = raw_name.trim().chars().take(128).collect::<String>().to_lowercase();
    if q.is_empty() {
        println!("{{\"ok\":false,\"waiting\":true,\"query\":\"\"}}");
        return;
    }
    let uid = current_uid();
    let skip_pids = self_wrapper_pids();
    let q_svc = format!("{q}.service");
    let q_scp = format!("{q}.scope");

    let mut best: Option<(u8, u64, u64)> = None; // (rank, rss_kb, pid)
    if let Ok(entries) = fs::read_dir("/proc") {
        for e in entries.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            if skip_pids.contains(&pid) {
                continue;
            }
            let Ok(md) = fs::metadata(e.path()) else {
                continue;
            };
            let owned = md.uid() == uid;
            let c_low = comm(pid).to_lowercase();
            let unit_low = proc_cgroup(pid)
                .map(|(_, u)| u.to_lowercase())
                .unwrap_or_default();
            let base_rank: Option<u8> = if c_low == q {
                Some(4)
            } else if !unit_low.is_empty() && (unit_low == q || unit_low == q_svc || unit_low == q_scp) {
                Some(3)
            } else if c_low.contains(&q) {
                Some(2)
            } else if (!unit_low.is_empty() && unit_low.contains(&q))
                || read_cmdline_clean(pid, 320).to_lowercase().contains(&q)
            {
                Some(1)
            } else {
                None
            };
            let Some(br) = base_rank else { continue };
            let rank = if owned { br + 4 } else { br };
            let rkb = rss_kb(pid);
            let cand = (rank, rkb, pid);
            if best.is_none_or(|b| (cand.0, cand.1) > (b.0, b.1)) {
                best = Some(cand);
            }
        }
    }
    if let Some((_, _, pid)) = best {
        cmd_inspect(Target { pid, start: None });
    } else {
        println!(
            "{{\"ok\":false,\"waiting\":true,\"query\":\"{}\"}}",
            json_escape(&q)
        );
    }
}

/// Set a UI preference (persisted, read back via state.prefs).
fn cmd_pref(key: &str, value: &str) {
    let Some((_, kind)) = PREF_KEYS.iter().find(|(k, _)| *k == key) else {
        return;
    };
    let Some(val) = pref_value(kind, value) else {
        return;
    };
    let Some(d) = state_dir() else { return };
    let Some(_lock) = lock_wait(&d, "prefs.lock", LOCK_WAIT) else {
        eprintln!("task-manager: preferences lock unavailable");
        return;
    };
    // Same lock as Python: protect the whole read/modify/replace operation.
    let mut v = read_prefs_fresh();
    v[key] = val;
    let _ = d.write_atomic(PREFS, v.to_string().as_bytes());
}

/// Apply multiple UI preferences atomically under `prefs.lock` (`key=value`,
/// or `key=__unset__` to delete an override and restore default for exact Undo).
fn cmd_prefs_batch(pairs: &[String]) {
    let mut updates: Vec<(&str, Option<Value>)> = Vec::new();
    for pair in pairs.iter().take(32) {
        let Some((k, raw)) = pair.split_once('=') else {
            continue;
        };
        let Some((_, kind)) = PREF_KEYS.iter().find(|(pk, _)| *pk == k) else {
            continue;
        };
        if raw == "__unset__" {
            updates.push((k, None));
        } else if let Some(val) = pref_value(kind, raw) {
            updates.push((k, Some(val)));
        }
    }
    if updates.is_empty() {
        return;
    }
    let Some(d) = state_dir() else { return };
    let Some(_lock) = lock_wait(&d, "prefs.lock", LOCK_WAIT) else {
        eprintln!("task-manager: preferences lock unavailable");
        return;
    };
    let mut v = read_prefs_fresh();
    if let Value::Object(obj) = &mut v {
        for (k, val) in updates {
            match val {
                Some(val) => {
                    obj.insert(k.to_string(), val);
                }
                None => {
                    obj.remove(k);
                }
            }
        }
    }
    let _ = d.write_atomic(PREFS, v.to_string().as_bytes());
}

/// Set or clear a per-app memory rule (`pin` | `eager` | `smart`), atomic under `prefs.lock`.
fn cmd_rule(comm_name: &str, mode: &str) {
    if !valid_rule_comm(comm_name) || !matches!(mode, "pin" | "eager" | "smart") {
        return;
    }
    let Some(d) = state_dir() else { return };
    let Some(_lock) = lock_wait(&d, "prefs.lock", LOCK_WAIT) else {
        eprintln!("task-manager: preferences lock unavailable");
        return;
    };
    let mut v = read_prefs_fresh();
    let mut rules = v.get("memRules").map(validate_mem_rules).unwrap_or_default();
    if mode == "smart" {
        rules.remove(comm_name);
    } else if rules.len() < 32 || rules.contains_key(comm_name) {
        rules.insert(comm_name.to_string(), mode.to_string());
    }
    let mut m = json::Map::new();
    for (rk, rv) in rules {
        m.insert(rk, Value::String(rv));
    }
    v["memRules"] = Value::Object(m);
    let _ = d.write_atomic(PREFS, v.to_string().as_bytes());
}

/// The history the watchdog wrote, re-serialized (never echoed raw).
fn cmd_history() {
    let v = runtime()
        .and_then(|d| d.read_string(HISTORY))
        .and_then(|t| json::from_str(&t).ok())
        .filter(Value::is_object);
    match v {
        Some(v) => println!("{v}"),
        None => println!("{EMPTY_HISTORY}"),
    }
}

/// What has the keyboard focus. `Empty` (the compositor answered: no window
/// on this workspace) and `Unknown` (no answer at all) must never be
/// confused: an IPC failure is not permission to touch the foreground app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusState {
    Window(u64),
    Empty,
    Unknown,
}

impl FocusState {
    pub fn pid(self) -> Option<u64> {
        match self {
            FocusState::Window(p) => Some(p),
            _ => None,
        }
    }
}

/// `j/activewindow`: None (IPC failed) or not an object = Unknown; a valid
/// pid = Window; a focused window (non-empty address) whose pid is missing
/// `j/activewindow`: pid > 0 = Window; ONLY genuinely empty forms (`{}` or an
/// object whose keys are all known empty-window keys with empty/null/0 values)
/// = Empty; partial window objects (e.g. `{"class":"app"}`, or address with
/// missing/0 pid) and IPC failures = Unknown.
fn parse_focus(v: Option<&Value>) -> FocusState {
    let Some(obj) = v.and_then(Value::as_object) else {
        return FocusState::Unknown;
    };
    let pid = obj.get("pid").and_then(Value::as_i64);
    if let Some(p) = pid.filter(|p| *p > 0) {
        return FocusState::Window(p as u64);
    }
    if obj.is_empty() {
        return FocusState::Empty;
    }
    // Only known empty-window sentinel fields (all empty/null/0) count as Empty.
    let all_empty_sentinels = obj.iter().all(|(k, val)| match (k.as_str(), val) {
        ("pid", Value::Null) => true,
        ("pid", x) => x.as_i64() == Some(0),
        ("address" | "class" | "title" | "initialClass" | "initialTitle", Value::Null) => true,
        ("address" | "class" | "title" | "initialClass" | "initialTitle", Value::String(s)) => s.is_empty(),
        _ => false,
    });
    if all_empty_sentinels {
        FocusState::Empty
    } else {
        FocusState::Unknown
    }
}

fn focus_state() -> FocusState {
    parse_focus(hypr::query("activewindow").as_ref())
}


/// Wait for sustained recovery, and space out resumes to observe their impact.
#[derive(Default)]
struct Recovery {
    since: Option<std::time::Instant>,
}

impl Recovery {
    fn ready(&mut self, now: std::time::Instant, healthy: bool) -> bool {
        if !healthy {
            self.since = None;
            return false;
        }
        let since = self.since.get_or_insert(now);
        if now.duration_since(*since) < std::time::Duration::from_secs(30) {
            return false;
        }
        self.since = Some(now);
        true
    }
}

/// Pick the smallest auto-paused app whose working set (`mb * 1.25`, capped at
/// 25% of total RAM so large apps can still resume when headroom is healthy, min
/// 256 MB) safely fits above the critical memory floor (`crit_mb`).
pub fn pick_resume_index(sizes_mb: &[u64], avail_mb: u64, crit_mb: u64, total_mb: u64) -> Option<usize> {
    let headroom = avail_mb.saturating_sub(crit_mb);
    let max_need = (total_mb / 4).max(256);
    sizes_mb
        .iter()
        .enumerate()
        .filter(|(_, &mb)| {
            let need = (mb.saturating_mul(5) / 4).min(max_need).max(256);
            headroom >= need
        })
        .min_by_key(|(_, &mb)| mb)
        .map(|(i, _)| i)
}

fn recovery_healthy(
    total: u64, pct: f64, some: f64, full: f64,
    cpu: f32, cpu_max: f64, crit_avail: f64, recover: f64,
) -> bool {
    total > 0 && pct > recover.max(crit_avail * 1.5)
        && some < 10.0 && full < 1.0
        && (cpu_max <= 0.0 || (cpu as f64) < (cpu_max - 10.0).max(0.0))
}

struct AutoPause {
    name: String,
    mb: u64,
    owned: Marker,
    notification: Option<std::process::Child>,
}

impl Drop for AutoPause {
    fn drop(&mut self) {
        self.close_notification();
    }
}

impl AutoPause {
    fn close_notification(&mut self) {
        if let Some(mut child) = self.notification.take() {
            drop(child.stdin.take());
            std::thread::spawn(move || {
                let end = std::time::Instant::now() + std::time::Duration::from_secs(6);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if std::time::Instant::now() < end =>
                            std::thread::sleep(std::time::Duration::from_millis(50)),
                        _ => { let _ = child.kill(); let _ = child.wait(); break; }
                    }
                }
            });
        }
    }
    /// Still ours to resume? Entries confirmed resumed or gone (Cleared)
    /// leave; still frozen (Active) or unreadable right now (Unknown, its
    /// marker is kept too) stay, so a transient read failure never forgets
    /// an app that is still paused.
    fn prune(&mut self) -> bool {
        // Externally resumed or vanished entries leave frozen.json first.
        reconcile_markers();
        let active = prune_owned(&mut self.owned, marker_load().as_ref(), scope_seen, pid_seen);
        if !active { self.close_notification(); }
        active
    }

    fn resume(&mut self) -> bool {
        // Resume only the exact stops we still own (matching both presence and
        // pause generation in the freshly loaded marker), giving each scope
        // its own memory.high back first; under the state lock.
        let Some(_g) = state_lock() else { return false };
        let Some(m) = marker_load() else { return false };
        let snap = self.owned.clone();
        let (scopes, pids) = resume_owned(&mut self.owned, &m, |cg| thaw_scope_confirmed(cg, &m), cont_pid_confirmed);
        if !scopes.is_empty() || !pids.is_empty() {
            if marker_update(|mm| {
                mm.scopes.retain(|cg| !(scopes.contains(cg) && mm.scope_gen.get(cg) == snap.scope_gen.get(cg)));
                mm.pids.retain(|x| !(pids.contains(x) && mm.pid_gen.get(&x.0) == snap.pid_gen.get(&x.0)));
            })
            .is_none()
            {
                self.owned = snap;
                return false;
            }
        }
        let done = self.owned.pids.is_empty() && self.owned.scopes.is_empty();
        if done { self.close_notification(); }
        done
    }
}

/// Intersect `owned` with the current `marker`: keep only entries still
/// present in `marker` with the SAME pause generation (an entry already
/// thawed, or thawed and later manually re-frozen with a newer generation,
/// is dropped from `owned` without touching it).
fn intersect_owned(owned: &mut Marker, current: &Marker) -> Marker {
    owned.scopes.retain(|cg| {
        current.scopes.contains(cg)
            && match (owned.scope_gen.get(cg), current.scope_gen.get(cg)) {
                (Some(og), Some(cg_gen)) => og == cg_gen,
                (None, None) => true,
                _ => false,
            }
    });
    owned.pids.retain(|x| {
        current.pids.contains(x)
            && match (owned.pid_gen.get(&x.0), current.pid_gen.get(&x.0)) {
                (Some(og), Some(pg)) => og == pg,
                (None, None) => true,
                _ => false,
            }
    });
    owned.tidy();
    owned.clone()
}

/// Auto-resume one AutoPause's owned entries under `state_lock`: intersects
/// ownership against the freshly loaded marker (checking generation) BEFORE
/// calling thaw/cont, so an entry already thawed or manually re-frozen is
/// never touched.
fn resume_owned(
    owned: &mut Marker,
    current: &Marker,
    thaw: impl Fn(&str) -> bool,
    cont: impl Fn(u64, u64) -> bool,
) -> (Vec<String>, Vec<(u64, u64)>) {
    let active = intersect_owned(owned, current);
    let (scopes, pids) = release_marked(&active, thaw, cont);
    owned.scopes.retain(|cg| !scopes.contains(cg));
    owned.pids.retain(|x| !pids.contains(x));
    owned.tidy();
    (scopes, pids)
}

/// Drop from `owned` only what is Cleared: no longer in frozen.json,
/// replaced by a newer pause generation, or the kernel confirms it gone /
/// running. `marker` None (frozen.json could not be read) keeps everything.
/// True while anything is kept.
fn prune_owned(
    owned: &mut Marker,
    marker: Option<&Marker>,
    scope: impl Fn(&str) -> Seen,
    pid: impl Fn(u64, u64) -> Seen,
) -> bool {
    if let Some(m) = marker {
        intersect_owned(owned, m);
        owned
            .pids
            .retain(|x| matches!(pid(x.0, x.1), Seen::Stopped | Seen::Unknown));
        owned.scopes.retain(|cg| matches!(scope(cg), Seen::Stopped | Seen::Unknown));
        owned.tidy();
    }
    !owned.pids.is_empty() || !owned.scopes.is_empty()
}

/// Everything one auto-freeze would stop: the family plus every member of
/// each scope it freezes. `complete` is false when some scope's members
/// could not be read.
#[derive(Debug, Default, PartialEq)]
struct Affected {
    pids: std::collections::BTreeSet<u64>,
    scopes: Vec<String>,
    complete: bool,
}

fn affected_set(family: &[u64], scopes: &[(String, Option<Vec<u64>>)]) -> Affected {
    let mut a = Affected { complete: true, ..Default::default() };
    a.pids.extend(family.iter().copied());
    for (cg, procs) in scopes {
        a.scopes.push(cg.clone());
        match procs {
            Some(p) => a.pids.extend(p.iter().copied()),
            None => a.complete = false,
        }
    }
    a
}

/// What the auto-freeze veto is decided on: focus, windows and markers.
#[derive(Clone, Debug)]
struct VetoFacts {
    focus: FocusState,
    focus_cg: Option<String>,
    /// Complete set of mapped client pids; None when compositor IPC failed or was incomplete.
    windowed: Option<std::collections::BTreeSet<u64>>,
    /// False when frozen.json could not be read.
    markers_ok: bool,
    marked_pids: Vec<u64>,
    marked_scopes: Vec<String>,
}

/// `cg` is `scope` or one of its sub-cgroups.
fn cg_within(cg: &str, scope: &str) -> bool {
    cg == scope || cg.strip_prefix(scope).is_some_and(|r| r.starts_with('/'))
}

/// True when two cgroup paths overlap (equal, ancestor, or descendant).
fn cg_overlaps(a: &str, b: &str) -> bool {
    cg_within(a, b) || cg_within(b, a)
}

/// Why this candidate must not be auto-frozen (None = it may be).
#[allow(clippy::too_many_arguments)]
fn candidate_veto(
    cand_comm: &str,
    aff: &Affected,
    comm_of: impl Fn(u64) -> String,
    shell_of: impl Fn(u64) -> bool,
    cg_of: impl Fn(u64) -> Option<String>,
    facts: &VetoFacts,
    frozen_scope: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    if facts.focus == FocusState::Unknown {
        return Some("focus unknown");
    }
    let Some(windowed) = facts.windowed.as_ref() else {
        return Some("windows unknown");
    };
    if !facts.markers_ok {
        return Some("markers unreadable");
    }
    if !aff.complete {
        return Some("scope membership unreadable");
    }
    if facts.focus_cg.as_deref().is_some_and(|f| aff.scopes.iter().any(|cg| cg_within(f, cg))) {
        return Some("holds the focused scope");
    }
    if facts.focus.pid().is_some_and(|f| aff.pids.contains(&f)) {
        return Some("holds the focused window");
    }
    for p in &aff.pids {
        let c = comm_of(*p);
        if governor::PROTECT_COMMS.contains(&c.as_str()) || EXCLUDE_COMMS.contains(&c.as_str()) || shell_of(*p) {
            return Some("holds a protected process");
        }
        if windowed.contains(p) && c != cand_comm {
            return Some("shares a scope with another app's window");
        }
    }
    let scope_already = |cg: &str| {
        facts.marked_scopes.iter().any(|ms| cg_overlaps(cg, ms)) || frozen_scope(cg)
    };
    if aff.pids.iter().any(|p| facts.marked_pids.contains(p) || cg_of(*p).is_some_and(|cg| scope_already(&cg)))
        || aff.scopes.iter().any(|cg| scope_already(cg))
    {
        return Some("already frozen");
    }
    None
}

/// Fresh facts straight from the compositor and frozen.json.
fn live_veto_facts() -> VetoFacts {
    let focus = focus_state();
    let windowed = all_client_pids();
    let loaded = marker_load();
    let (markers_ok, marked_pids, marked_scopes) = match loaded {
        Some(m) => (
            true,
            m.pids.iter().filter(|(p, st)| start_time(*p) == Some(*st)).map(|(p, _)| *p).collect(),
            m.scopes,
        ),
        None => (false, Vec::new(), Vec::new()),
    };
    VetoFacts {
        focus,
        focus_cg: focus.pid().and_then(|p| proc_cgroup(p).map(|(cg, _)| cg)),
        windowed,
        markers_ok,
        marked_pids,
        marked_scopes,
    }
}

/// The final veto, right before freezing (under the state lock, after the
/// ANR IPC): every scope must still be safe on a fresh read of its whole
/// subtree, and the full veto must pass on fresh facts.
#[allow(clippy::too_many_arguments)]
fn final_veto(
    name: &str,
    family: &[u64],
    scopes: &[(String, String)],
    facts: &VetoFacts,
    safe: impl Fn(&str, &str) -> bool,
    members: impl Fn(&str) -> Option<Vec<u64>>,
    comm_of: impl Fn(u64) -> String,
    shell_of: impl Fn(u64) -> bool,
    cg_of: impl Fn(u64) -> Option<String>,
    frozen_scope: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    if scopes.iter().any(|(cg, u)| !safe(cg, u)) {
        return Some("scope no longer safe to freeze");
    }
    let with_procs: Vec<(String, Option<Vec<u64>>)> = scopes.iter().map(|(cg, _)| (cg.clone(), members(cg))).collect();
    candidate_veto(name, &affected_set(family, &with_procs), comm_of, shell_of, cg_of, facts, frozen_scope)
}

enum Pick {
    Paused(AutoPause),
    Nothing,
    /// The compositor did not say what has the focus: try again later.
    Deferred,
}

/// Biggest candidate whose COMPLETE affected set (family + every process in
/// every scope subtree it would freeze) holds no focused, protected,
/// other-app or already-frozen process; cooling-down apps are skipped. The
/// whole veto runs again on fresh facts after the ANR IPC, right before the
/// freeze and under the state lock.
fn freeze_biggest(skip: &std::collections::BTreeSet<String>) -> Pick {
    let focus = focus_state();
    if focus == FocusState::Unknown {
        return Pick::Deferred;
    }
    let mons = monitors();
    let Some(raw_clients) = hypr::query("clients") else {
        return Pick::Deferred;
    };
    let Some(all_win_pids) = all_client_pids_from(&raw_clients) else {
        return Pick::Deferred;
    };
    let Some(m_init) = marker_load() else {
        return Pick::Deferred;
    };
    let wins = parse_wins(&raw_clients, &mons);
    let mut by_pid: BTreeMap<u64, Vec<Win>> = BTreeMap::new();
    for w in wins {
        by_pid.entry(w.pid).or_default().push(w);
    }
    let marks: Vec<u64> = m_init
        .pids
        .iter()
        .filter(|(p, st)| start_time(*p) == Some(*st))
        .map(|(p, _)| *p)
        .collect();
    let facts = VetoFacts {
        focus,
        focus_cg: focus.pid().and_then(|p| proc_cgroup(p).map(|(cg, _)| cg)),
        windowed: Some(all_win_pids),
        markers_ok: true,
        marked_pids: marks.clone(),
        marked_scopes: m_init.scopes,
    };

    struct Cand {
        name: String,
        mb: u64,
        aff: std::collections::BTreeSet<u64>,
        family: Vec<u64>,
        scopes: Vec<(String, String)>,
    }
    let mut best: Option<Cand> = None;
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let global_drm = gpu::global_drm_per_pid_kb();
    let rules = mem_rules();
    let mut consider = |name: String, family: Vec<u64>, need_scope: bool| {
        if skip.contains(&name)
            || rules.get(&name).map(String::as_str) == Some("pin")
            || !seen.insert(name.clone())
        {
            return;
        }
        let drm_kb = drm_family_kb_from(&family, &global_drm);
        // Emergency OOM freeze path: rank by RECLAIMABLE memory (VmRSS minus
        // pinned UMA GPU RssShmem overlap — never add `drm_kb` because pausing
        // a process cannot reclaim pinned Aurora/iGPU GEM buffers).
        let mut rss_sum: u64 = 0;
        let mut shmem_sum: u64 = 0;
        for &p in &family {
            let (r, _, sh) = status_kb(p);
            rss_sum = rss_sum.saturating_add(r);
            shmem_sum = shmem_sum.saturating_add(sh);
        }
        let kb = rss_sum.saturating_sub(shmem_sum.min(drm_kb));
        if kb < MIN_FREEZE_MB * 1024 || family.iter().any(|p| pid_stopped(*p)) {
            return;
        }
        let scopes = family_scopes(&family);
        if need_scope && scopes.is_empty() {
            return;
        }
        let family = filter_family_for_scopes(family, &scopes);
        let with_procs: Vec<(String, Option<Vec<u64>>)> =
            scopes.iter().map(|(cg, _)| (cg.clone(), scope_all_procs(cg))).collect();
        let aff = affected_set(&family, &with_procs);
        let aff_vec: Vec<u64> = aff.pids.iter().copied().collect();
        if scope_has_fuse(&aff_vec) {
            eprintln!("watch: not auto-freezing {name}: holds /dev/fuse mount");
            return;
        }
        if let Some(why) = candidate_veto(
            &name,
            &aff,
            comm,
            is_shell_process,
            |p| proc_cgroup(p).map(|(cg, _)| cg),
            &facts,
            scope_frozen,
        ) {
            if kb >= 512 * 1024 {
                eprintln!("watch: not auto-freezing {name}: {why}");
            }
            return;
        }
        let mb = kb / 1024;
        if best.as_ref().is_none_or(|b| mb > b.mb) {
            best = Some(Cand { name, mb, aff: aff.pids, family, scopes });
        }
    };
    for pid in by_pid.keys() {
        let c = comm(*pid);
        if EXCLUDE_COMMS.contains(&c.as_str()) {
            continue;
        }
        consider(c, comm_family(*pid), false);
    }
    for bg in collect_background(&by_pid, &marks, false) {
        // Auto-freeze only via scope (atomic, reversible) — no signal stops.
        if bg.mechanism == "scope" {
            consider(bg.name.clone(), comm_family(bg.pid), true);
        }
    }

    let Some(c) = best else { return Pick::Nothing };
    // The focus may have moved onto the candidate meanwhile.
    match focus_state() {
        FocusState::Unknown => return Pick::Deferred,
        FocusState::Window(f) if c.aff.contains(&f) => return Pick::Nothing,
        _ => {}
    }
    let (family, scopes, name) = (c.family, c.scopes, c.name.clone());
    // freeze_members returns strictly what THIS call froze/stopped and marked
    // under state_lock() (with its newly assigned pause generations), after
    // final_veto already rejected anything still marked under the lock.
    let owned = freeze_members(&mut LiveOps { async_drain: true, emergency: true }, &name, || {
        if !anr::suppress_once() {
            eprintln!("watch: could not switch the ANR dialog off before freezing {name}; the watchdog keeps retrying");
        }
        // The ANR IPC took time (the focus may have moved onto the app):
        // re-run the whole veto on fresh facts before anything stops.
        let facts = live_veto_facts();
        if let Some(why) = final_veto(
            &name,
            &family,
            &scopes,
            &facts,
            scope_safe_fresh,
            scope_all_procs,
            fresh_comm,
            is_shell_process,
            |p| proc_cgroup(p).map(|(cg, _)| cg),
            scope_frozen,
        ) {
            eprintln!("watch: not auto-freezing {name} after all: {why}");
            return None;
        }
        Some((family, scopes))
    });
    if owned.pids.is_empty() && owned.scopes.is_empty() {
        // Nothing frozen: the dialog comes back unless a watchdog keeps it.
        anr::restore_if_unwatched();
        return Pick::Nothing;
    }
    let (name, mb) = (c.name, c.mb);
    // The user must KNOW an app was auto-paused, or it looks like a crash.
    let (title, body) = notify_autopause_text(&name, mb);
    // Both engines use the same bounded renderer and notification lifetime.
    // Cargo output lives outside the source tree. The launcher identifies
    // this installation; direct developer builds use their compiled source path.
    let bin = env::var_os("TM_PLUGIN_BIN_DIR").map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent().expect("crate has bin parent").to_path_buf());
    let notification = Command::new("python3")
        .args(["-I", "-S"]).arg(bin.join("pause-notification.py"))
        .args([&name, &cap_str(&title), &body])
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok();
    Pick::Paused(AutoPause { name, mb, owned, notification })
}

/// Localized auto-pause notification text (daemon has no i18n.json access).
fn notify_autopause_text(name: &str, mb: u64) -> (String, String) {
    let lang = env::var("LANGUAGE")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("LANG").ok())
        .unwrap_or_else(|| "en".to_string());
    let lang = lang.split([':', '.', '_']).next().unwrap_or("en");
    match lang {
        "es" => (
            format!("{name} pausada automáticamente ({mb} MB)"),
            "Se reanudará automáticamente cuando los recursos estén estables; también puedes reanudarla desde el Administrador de tareas.".to_string(),
        ),
        _ => (
            format!("{name} auto-paused ({mb} MB)"),
            "It will resume automatically once resources are stable; you can also resume it from the Task Manager.".to_string(),
        ),
    }
}

/// One full history sample: system cpu/mem, per-core, top-8 apps by RSS.
fn popup_open() -> bool {
    runtime()
        .and_then(|d| d.read_capped("popup", 16).ok())
        .is_some_and(|b| b.starts_with(b"1"))
}

fn sample_history(
    hist: &mut Hist,
    prev: &mut (u64, u64, Vec<(u64, u64)>),
    prev_apps: &mut BTreeMap<u64, u64>,
    mem_totals: (u64, u64),
    with_apps: bool,
    write_disk: bool,
    need_json: bool,
) -> Option<String> {
    let st = cpu_times();
    let dt = st.1.saturating_sub(prev.1).max(1);
    let cpu = st.0.saturating_sub(prev.0) as f32 * 100.0 / dt as f32;
    let mut core_pcts = Vec::new();
    for (i, (b, t)) in st.2.iter().enumerate() {
        let (pb, pt) = prev.2.get(i).copied().unwrap_or((*b, *t));
        let d = t.saturating_sub(pt).max(1);
        core_pcts.push(b.saturating_sub(pb) as f32 * 100.0 / d as f32);
    }
    let ncores = st.2.len().max(1) as f32;
    *prev = st;

    let (ttotal, tavail) = mem_totals;
    let mem_pct = if ttotal > 0 {
        (ttotal.saturating_sub(tavail)) as f32 * 100.0 / ttotal as f32
    } else {
        0.0
    };
    record_last_now(cpu, mem_pct);

    if !with_apps {
        // Card closed: keep global CPU/RAM/per-core sparklines (< 0.1 ms) and
        // clear prev_apps so reopening never divides a multi-minute jiffy delta
        // by a 2 s tick into a false CPU spike.
        prev_apps.clear();
        hist.push(cpu, mem_pct, core_pcts, Vec::new());
        let json = (write_disk || need_json).then(|| hist.to_json());
        if write_disk {
            if let (Some(d), Some(j)) = (runtime(), json.as_ref()) {
                let _ = d.write_atomic_fast(HISTORY, j.as_bytes());
            }
        }
        return if need_json { json } else { None };
    }

    let mons = monitors();
    let mut by_pid: BTreeMap<u64, Vec<Win>> = BTreeMap::new();
    for w in clients(&mons) {
        by_pid.entry(w.pid).or_default().push(w);
    }
    // One entry per history key (first RSS, union of pids), so each series
    // gets exactly one sample per tick.
    fn add(groups: &mut Vec<(String, f32, Vec<u64>)>, key: String, rss_mb: f32, pids: Vec<u64>) {
        if let Some(g) = groups.iter_mut().find(|g| g.0 == key) {
            for p in pids {
                if !g.2.contains(&p) {
                    g.2.push(p);
                }
            }
        } else {
            groups.push((key, rss_mb, pids));
        }
    }
    let mut groups: Vec<(String, f32, Vec<u64>)> = Vec::new();
    for pid in by_pid.keys() {
        let c = comm(*pid);
        if EXCLUDE_COMMS.contains(&c.as_str()) {
            continue;
        }
        // Family-wide series: matches the row's RSS (window + background).
        let family = comm_family(*pid);
        let rss: u64 = family.iter().map(|p| rss_kb(*p)).sum();
        let key = family_scopes(&family)
            .first()
            .map(|(_, u)| u.clone())
            .unwrap_or_else(|| format!("pid{pid}"));
        add(&mut groups, key, rss as f32 / 1024.0, family);
    }
    // Every background group gets its own series, keyed "bg:<comm>" (its
    // biggest pid can change between ticks, the name doesn't). Helpers that
    // share a windowed app's scope (a browser's "Isolated Web Co") also
    // count toward that app's row, so the row shows the whole app.
    let marks = marker_pids();
    for bg in collect_background(&by_pid, &marks, false) {
        let family = comm_family(bg.pid);
        if !bg.unit.is_empty() && groups.iter().any(|g| g.0 == bg.unit) {
            add(&mut groups, bg.unit.clone(), 0.0, family.clone());
        }
        add(&mut groups, format!("bg:{}", bg.name), bg.rss_mb as f32, family);
    }
    // System daemons: keyed "sys:<comm>", CPU summed over the group's pids
    // (/proc/<pid>/stat is world-readable, nothing is signalled).
    for (grp, pids) in system_groups(&by_pid) {
        add(&mut groups, format!("sys:{}", grp.name), grp.rss_mb as f32, pids);
    }
    // CPU per group = sum of per-pid jiffy deltas since the last tick. A pid
    // first seen this tick adds 0: summing raw totals instead counted a new
    // child's whole lifetime as one tick (false spikes on Firefox tabs).
    let mut next_pids: BTreeMap<u64, u64> = BTreeMap::new();
    let mut apps: Vec<(String, f32, f32)> = Vec::new();
    for (key, rss_mb, pids) in groups {
        let d: u64 = pids
            .iter()
            .map(|p| {
                let j = proc_jiffies(*p);
                next_pids.insert(*p, j);
                prev_apps.get(p).map_or(0, |pj| j.saturating_sub(*pj))
            })
            .sum();
        // dt spans every core, so d/dt is the share of the whole machine;
        // times ncores gives % of one core, like top (100% = a full core).
        apps.push((key, rss_mb, d as f32 * ncores * 100.0 / dt as f32));
    }
    apps.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    // Enough series for every listed row (windowed apps, up to 40
    // background groups and 6 system ones) to show CPU%.
    apps.truncate(72);
    *prev_apps = next_pids;
    hist.push(cpu, mem_pct, core_pcts, apps);
    let json = (write_disk || need_json).then(|| hist.to_json());
    if write_disk {
        if let (Some(d), Some(j)) = (runtime(), json.as_ref()) {
            let _ = d.write_atomic_fast(HISTORY, j.as_bytes());
        }
    }
    if need_json { json } else { None }
}

/// Thaw every marked scope and pid through `thaw_scope` / `cont_pid` (each
/// true only when CONFIRMED thawed or gone). Returns what may leave the
/// marker; anything else stays recorded for the next run.
fn release_marked(
    m: &Marker,
    mut thaw_scope: impl FnMut(&str) -> bool,
    mut cont_pid: impl FnMut(u64, u64) -> bool,
) -> (Vec<String>, Vec<(u64, u64)>) {
    let scopes = m.scopes.iter().filter(|cg| thaw_scope(cg)).cloned().collect();
    let pids = m.pids.iter().filter(|(p, st)| cont_pid(*p, *st)).copied().collect();
    (scopes, pids)
}

/// One pid: gone already, or SIGCONT delivered and no longer stopped.
fn cont_pid_confirmed(pid: u64, st: u64) -> bool {
    if pid_seen(pid, st) == Seen::Gone {
        return true;
    }
    if !signal(pid, Some(st), sys::SIGCONT) {
        return pid_seen(pid, st) == Seen::Gone;
    }
    for _ in 0..10 {
        match pid_seen(pid, st) {
            Seen::Gone | Seen::Running => return true,
            _ => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    false
}

/// Undo everything this engine froze or limited: every marked scope and
/// pid first (each dropped from frozen.json only once confirmed thawed or
/// gone), then the governor's limits (a scope's own memory.high, restored
/// by the thaw, may be the governor's value), and the ANR dialog only when
/// nothing is left frozen.
fn release_everything() {
    let parked_scopes = park::parked_scopes();
    if !parked_scopes.is_empty() {
        park::arm_disconnect_recovery_guard();
    }
    // Thaw, memory.high restore, confirmation and the frozen.json update all
    // under the state lock (no lock: nothing is thawed unlocked, everything
    // stays recorded and the ANR dialog stays off).
    let (scopes, pids, left, locked) = match state_lock() {
        Some(_g) => match marker_load() {
            Some(m) => {
                let mut m_non_parked = m.clone();
                m_non_parked.scopes.retain(|cg| !parked_scopes.contains(cg));
                let (scopes, pids) = release_marked(&m_non_parked, |cg| thaw_scope_confirmed(cg, &m), cont_pid_confirmed);
                // Re-read under the lock: entries another engine added before we
                // took it must survive.
                match marker_update(|mm| {
                    mm.scopes.retain(|cg| !scopes.contains(cg));
                    mm.pids.retain(|p| !pids.contains(p));
                }) {
                    Some(left) => (scopes, pids, left, true),
                    None => (scopes, pids, m, false),
                }
            }
            None => (Vec::new(), Vec::new(), Marker::default(), false),
        },
        None => (Vec::new(), Vec::new(), Marker::default(), false),
    };
    let n = governor::release_all();
    // Restore ANR after thawing so no ping fires while scopes are still frozen.
    let restored = locked && AnrRelease::decide(&left);
    if restored {
        anr::AnrGuard::new(anr::Live).restore_if(nothing_frozen);
    }
    eprintln!(
        "task-manager watch: released {n} limit(s), thawed {} scope(s) and {} process(es){}",
        scopes.len(),
        pids.len(),
        if restored {
            String::new()
        } else {
            format!(
                "; kept {} scope(s) and {} process(es) that did not confirm (ANR dialog stays off)",
                left.scopes.len(),
                left.pids.len()
            )
        }
    );
}

struct AnrRelease;

impl AnrRelease {
    /// The ANR dialog comes back only when every marked entry is cleared.
    fn decide(left: &Marker) -> bool {
        left.scopes.is_empty() && left.pids.is_empty()
    }
}

static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn stopping() -> bool {
    STOP.load(std::sync::atomic::Ordering::SeqCst)
}

/// SIGTERM/SIGINT: just flag it (async-signal-safe); the loop releases
/// everything and exits on its next step.
extern "C" fn on_stop_signal(_sig: std::os::raw::c_int) {
    STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// At most one emergency reclaim sweep at a time, off the watchdog loop: a
/// slow kernel reclaim must never delay a freeze decision or a shutdown.
static SWEEP_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn start_sweep(pct: f64) -> bool {
    use std::sync::atomic::Ordering;
    if SWEEP_RUNNING.swap(true, Ordering::SeqCst) {
        return false;
    }
    let spawned = std::thread::Builder::new().name("tm-sweep".into()).spawn(move || {
        let r = governor::reclaim_sweep(true);
        eprintln!(
            "watch: pressure critical ({pct:.1}% avail) — reclaim sweep freed {} MB (asked {} MB) from {} scope(s), {} -> {} MB available",
            r.reclaimed_mb, r.requested_mb, r.scopes, r.avail_before_mb, r.avail_after_mb
        );
        SWEEP_RUNNING.store(false, Ordering::SeqCst);
    });
    if spawned.is_err() {
        SWEEP_RUNNING.store(false, Ordering::SeqCst);
        return false;
    }
    true
}

static STDIN_POPUP_OPEN: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2); // 0=closed, 1=open, 2=unset
static STDIN_MONITORS_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn effective_popup_open() -> bool {
    match STDIN_POPUP_OPEN.load(std::sync::atomic::Ordering::Relaxed) {
        0 => false,
        1 => true,
        _ => popup_open(),
    }
}

fn effective_monitors_open() -> bool {
    STDIN_MONITORS_OPEN.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone, Copy)]
enum Wake {
    Focus,
    Psi,
    Ui,
}

#[derive(Default)]
struct GpuCtrl {
    /// 0 = off, 1 = 1000 ms (smooth GPUs tab), 2 = 2000 ms (standard GPUs tab).
    mode: u8,
    wake_now: bool,
}

#[derive(Default)]
struct FpsCtrl {
    active: bool,
    wake_now: bool,
    ack_seq: u64,
}

#[derive(Default)]
struct StreamSlots {
    state_full: bool,
    state_brief: bool,
    state_lite: Option<String>,
    mem: Option<String>,
    history: Option<String>,
    closed: bool,
}

impl StreamSlots {
    fn has_work(&self) -> bool {
        self.state_full
            || self.state_brief
            || self.state_lite.is_some()
            || self.mem.is_some()
            || self.history.is_some()
    }
}

/// Lifeline: the parent (the shell) holds our stdin open; EOF means it is
/// gone, so the watchdog must not outlive it with apps left frozen.
/// Also accepts lightweight single-line UI hints from QML (`p0`/`p1` for popup,
/// `m0`/`m1` for visual monitors, `g0`/`g1`/`g2` for GPUs stream, `f0`/`f1`/`f! [seq]`
/// for FPS stream) so `--stream` reacts in < 1 ms without forks.
fn start_lifeline(
    wake_tx: Option<std::sync::mpsc::SyncSender<Wake>>,
    gpu_ctrl: Option<std::sync::Arc<(std::sync::Mutex<GpuCtrl>, std::sync::Condvar)>>,
    fps_ctrl: Option<std::sync::Arc<(std::sync::Mutex<FpsCtrl>, std::sync::Condvar)>>,
    stream_ctrl: Option<std::sync::Arc<(std::sync::Mutex<StreamSlots>, std::sync::Condvar)>>,
) {
    std::thread::Builder::new()
        .name("tm-lifeline".into())
        .spawn(move || {
            use std::io::Read;
            use std::sync::atomic::Ordering;
            let mut buf = [0u8; 256];
            let mut line = Vec::with_capacity(32);
            let mut stdin = std::io::stdin();
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        for &b in &buf[..n] {
                            if b == b'\n' || b == b'\r' {
                                if !line.is_empty() {
                                    let s = std::str::from_utf8(&line).unwrap_or("");
                                    let mut ui_changed = false;
                                    match s {
                                        "p1" => {
                                            STDIN_POPUP_OPEN.store(1, Ordering::Relaxed);
                                            ui_changed = true;
                                        }
                                        "p0" => {
                                            STDIN_POPUP_OPEN.store(0, Ordering::Relaxed);
                                            ui_changed = true;
                                        }
                                        "m1" => {
                                            STDIN_MONITORS_OPEN.store(true, Ordering::Relaxed);
                                            ui_changed = true;
                                        }
                                        "m0" => {
                                            STDIN_MONITORS_OPEN.store(false, Ordering::Relaxed);
                                            ui_changed = true;
                                        }
                                        "g0" | "g1" | "g2" => {
                                            let mode = match s {
                                                "g1" => 1,
                                                "g2" => 2,
                                                _ => 0,
                                            };
                                            if let Some(gc) = &gpu_ctrl {
                                                if let Ok(mut g) = gc.0.lock() {
                                                    g.mode = mode;
                                                    g.wake_now = mode != 0;
                                                    gc.1.notify_one();
                                                }
                                            }
                                        }
                                        "f0" => {
                                            if let Some(fc) = &fps_ctrl {
                                                if let Ok(mut f) = fc.0.lock() {
                                                    f.active = false;
                                                    fc.1.notify_one();
                                                }
                                            }
                                        }
                                        "f1" => {
                                            if let Some(fc) = &fps_ctrl {
                                                if let Ok(mut f) = fc.0.lock() {
                                                    f.active = true;
                                                    f.wake_now = true;
                                                    fc.1.notify_one();
                                                }
                                            }
                                        }
                                        _ if s == "f!" || s.starts_with("f! ") => {
                                            let seq = s
                                                .strip_prefix("f! ")
                                                .and_then(|t| t.trim().parse::<u64>().ok());
                                            if let Some(fc) = &fps_ctrl {
                                                if let Ok(mut f) = fc.0.lock() {
                                                    if let Some(q) = seq {
                                                        f.ack_seq = f.ack_seq.max(q);
                                                    }
                                                    f.wake_now = true;
                                                    fc.1.notify_one();
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                    line.clear();
                                    if ui_changed {
                                        if let Some(tx) = &wake_tx {
                                            let _ = tx.try_send(Wake::Ui);
                                        }
                                    }
                                }
                            } else if line.len() < 32 {
                                line.push(b);
                            }
                        }
                    }
                }
            }
            STOP.store(true, Ordering::SeqCst);
            if let Some(gc) = &gpu_ctrl {
                gc.1.notify_all();
            }
            if let Some(fc) = &fps_ctrl {
                fc.1.notify_all();
            }
            if let Some(sc) = &stream_ctrl {
                if let Ok(mut s) = sc.0.lock() {
                    s.closed = true;
                }
                sc.1.notify_all();
            }
        })
        .ok();
}

/// Sleep in short steps so a lifeline EOF is honoured quickly.
fn nap(ms: u64) {
    let mut left = ms;
    while left > 0 && !stopping() {
        let step = left.min(100);
        std::thread::sleep(std::time::Duration::from_millis(step));
        left -= step;
    }
}

/// Memory-pressure watchdog: freeze biggest apps while pressure is critical.
/// One per user (flock on the runtime dir's watch.lock): two governors would
/// fight over the same cgroups and the same governor.json.
/// When `stream` is true (`watch --lifeline --stream`), pushes compact NDJSON
/// state/history frames off-thread (`tm-stream`) so QML runs with zero polling
/// forks and a stalled shell pipe can never block the watchdog loop.
fn cmd_watch(lifeline: bool, stream: bool) {
    let Some(rt) = runtime() else {
        std::process::exit(1);
    };
    let _lock = match rt.try_lock("watch.lock") {
        Ok(Some(fd)) => fd,
        Ok(None) => {
            println!("busy");
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("task-manager watch: lock: {e}");
            std::process::exit(1);
        }
    };
    for sig in [sys::SIGTERM, sys::SIGINT] {
        if !sys::set_handler(sig, on_stop_signal) {
            eprintln!("task-manager watch: cannot install the handler for signal {sig}");
        }
    }
    eprintln!(
        "task-manager watch: pid {} crit avail<{:.0}%, or avail<{:.0}% + psi_full>{:.0}, sustained 5s, recover>{:.0}%, max {} per episode{}",
        std::process::id(),
        crit_avail_pct(),
        crit_avail_pct() * 1.5,
        crit_psi(),
        recover_avail_pct(),
        max_freeze_per_episode(),
        if stream { " [ndjson-stream]" } else { "" }
    );
    let mut hits = 0u32;
    let mut frozen_this_episode = 0u32;
    let mut hist = Hist::new();
    let mut prev_stat = cpu_times();
    let mut prev_cpu = cpu_times();
    let mut prev_apps: BTreeMap<u64, u64> = BTreeMap::new();
    // Per-app cooldown: never auto-freeze the same app twice within 10 min
    // (120 s after focus-resume or auto-resume; bypassed below raw_emergency_floor).
    let mut last_frozen: BTreeMap<String, std::time::Instant> = BTreeMap::new();
    let mut auto_paused: Vec<AutoPause> = Vec::new();
    let mut recovery = Recovery::default();
    let mut no_candidates_since: Option<std::time::Instant> = None;
    let mut gov = governor::Governor::new();
    let mut anr_guard = anr::AnrGuard::new(anr::Live);
    let mut anr_policy = anr::AnrPolicy::default();
    let mut reaper = anr::DialogReaper::default();
    let mut last_sweep: Option<std::time::Instant> = None;
    let mut opts_disabled = pref_num("disableOptimizations", 0.0) > 0.0;
    let mut anr_mode = if opts_disabled { "off".to_string() } else { pref_str("anrMode", "auto") };
    let boot_now = std::time::Instant::now();
    let mut next_gov = boot_now;
    let mut next_hist = boot_now + std::time::Duration::from_secs(2);
    let mut next_hist_disk = boot_now;
    let mut next_stream = boot_now;
    let mut next_mem_stream = boot_now + std::time::Duration::from_millis(500);
    let mut next_anr_log = boot_now;
    let mut was_popup_open = effective_popup_open();
    let mut was_monitors_open = effective_monitors_open();
    let mut frozen_any_cached = !nothing_frozen();
    let mut last_brief_mons_json: Option<String> = None;
    let mut next_brief_desktop = boot_now;

    // Latest-wins per-topic stream slots + dedicated `tm-gpu` and `tm-fps`
    // worker threads so a slow GPU query or compositor timeout can NEVER block
    // `tm-stream` (`state`/`mem`/`history`) or evict `StateFull` on popup open.
    let stream_ctrl = stream.then(|| {
        std::sync::Arc::new((
            std::sync::Mutex::new(StreamSlots::default()),
            std::sync::Condvar::new(),
        ))
    });
    let gpu_ctrl = stream.then(|| {
        std::sync::Arc::new((
            std::sync::Mutex::new(GpuCtrl::default()),
            std::sync::Condvar::new(),
        ))
    });
    let fps_ctrl = stream.then(|| {
        std::sync::Arc::new((
            std::sync::Mutex::new(FpsCtrl::default()),
            std::sync::Condvar::new(),
        ))
    });

    // Event-driven focus wakeup via Hyprland socket2 + kernel PSI trigger
    // (unprivileged PSI triggers evaluate on the kernel's 2 s averaging window)
    // + instant stdin UI wakeups when QML toggles the card or visual monitors.
    let (wake_tx, wake_rx) = std::sync::mpsc::sync_channel::<Wake>(16);
    if lifeline {
        start_lifeline(
            Some(wake_tx.clone()),
            gpu_ctrl.clone(),
            fps_ctrl.clone(),
            stream_ctrl.clone(),
        );
    }
    // Reconcile any live-parked entries from before a shell restart.
    let _ = park::reconcile();

    let focus_tx = wake_tx.clone();
    let focus_fps = fps_ctrl.clone();
    let focus_stream = stream;
    let hypr_reload_gen = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let focus_reload_gen = hypr_reload_gen.clone();
    let _focus_thread = std::thread::Builder::new()
        .name("tm-focus".into())
        .spawn(move || {
            let mut backoff_ms = 250u64;
            while !stopping() {
                let tx = focus_tx.clone();
                let fps_c = focus_fps.clone();
                let rel_gen = focus_reload_gen.clone();
                let ok = hypr::try_events(|line| {
                    if line.starts_with("activewindow>>")
                        || line.starts_with("activewindowv2>>")
                        || line.starts_with("workspace>>")
                        || line.starts_with("workspacev2>>")
                        || line.starts_with("focusedmon>>")
                        || line.starts_with("focusedmonv2>>")
                        || line.starts_with("fullscreen>>")
                    {
                        let _ = tx.try_send(Wake::Focus);
                    } else if line.starts_with("activespecial>>")
                        || line.starts_with("openwindow>>")
                        || line.starts_with("closewindow>>")
                        || line.starts_with("openlayer>>omarchy-shutdown")
                    {
                        let ask = pref_str("parkRelaunchMode", "restore") == "ask";
                        if let Some(notice) = park::handle_hypr_relaunch_event(line, ask) {
                            if focus_stream {
                                use std::io::Write;
                                let data = json!({
                                    "id": notice.id,
                                    "app": notice.app,
                                    "title": notice.title,
                                    "thumb": notice.thumb,
                                    "new_pid": notice.new_pid,
                                    "new_start": notice.new_start,
                                    "countdown_s": notice.countdown_s
                                });
                                let ev = json!({
                                    "type": "park_relaunch",
                                    "data": data
                                });
                                let mut out = std::io::stdout().lock();
                                let _ = writeln!(out, "{ev}");
                                let _ = out.flush();
                            }
                        }
                    } else if line.starts_with("configreloaded>>") {
                        rel_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if let Some(fc) = &fps_c {
                            if let Ok(mut f) = fc.0.lock() {
                                if f.active {
                                    f.wake_now = true;
                                    fc.1.notify_one();
                                }
                            }
                        }
                    }
                    !stopping()
                });
                // Bump on every socket2 disconnect/reconnect so config reloads missed
                // during backoff invalidate cached ANR tolerant verification.
                focus_reload_gen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if stopping() {
                    break;
                }
                if ok {
                    backoff_ms = 250;
                } else {
                    backoff_ms = (backoff_ms * 2).min(5000);
                }
                nap(backoff_ms);
            }
        });

    // Fast single-instance relaunch watcher (0% idle CPU when nothing is parked;
    // catches Chromium/Electron/Firefox relaunches within 500 ms — long before
    // Chromium's 20 s SingletonSocket SIGKILL timer can fire).
    let park_stream = stream;
    let _park_relaunch_thread = std::thread::Builder::new()
        .name("tm-park-relaunch".into())
        .spawn(move || {
            let mut seen_pids = std::collections::BTreeSet::new();
            while !stopping() {
                if park::has_parked() {
                    let ask = pref_str("parkRelaunchMode", "restore") == "ask";
                    if let Some(notice) = park::poll_single_instance_relaunch(&mut seen_pids, ask) {
                        if park_stream {
                            use std::io::Write;
                            let data = json!({
                                "id": notice.id,
                                "app": notice.app,
                                "title": notice.title,
                                "thumb": notice.thumb,
                                "new_pid": notice.new_pid,
                                "new_start": notice.new_start,
                                "countdown_s": notice.countdown_s
                            });
                            let ev = json!({
                                "type": "park_relaunch",
                                "data": data
                            });
                            let mut out = std::io::stdout().lock();
                            let _ = writeln!(out, "{ev}");
                            let _ = out.flush();
                        }
                    }
                    nap(500);
                } else {
                    seen_pids.clear();
                    nap(1500);
                }
            }
        });

    let psi_tx = wake_tx;
    let _psi_thread = std::thread::Builder::new()
        .name("tm-psi".into())
        .spawn(move || {
            // 100 ms stall in 2 s window (2 s multiple allowed for unprivileged callers;
            // evaluated on the kernel's 2 s PSI averaging cycle, 0-2 s latency).
            let Some(trig) = sys::PsiTrigger::open_memory(100_000, 2_000_000) else {
                return;
            };
            while !stopping() {
                if trig.poll_wait(1000) {
                    let _ = psi_tx.try_send(Wake::Psi);
                }
            }
        });

    // Non-blocking NDJSON producer thread (per-topic latest-wins coalescing).
    if let Some(sc) = stream_ctrl.clone() {
        let _ = std::thread::Builder::new()
            .name("tm-stream".into())
            .spawn(move || {
                use std::io::Write;
                let (mu, cv) = &*sc;
                loop {
                    let req = {
                        let Ok(mut g) = mu.lock() else { break };
                        while !stopping() && !g.closed && !g.has_work() {
                            match cv.wait_timeout(g, std::time::Duration::from_millis(500)) {
                                Ok((guard, _)) => g = guard,
                                Err(_) => return,
                            }
                        }
                        if stopping() || g.closed {
                            break;
                        }
                        // Priority order: StateFull > StateBrief > StateLite > Mem > History
                        if g.state_full {
                            g.state_full = false;
                            g.state_brief = false;
                            g.state_lite = None;
                            (0u8, String::new())
                        } else if g.state_brief {
                            g.state_brief = false;
                            g.state_lite = None;
                            (1u8, String::new())
                        } else if let Some(s) = g.state_lite.take() {
                            (2u8, s)
                        } else if let Some(s) = g.mem.take() {
                            (3u8, s)
                        } else if let Some(s) = g.history.take() {
                            (4u8, s)
                        } else {
                            continue;
                        }
                    };
                    if stopping() {
                        break;
                    }
                    let (kind, payload) = match req.0 {
                        0 => ("state", build_state_json(false)),
                        1 => ("state", build_state_json(true)),
                        2 => ("state", req.1),
                        3 => ("mem", req.1),
                        _ => ("history", req.1),
                    };
                    let mut out = std::io::stdout().lock();
                    if writeln!(out, "{{\"type\":\"{kind}\",\"data\":{payload}}}").is_err()
                        || out.flush().is_err()
                    {
                        break;
                    }
                }
            });
    }

    // Dedicated zero-fork GPU telemetry thread (`tm-gpu`): sleeps at 0% CPU on
    // `g0`, keeps AMD/Intel/Apple Silicon DRM + D3cold-suspended NVIDIA 100%
    // in-process (`4.3 MB` RSS), and isolates active NVIDIA NVML into an on-demand
    // `/proc/self/exe gpu-stream` child helper spawned ONCE on `g1`/`g2` (0 forks/min
    // steady-state while open) and reaped cleanly on `g0` (0 s hybrid / 10 s desktop)
    // so the 27 MB `libnvidia-ml.so.1` anonymous mmap is reclaimed 100% by the OS.
    if let Some(gc) = gpu_ctrl.clone() {
        let _ = std::thread::Builder::new()
            .name("tm-gpu".into())
            .spawn(move || {
                use std::io::{Read, Write};
                use std::os::unix::io::AsRawFd;
                use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

                struct GpuHelper {
                    child: Child,
                    stdin: ChildStdin,
                    stdout: ChildStdout,
                    buf: Vec<u8>,
                    seq: u64,
                }

                impl GpuHelper {
                    fn spawn() -> Option<Self> {
                        let mut child = Command::new("/proc/self/exe")
                            .arg("gpu-stream")
                            .stdin(Stdio::piped())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::null())
                            .spawn()
                            .ok()?;
                        let stdin = child.stdin.take()?;
                        let stdout = child.stdout.take()?;
                        Some(Self {
                            child,
                            stdin,
                            stdout,
                            buf: Vec::with_capacity(8192),
                            seq: 0,
                        })
                    }

                    fn poll_sample(&mut self, timeout_ms: i32) -> Result<String, i32> {
                        self.seq = self.seq.wrapping_add(1);
                        let want_seq = self.seq;
                        if writeln!(self.stdin, "s {want_seq}").is_err() || self.stdin.flush().is_err() {
                            return Err(-1);
                        }
                        let fd = self.stdout.as_raw_fd();
                        let deadline = std::time::Instant::now()
                            + std::time::Duration::from_millis(timeout_ms.max(100) as u64);
                        let mut tmp = [0u8; 8192];
                        loop {
                            if let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
                                let line_bytes: Vec<u8> = self.buf.drain(..=nl).collect();
                                let line = std::str::from_utf8(&line_bytes).unwrap_or("").trim();
                                if let Ok(v) = json::from_str(line) {
                                    if v.get("seq").and_then(Value::as_u64) == Some(want_seq) {
                                        if let Some(d) = v.get("data") {
                                            return Ok(d.to_string());
                                        }
                                    }
                                }
                                continue;
                            }
                            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                                return Err(-2);
                            };
                            let prc = sys::poll_readable(fd, rem.as_millis().min(5000) as i32);
                            if prc <= 0 {
                                return Err(-2);
                            }
                            match self.stdout.read(&mut tmp) {
                                Ok(0) => {
                                    let code = self
                                        .child
                                        .try_wait()
                                        .ok()
                                        .flatten()
                                        .and_then(|s| s.code())
                                        .unwrap_or(-1);
                                    return Err(code);
                                }
                                Ok(n) => {
                                    if self.buf.len() + n > 512 * 1024 {
                                        return Err(-3);
                                    }
                                    self.buf.extend_from_slice(&tmp[..n]);
                                }
                                Err(_) => return Err(-1),
                            }
                        }
                    }

                    fn close_and_reap(mut self) -> Option<i32> {
                        drop(self.stdin);
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_millis(500);
                        loop {
                            if let Ok(Some(st)) = self.child.try_wait() {
                                return st.code();
                            }
                            if std::time::Instant::now() >= deadline {
                                let _ = self.child.kill();
                                return self.child.wait().ok().and_then(|s| s.code());
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                    }
                }

                let (mu, cv) = &*gc;
                let mut sampler = gpu::GpuSampler::new();
                let mut helper: Option<GpuHelper> = None;
                let mut helper_backoff_until: Option<std::time::Instant> = None;
                let mut idle_since: Option<std::time::Instant> = None;
                let mut next_tick = std::time::Instant::now();
                loop {
                    let mode = {
                        let Ok(mut g) = mu.lock() else { break };
                        loop {
                            if stopping() {
                                if let Some(h) = helper.take() {
                                    h.close_and_reap();
                                }
                                sampler.shutdown_nvml();
                                return;
                            }
                            if g.mode == 0 {
                                if helper.is_some() {
                                    // Always arm idle_since when g0 arrives (fixes wait_timeout miss).
                                    let since = *idle_since.get_or_insert_with(std::time::Instant::now);
                                    let grace = if gpu::nvidia_is_hybrid() {
                                        std::time::Duration::ZERO
                                    } else {
                                        std::time::Duration::from_secs(10)
                                    };
                                    if since.elapsed() >= grace {
                                        if let Some(h) = helper.take() {
                                            drop(g);
                                            h.close_and_reap();
                                            sampler.clear_stream_caches();
                                            idle_since = None;
                                            let Ok(g2) = mu.lock() else { return };
                                            g = g2;
                                            continue;
                                        }
                                    } else {
                                        let wait = (grace - since.elapsed())
                                            .min(std::time::Duration::from_millis(500));
                                        match cv.wait_timeout(g, wait) {
                                            Ok((guard, _)) => {
                                                g = guard;
                                                continue;
                                            }
                                            Err(_) => return,
                                        }
                                    }
                                } else {
                                    idle_since = None;
                                    sampler.clear_stream_caches();
                                }
                                match cv.wait_timeout(g, std::time::Duration::from_millis(1000)) {
                                    Ok((guard, _)) => g = guard,
                                    Err(_) => return,
                                }
                                continue;
                            }
                            idle_since = None;
                            if g.wake_now {
                                g.wake_now = false;
                                break g.mode;
                            }
                            let now = std::time::Instant::now();
                            if now >= next_tick {
                                break g.mode;
                            }
                            let wait = (next_tick - now).min(std::time::Duration::from_millis(500));
                            match cv.wait_timeout(g, wait) {
                                Ok((guard, _)) => g = guard,
                                Err(_) => return,
                            }
                        }
                    };
                    if stopping() {
                        break;
                    }
                    let interval_ms: u64 = if mode == 1 { 1000 } else { 2000 };
                    next_tick = std::time::Instant::now() + std::time::Duration::from_millis(interval_ms);

                    // Use isolated `gpu-stream` child only when active NVIDIA PCI is present
                    // so `watch` stays ~4.7 MB RSS and reclaims the 27 MB NVML mmap on `g0`.
                    let use_helper = gpu::nvidia_has_active_pci()
                        && helper_backoff_until.is_none_or(|t| std::time::Instant::now() >= t);
                    let payload = if use_helper {
                        if helper.is_none() {
                            helper = GpuHelper::spawn();
                        }
                        if let Some(h) = helper.as_mut() {
                            // First sample after spawn gets 5 s for cold nvmlInit without persistenced.
                            let timeout_ms = if h.seq == 0 { 5000 } else { 1500 };
                            match h.poll_sample(timeout_ms) {
                                Ok(p) => p,
                                Err(code) => {
                                    let exit_code = helper.take().and_then(GpuHelper::close_and_reap);
                                    helper_backoff_until = Some(
                                        std::time::Instant::now() + std::time::Duration::from_secs(30),
                                    );
                                    if code == 18 || exit_code == Some(18) {
                                        // Driver/RM version mismatch until reboot: don't hammer nvidia-smi.
                                        "{\"gpus\":[],\"procs\":[]}".to_string()
                                    } else {
                                        // Never dlopen NVML in parent `watch`; fall back via nvidia-smi/DRM.
                                        sampler.sample_json_no_nvml(false)
                                    }
                                }
                            }
                        } else {
                            sampler.sample_json_no_nvml(false)
                        }
                    } else {
                        if let Some(h) = helper.take() {
                            let _ = h.close_and_reap();
                        }
                        sampler.sample_json_no_nvml(false)
                    };

                    // Re-check mode before writing so a late frame after `g0` is dropped cleanly.
                    let still_on = mu.lock().map(|g| g.mode != 0).unwrap_or(false);
                    if !still_on {
                        idle_since = Some(std::time::Instant::now());
                        continue;
                    }
                    let mut out = std::io::stdout().lock();
                    if writeln!(
                        out,
                        "{{\"type\":\"gpus\",\"interval_ms\":{interval_ms},\"data\":{payload}}}"
                    )
                    .is_err()
                        || out.flush().is_err()
                    {
                        break;
                    }
                    if mu.lock().map(|g| g.mode == 0).unwrap_or(false) {
                        idle_since = Some(std::time::Instant::now());
                    }
                }
                if let Some(h) = helper.take() {
                    h.close_and_reap();
                }
                sampler.shutdown_nvml();
            });
    }

    // Dedicated zero-fork Compositor FPS snapshot thread (`tm-fps`): sends ONE
    // JSON-only `[[BATCH]]` over `.socket.sock` (~0.07 ms) on `f1`, `f! <seq>`,
    // Hyprland `configreloaded`, and a 10 s safety poll while active.
    if let Some(fc) = fps_ctrl.clone() {
        let _ = std::thread::Builder::new()
            .name("tm-fps".into())
            .spawn(move || {
                use std::io::Write;
                let (mu, cv) = &*fc;
                let mut next_poll = std::time::Instant::now();
                loop {
                    let ack_seq = {
                        let Ok(mut f) = mu.lock() else { break };
                        loop {
                            if stopping() {
                                return;
                            }
                            if !f.active && !f.wake_now {
                                match cv.wait_timeout(f, std::time::Duration::from_millis(500)) {
                                    Ok((guard, _)) => f = guard,
                                    Err(_) => return,
                                }
                                continue;
                            }
                            if f.wake_now {
                                f.wake_now = false;
                                break f.ack_seq;
                            }
                            let now = std::time::Instant::now();
                            if now >= next_poll {
                                break f.ack_seq;
                            }
                            let wait = (next_poll - now).min(std::time::Duration::from_millis(500));
                            match cv.wait_timeout(f, wait) {
                                Ok((guard, _)) => f = guard,
                                Err(_) => return,
                            }
                        }
                    };
                    if stopping() {
                        break;
                    }
                    next_poll = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    let payload = hypr::fps_snapshot_json();
                    let mut out = std::io::stdout().lock();
                    if writeln!(
                        out,
                        "{{\"type\":\"fps\",\"ack\":{ack_seq},\"data\":{payload}}}"
                    )
                    .is_err()
                        || out.flush().is_err()
                    {
                        break;
                    }
                }
            });
    }

    let handle_focus_wakeup = |gov: &mut governor::Governor, auto_paused: &mut Vec<AutoPause>, last_frozen: &mut BTreeMap<String, std::time::Instant>| {
        match focus_state() {
            FocusState::Window(pid) => {
                gov.on_focus(pid);
                if !auto_paused.is_empty() {
                    let cg = proc_cgroup(pid).map(|(c, _)| c);
                    let cname = comm(pid);
                    if let Some(idx) = auto_paused.iter().position(|ap| {
                        ap.name == cname
                            || ap.owned.pids.iter().any(|(p, _)| *p == pid)
                            || cg.as_ref().is_some_and(|c| ap.owned.scopes.iter().any(|s| s == c))
                    }) {
                        // Keep a 120 s post-focus grace window instead of wiping cooldown
                        // completely so switching away shortly after never causes a 5 s re-freeze.
                        let grace_ts = std::time::Instant::now()
                            .checked_sub(std::time::Duration::from_secs(480))
                            .unwrap_or_else(std::time::Instant::now);
                        last_frozen.insert(auto_paused[idx].name.clone(), grace_ts);
                        if auto_paused[idx].resume() {
                            let paused = auto_paused.remove(idx);
                            eprintln!("watch: user focused {} — resumed immediately", paused.name);
                        }
                    }
                }
            }
            FocusState::Empty => {
                gov.on_unfocus();
            }
            FocusState::Unknown => {}
        }
    };

    loop {
        if stopping() {
            release_everything();
            std::process::exit(0);
        }
        let loop_now = std::time::Instant::now();
        let deadline_slack = std::time::Duration::from_millis(25);
        let gov_due = loop_now + deadline_slack >= next_gov;
        if gov_due {
            next_gov = loop_now + std::time::Duration::from_secs(2);
        }
        let anr_log_due = loop_now >= next_anr_log;
        if anr_log_due {
            next_anr_log = loop_now + std::time::Duration::from_secs(10);
        }
        let (total, avail, psi_some, psi_full, swap_total, swap_used, psi_some_us, psi_full_us) = mem_info_full();
        gov.sample_fast(total, avail, psi_some_us, psi_full_us);
        gov.poll_bg_renderers_restore();
        let (pct, mut crit) = pressure(total, avail, psi_some, psi_full);
        let mem_crit = crit;
        // Governor every 2s (explicit Instant deadline — immune to calm sleep cadence):
        // squeeze background work early so the freeze below stays a last resort.
        if gov_due {
            opts_disabled = pref_num("disableOptimizations", 0.0) > 0.0;
            anr_mode = if opts_disabled { "off".to_string() } else { pref_str("anrMode", "auto") };
            gov.tick(pct, psi_some);
        }
        // CPU trigger (pref watchMaxCpu, 0 = off): freeze the biggest app
        // when total CPU stays pegged — freezing stops the burn instantly.
        let cpu_max = crit_cpu_pct();
        let mut cpu_now = 0.0f32;
        if cpu_max > 0.0 {
            let st = cpu_times();
            let dt = st.1.saturating_sub(prev_cpu.1).max(1);
            cpu_now = st.0.saturating_sub(prev_cpu.0) as f32 * 100.0 / dt as f32;
            prev_cpu = st;
            if cpu_now >= cpu_max as f32 {
                crit = true;
            }
        }
        if crit {
            hits += 1;
        } else {
            hits = 0;
            no_candidates_since = None;
            if pct > recover_avail_pct() {
                frozen_this_episode = 0;
            }
        }
        auto_paused.retain_mut(AutoPause::prune);
        // Reclaim before freezing: 2 s into a memory emergency, push the
        // cold pages of every unfocused app to zram. If that clears the
        // pressure, nothing needs to be frozen at 5 s.
        if !opts_disabled
            && mem_crit
            && hits == 4
            && last_sweep.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(15))
            && start_sweep(pct)
        {
            last_sweep = Some(std::time::Instant::now());
        }
        // ANR dialog: off while pressure is high, the watchdog is tripped,
        // anything is frozen, or within the grace period after; stale
        // dialogs are dismissed meanwhile. While wanted off, the live option
        // is verified every tick until it is off, then every 2 s (a config
        // reload turns it back on).
        let frozen_any = if !auto_paused.is_empty() || gov_due {
            frozen_any_cached = !auto_paused.is_empty() || !nothing_frozen();
            frozen_any_cached
        } else {
            frozen_any_cached
        };
        let policy_want = anr_policy.want(anr::busy(gov.level(), crit, frozen_any), std::time::Instant::now());
        let want_anr_off = anr::want_suppress(&anr_mode, policy_want);
        if want_anr_off {
            anr_guard.clear_tolerant_cache();
            if !anr_guard.suppressed() || gov_due {
                let was = anr_guard.suppressed();
                let ok = anr_guard.suppress();
                if ok && !was {
                    eprintln!("watch: ANR dialog suppressed");
                } else if !ok && (was || anr_log_due) {
                    eprintln!("watch: ANR dialog not verified off yet; retrying");
                }
            }
        } else if let Some(min_pings) = anr::idle_pings(&anr_mode, total) {
            if anr_guard.suppressed() || gov_due {
                let was = anr_guard.suppressed();
                let rt = runtime();
                let tok = anr::TolerateToken {
                    hypr_gen: hypr_reload_gen.load(std::sync::atomic::Ordering::Relaxed),
                    anr_meta: rt.as_ref().and_then(|d| d.meta_key("anr.json")),
                    frozen_meta: rt.as_ref().and_then(|d| d.meta_key("frozen.json")),
                };
                if anr_guard.tolerate_cached(min_pings, tok, loop_now, nothing_frozen) && was {
                    eprintln!("watch: ANR dialog set to tolerant ({min_pings} pings)");
                }
            }
        } else {
            anr_guard.clear_tolerant_cache();
            if gov_due {
                anr_guard.resync();
            }
            if (anr_guard.suppressed() || (gov_due && anr_guard.has_saved()))
                && anr_guard.restore_if(nothing_frozen)
            {
                eprintln!("watch: ANR dialog restored");
            }
        }
        if anr_guard.suppressed() && gov_due {
            reaper.sweep();
        }
        let crit_pct_now = crit_avail_pct();
        let healthy = recovery_healthy(total, pct, psi_some, psi_full, cpu_now, cpu_max,
                                       crit_pct_now, recover_avail_pct());
        let crit_mb = ((total as f64) * (crit_pct_now / 100.0)).round() as u64;
        let sizes_mb: Vec<u64> = auto_paused.iter().map(|a| a.mb).collect();
        let resume_idx = if healthy { pick_resume_index(&sizes_mb, avail, crit_mb, total) } else { None };
        if recovery.ready(std::time::Instant::now(), resume_idx.is_some()) {
            if let Some(idx) = resume_idx {
                // Set a bounded 120 s cooldown on auto-resume (enough to stop
                // 45 s yo-yo spirals while still allowing re-freeze if a hog leaks again).
                let grace_ts = std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(480))
                    .unwrap_or_else(std::time::Instant::now);
                let app_name = auto_paused[idx].name.clone();
                if auto_paused[idx].resume() {
                    last_frozen.insert(app_name, grace_ts);
                    let paused = auto_paused.remove(idx);
                    eprintln!("watch: resources stable ({avail} MB avail) — resumed {} ({} MB)", paused.name, paused.mb);
                    if stream {
                        next_stream = std::time::Instant::now();
                    }
                }
            }
        }
        // Sustained pressure only: 10 ticks × 500ms = 5s. Zram reclaim bursts
        // spike psi for 1-3s routinely; those must not freeze anything.
        if !opts_disabled
            && hits >= 10
            && frozen_this_episode < max_freeze_per_episode()
            && no_candidates_since.is_none()
        {
            // Cooldown names are excluded INSIDE the picker so a cooling-down
            // biggest app (Chrome) doesn't starve the next candidate, EXCEPT
            // below raw_emergency_floor where an active hog must never stay immune.
            let raw_floor = raw_emergency_floor(crit_pct_now);
            let skip: std::collections::BTreeSet<String> = if pct < raw_floor {
                std::collections::BTreeSet::new()
            } else {
                last_frozen
                    .iter()
                    .filter(|(_, t)| t.elapsed() < std::time::Duration::from_secs(600))
                    .map(|(n, _)| n.clone())
                    .collect()
            };
            match freeze_biggest(&skip) {
                Pick::Paused(paused) => {
                    eprintln!(
                        "watch: pressure critical ({pct:.1}% avail, psi_some {psi_some:.1}, psi_full {psi_full:.1}, cpu {cpu_now:.0}%/{cpu_max:.0}) — froze {} ({} MB)", paused.name, paused.mb
                    );
                    last_frozen.insert(paused.name.clone(), std::time::Instant::now());
                    auto_paused.push(paused);
                    frozen_this_episode += 1;
                    hits = 0;
                    nap(2000);
                    continue;
                }
                Pick::Deferred => {
                    // Compositor IPC failed: the foreground app is unknown,
                    // so nothing may be frozen. Re-evaluate in 5 s.
                    eprintln!("watch: pressure critical but the focused window is unknown; deferring");
                    hits = 0;
                }
                Pick::Nothing => {
                    // Log once, then stay out of this episode: the loop's
                    // guard blocks further freeze attempts until pressure
                    // clears (no_candidates_since resets on the else branch).
                    // No extra sleep — the 500ms tick keeps sampling history.
                    eprintln!("watch: pressure critical but no candidates left");
                    hits = 0;
                    no_candidates_since = Some(std::time::Instant::now());
                }
            }
        }
        let pop = effective_popup_open();
        let mon_open = effective_monitors_open();
        let after_now = std::time::Instant::now();
        let pop_opened = pop && !was_popup_open;
        let mon_opened = mon_open && !was_monitors_open;
        let want_hist = pop || mon_open || pref_str("barMode", "off") == "graph";
        // Anchor `next_hist` and `next_stream` to the same `loop_now + deadline_slack`
        // grid as `gov_due` so slow full-scan ticks never split history, stream, and
        // governor into separate wakeups or shorten the 4 s closed-card cadence to 2 s.
        if loop_now + deadline_slack >= next_hist || pop_opened || mon_opened {
            next_hist = next_gov;
            // Under `--stream`, live history goes over stdout in RAM every 2 s;
            // persist `history.json` every 30 s when closed/idle (10 s when open).
            let hist_disk_gap = if pop || mon_open || want_hist { 10 } else { 30 };
            let write_disk = !stream || after_now >= next_hist_disk || pop_opened || mon_opened;
            if write_disk {
                next_hist_disk = after_now + std::time::Duration::from_secs(hist_disk_gap);
            }
            let hist_json = sample_history(
                &mut hist,
                &mut prev_stat,
                &mut prev_apps,
                (total, avail),
                pop || mon_open,
                write_disk,
                stream && want_hist,
            );
            if let (Some(sc), Some(hj)) = (&stream_ctrl, hist_json) {
                if let Ok(mut g) = sc.0.lock() {
                    g.history = Some(hj);
                    sc.1.notify_one();
                }
            }
        }
        if let Some(sc) = &stream_ctrl {
            if loop_now + deadline_slack >= next_stream || pop_opened || mon_opened {
                // Closed-card lite frame runs on the 4 s harmonic of the 2 s governor tick
                // (`next_gov + 2 s`), eliminating 3 s vs 2 s beat-frequency extra wakeups.
                next_stream = if pop || mon_open || !auto_paused.is_empty() {
                    next_gov
                } else {
                    next_gov + std::time::Duration::from_secs(2)
                };
                if pop {
                    next_mem_stream = after_now + std::time::Duration::from_millis(500);
                    if let Ok(mut g) = sc.0.lock() {
                        g.state_full = true;
                        sc.1.notify_one();
                    }
                } else if frozen_any {
                    if let Ok(mut g) = sc.0.lock() {
                        g.state_brief = true;
                        sc.1.notify_one();
                    }
                } else {
                    // Ultra-fast closed-card lite frame: tagged `"brief":true,"lite":true`
                    // and omits unsampled fields (`apps`, `comp`, `file_cache_mb`, `zswap`,
                    // `swappiness`) so QML never overwrites cached details with fake zeros.
                    if after_now >= next_brief_desktop {
                        next_brief_desktop = after_now + std::time::Duration::from_secs(15);
                        let mons = monitors();
                        let mons_j: Vec<String> = mons
                            .iter()
                            .map(|m| {
                                format!(
                                    "{{\"id\":{},\"name\":\"{}\",\"active_ws\":{},\"special_ws\":{},\"special_name\":\"{}\",\"x\":{},\"y\":{},\"focused\":{},\"w\":{},\"h\":{}}}",
                                    m.id, json_escape(&m.name), m.ws, m.special_ws, json_escape(&m.special_name), m.x, m.y, m.focused, m.w, m.h
                                )
                            })
                            .collect();
                        last_brief_mons_json = Some(format!(",\"monitors\":[{}]", mons_j.join(",")));
                    }
                    let cpu_last = hist.cpu.last().copied().unwrap_or(0.0);
                    let mem_last = hist.mem.last().copied().unwrap_or_else(|| {
                        if total > 0 {
                            (total.saturating_sub(avail)) as f32 * 100.0 / total as f32
                        } else {
                            0.0
                        }
                    });
                    let gov_json = governor::status_json_cached();
                    let prefs_json = with_prefs(|v| v.to_string());
                    let parked_json = park::cached_entries_json();
                    let default_max_ram = governor::MemProfile::for_total_mb(total).default_max_ram_pct;
                    let mons_part = last_brief_mons_json.as_deref().unwrap_or("");
                    let frame = format!(
                        "{{\"engine\":\"rust\",\"brief\":true,\"lite\":true,\"mem\":{{\"total_mb\":{total},\"avail_mb\":{avail},\"psi_some10\":{psi_some:.2},\"swap_total_mb\":{swap_total},\"swap_used_mb\":{swap_used}}},\"pressure\":{{\"avail_pct\":{pct:.1},\"critical\":{crit},\"default_max_ram\":{default_max_ram}}},\"governor\":{gov_json},\"now\":{{\"cpu\":{cpu_last:.1},\"mem\":{mem_last:.1}}},\"prefs\":{prefs_json},\"parked\":{parked_json}{mons_part}}}"
                    );
                    if let Ok(mut g) = sc.0.lock() {
                        g.state_lite = Some(frame);
                        sc.1.notify_one();
                    }
                }
            } else if pop && after_now >= next_mem_stream {
                // Live 500 ms RAM bar update while the card is open (< 0.15 ms,
                // zero /proc/<pid> scan — reads only /proc/meminfo + zram mm_stat).
                next_mem_stream = after_now + std::time::Duration::from_millis(500);
                let file_cache = file_cache_mb();
                let comp_json = comp_stats()
                    .as_ref()
                    .map(|c| c.to_json().to_string())
                    .unwrap_or_else(|| "null".to_string());
                let swap_disk_used = disk_swap_used_mb();
                let mem_now = if total > 0 {
                    (total.saturating_sub(avail)) as f32 * 100.0 / total as f32
                } else {
                    0.0
                };
                let frame = format!(
                    "{{\"engine\":\"rust\",\"mem_only\":true,\"mem\":{{\"total_mb\":{total},\"avail_mb\":{avail},\"file_cache_mb\":{file_cache},\"swap_total_mb\":{swap_total},\"swap_used_mb\":{swap_used},\"swap_disk_used_mb\":{swap_disk_used},\"comp\":{comp_json}}},\"now\":{{\"mem\":{mem_now:.1}}}}}"
                );
                if let Ok(mut g) = sc.0.lock() {
                    g.mem = Some(frame);
                    sc.1.notify_one();
                }
            }
        }
        was_popup_open = pop;
        was_monitors_open = mon_open;
        // Sleep until the next deadline, waking immediately (< 1 ms) on Hyprland
        // focus events and QML UI hints, and on kernel PSI memory triggers (0-2 s).
        // Keep max sleep at 1000 ms (500 ms whenever pressure, popup, monitors, or
        // clamped background renderers are active).
        let calm_idle = gov.level() == governor::Level::Calm
            && hits == 0
            && auto_paused.is_empty()
            && !crit
            && cpu_max == 0.0
            && !pop
            && !mon_open
            && !(gov.has_bg_renderers() && gov.is_cpu_busy());
        let max_sleep = std::time::Duration::from_millis(if gov.has_bg_renderers() && !calm_idle {
            250
        } else if gov.has_bg_renderers() {
            // Keep intra-window tab-promotion restore (nice/uclamp/timerslack) <= 500 ms
            // while still skipping full cgroup scans via `can_skip_calm`.
            500
        } else if calm_idle {
            2000
        } else {
            500
        });
        let mut wake_at = (after_now + max_sleep).min(next_gov).min(next_hist);
        if stream {
            wake_at = wake_at.min(next_stream);
            if pop {
                wake_at = wake_at.min(next_mem_stream);
            }
        }
        loop {
            if stopping() {
                break;
            }
            let now = std::time::Instant::now();
            if now >= wake_at {
                break;
            }
            let step = (wake_at - now).min(std::time::Duration::from_millis(500));
            match wake_rx.recv_timeout(step) {
                Ok(Wake::Focus) => {
                    while let Ok(w) = wake_rx.try_recv() {
                        if matches!(w, Wake::Psi) {
                            gov.mark_dirty();
                        }
                    }
                    next_brief_desktop = std::time::Instant::now();
                    handle_focus_wakeup(&mut gov, &mut auto_paused, &mut last_frozen);
                }
                Ok(Wake::Psi) => {
                    // Wake pressure check & mark next scheduled gov tick dirty;
                    // do NOT reset `next_gov = now` (avoids doubling reclaim budget under stall).
                    gov.mark_dirty();
                    break;
                }
                Ok(Wake::Ui) => {
                    next_stream = std::time::Instant::now();
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    nap(step.as_millis() as u64);
                }
            }
        }
    }
}

fn usage() -> ! {
    eprintln!(
        "usage: task-manager <state [--brief]|freeze T|thaw T|focus T|kill T|freeze-pid T|thaw-pid T|kill-pid T|procs T|governor-explain|governor-release|reclaim|pref K V|rule COMM MODE|popup [0|1]|binds|veil-lock|veil-sync [--force-z]|shell-reset [force|list]|history|watch [--lifeline] [--stream]|follow>  (T = PID or PID:START)"
    );
    std::process::exit(1)
}

/// Socket2 events that can change a veil's geometry, workspace, visibility
/// or stacking.
const FOLLOW_EVENTS: &[&str] = &[
    "activewindowv2>>",
    "movewindowv2>>",
    "closewindow>>",
    "openwindow>>",
    "workspace>>",
    "workspacev2>>",
    "focusedmon>>",
    "focusedmonv2>>",
    "changefloatingmode>>",
    "fullscreen>>",
    "activespecial>>",
    "pin>>",
];

/// Stream compositor events (Hyprland socket2), one per line, so the QML
/// veil layer can react INSTANTLY instead of polling (it runs veil-sync on
/// each). Only veil-relevant events are forwarded; lines are length-capped.
fn cmd_follow() {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    hypr::events(|l| {
        if FOLLOW_EVENTS.iter().any(|e| l.starts_with(e)) {
            // Consumer gone: stop.
            return writeln!(out, "{l}").is_ok() && out.flush().is_ok();
        }
        true
    });
}

/// Hold the veil-owner lock while our stdin (the shell) stays open: the
/// first BarWidget instance to get it renders the veils. The kernel drops
/// the lock when we exit, so a dead shell never leaves a stale owner.
fn cmd_veil_lock() {
    use std::io::{Read, Write};
    let lock = runtime().map(|d| d.try_lock("veil.lock"));
    let held = match lock {
        Some(Ok(Some(fd))) => fd,
        Some(Ok(None)) => {
            println!("busy");
            return;
        }
        _ => {
            println!("error");
            std::process::exit(1);
        }
    };
    let mut so = std::io::stdout();
    let _ = writeln!(so, "owned");
    let _ = so.flush();
    let mut buf = [0u8; 256];
    let mut stdin = std::io::stdin();
    while let Ok(n) = stdin.read(&mut buf) {
        if n == 0 {
            break;
        }
    }
    drop(held);
}

/// Shared popup-open flag (all BarWidget instances watch it).
fn cmd_popup(set: Option<&str>) {
    let Some(d) = runtime() else {
        std::process::exit(1);
    };
    match set {
        Some(v @ ("0" | "1")) => {
            if d.write_atomic("popup", v.as_bytes()).is_err() {
                std::process::exit(1);
            }
        }
        Some(_) => usage(),
        None => {
            let open = d
                .read_capped("popup", 16)
                .map(|b| b.first() == Some(&b'1'))
                .unwrap_or(false);
            println!("{}", if open { 1 } else { 0 });
        }
    }
}

/// Which of the Task Manager's optional Hyprland binds the user has set up.
fn cmd_binds() {
    let v = hypr::request_capped("j/binds", 2 * 1024 * 1024)
        .and_then(|t| json::from_str(&t).ok());
    let has = |desc: &str| {
        v.as_ref()
            .and_then(Value::as_array)
            .map(|a| a.iter().any(|b| b["description"].as_str() == Some(desc)))
            .unwrap_or(false)
    };
    println!(
        "{}",
        json!({"show": has("Task Manager"), "reset": has("Force reset shell")})
    );
}

fn target_arg(a: &str) -> Target {
    parse_target(a).unwrap_or_else(|| usage())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        usage();
    }
    let one = || -> Target {
        if args.len() != 3 {
            usage();
        }
        target_arg(&args[2])
    };
    match args[1].as_str() {
        "state" if args.len() == 2 => cmd_state(false),
        "state" if args.len() == 3 && args[2] == "--brief" => cmd_state(true),
        "freeze" => cmd_freeze(one()),
        "thaw" => cmd_thaw(one()),
        "focus" => cmd_focus(one()),
        "kill" => cmd_kill(one()),
        "freeze-pid" => cmd_freeze_pid(one()),
        "thaw-pid" => cmd_thaw_pid(one()),
        "kill-pid" => cmd_kill_pid(one()),
        "procs" => cmd_procs(one()),
        "inspect" if args.len() == 4 && args[2] == "--name" => cmd_inspect_by_name(&args[3]),
        "inspect" => cmd_inspect(one()),
        "search" if args.len() == 3 => cmd_search(&args[2]),
        "parked" if args.len() == 2 => park::cmd_parked(),
        "park" if args.len() == 3 => {
            let t = target_arg(&args[2]);
            let _ = verify(t);
            park::cmd_park(t.pid);
        }
        "unpark" if args.len() == 3 => park::cmd_unpark(&args[2]),
        "park-close" if args.len() == 3 => park::cmd_park_close(&args[2]),
        "park-relaunch-resolve" if args.len() == 4 || args.len() == 5 => {
            let new_pid = args.get(4).and_then(|s| {
                let mut sp = s.split(':');
                let p = sp.next()?.parse::<u64>().ok()?;
                let st = sp.next().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
                Some((p, st))
            });
            park::cmd_relaunch_resolve(&args[2], &args[3], new_pid);
        }
        "governor-explain" => governor::cmd_explain(),
        "governor-release" => {
            let n = governor::release_all();
            println!("released {n}");
        }
        "reclaim" if args.len() == 2 => println!("{}", governor::reclaim_sweep(true).to_json()),
        "veil-sync" if args.len() == 2 => veil::cmd_veil_sync(false),
        "veil-sync" if args.len() == 3 && args[2] == "--force-z" => veil::cmd_veil_sync(true),
        "watch" => {
            let mut lifeline = false;
            let mut stream = false;
            for a in &args[2..] {
                match a.as_str() {
                    "--lifeline" => lifeline = true,
                    "--stream" => stream = true,
                    _ => usage(),
                }
            }
            cmd_watch(lifeline, stream);
        }
        "follow" => cmd_follow(),
        "veil-lock" => cmd_veil_lock(),
        "popup" if args.len() <= 3 => cmd_popup(args.get(2).map(String::as_str)),
        "binds" => cmd_binds(),
        "history" => cmd_history(),
        "gpus" if args.len() == 2 => gpu::cmd_gpus(),
        "gpu-stream" if args.len() == 2 => gpu::cmd_gpu_stream(),
        "fps" if args.len() == 2 => println!("{}", hypr::fps_snapshot_json()),
        "probe" if args.len() == 2 || (args.len() == 3 && args[2] == "--json") => probe::cmd_probe(),
        "pref" if args.len() == 4 => cmd_pref(&args[2], &args[3]),
        "prefs-batch" if args.len() >= 3 => cmd_prefs_batch(&args[2..]),
        "rule" if args.len() == 4 => cmd_rule(&args[2], &args[3]),
        "shell-reset" => match args.get(2).map(String::as_str) {
            Some("list") => shell::cmd_shell_reset_list(),
            Some("force") => shell::cmd_shell_reset(true),
            None => shell::cmd_shell_reset(false),
            Some(_) => usage(),
        },
        _ => usage(),
    }
}

#[cfg(test)]
mod tests {
    use super::{freeze_critical, parse_starttime, parse_target, pref_value, Target};
    use super::{
        affected_set, candidate_veto, classify_pid, final_veto, freeze_members, frozen_addrs_pure, high_plan,
        high_restore_value, parse_focus, parse_monitors, parse_wins, protected_pure, prune_owned, reconcile_pure,
        release_marked, squeeze_record, tree_procs, AnrRelease, FocusState, FreezeOps, HighPlan, Marker, Seen,
        VetoFacts,
    };
    use std::collections::BTreeMap;

    #[test]
    fn reclaim_swappiness_and_fallback() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use super::SwapArg::{Max, Num, Plain, Skip};
        let anon = super::SWAPPINESS_ANON_ONLY;
        // A number: only with free swap, a request, and kernel support;
        // capped at 200, plain otherwise.
        assert_eq!(super::reclaim_arg(200, 4096, true, true), Num(200));
        assert_eq!(super::reclaim_arg(180, 4096, true, true), Num(180));
        assert_eq!(super::reclaim_arg(200, 64, true, true), Plain);
        assert_eq!(super::reclaim_arg(0, 4096, true, true), Plain);
        assert_eq!(super::reclaim_arg(200, 4096, false, true), Plain);
        // Anonymous only: `max`, 200 on a kernel without it, and skipped
        // (never plain) without swap room or any swappiness support.
        assert_eq!(super::reclaim_arg(anon, 4096, true, true), Max);
        assert_eq!(super::reclaim_arg(anon + 50, 4096, true, true), Max);
        assert_eq!(super::reclaim_arg(anon, 4096, true, false), Num(200));
        assert_eq!(super::reclaim_arg(anon, 4096, false, false), Skip);
        assert_eq!(super::reclaim_arg(anon, 64, true, true), Skip);
        assert_eq!(super::reclaim_payload(268435456, Num(200)), "268435456 swappiness=200");
        assert_eq!(super::reclaim_payload(4096, Max), "4096 swappiness=max");
        assert_eq!(super::reclaim_payload(1024, Plain), "1024");
        let einval = || Err(std::io::Error::from_raw_os_error(22));
        // A number rejected with EINVAL: marked unsupported, retried plain.
        let (num, max) = (AtomicBool::new(true), AtomicBool::new(true));
        let mut seen = Vec::new();
        let ok = super::reclaim_with(
            |v| {
                seen.push(v.to_string());
                if v.contains("swappiness") { einval() } else { Ok(()) }
            },
            4096,
            Num(180),
            &num,
            &max,
        );
        assert!(ok);
        assert_eq!(seen, vec!["4096 swappiness=180".to_string(), "4096".to_string()]);
        assert!(!num.load(Ordering::Relaxed) && max.load(Ordering::Relaxed));
        // `max` rejected (Linux 6.8-6.15): retried as 200, numbers still fine.
        let (num, max) = (AtomicBool::new(true), AtomicBool::new(true));
        let mut seen = Vec::new();
        let ok = super::reclaim_with(
            |v| {
                seen.push(v.to_string());
                if v.contains("=max") { einval() } else { Ok(()) }
            },
            4096,
            Max,
            &num,
            &max,
        );
        assert!(ok);
        assert_eq!(seen, vec!["4096 swappiness=max".to_string(), "4096 swappiness=200".to_string()]);
        assert!(num.load(Ordering::Relaxed) && !max.load(Ordering::Relaxed));
        // No swappiness at all (before 6.8): an anonymous-only request gives
        // up instead of evicting file cache with a plain reclaim.
        let (num, max) = (AtomicBool::new(true), AtomicBool::new(true));
        let mut seen = Vec::new();
        let ok = super::reclaim_with(
            |v| {
                seen.push(v.to_string());
                if v.contains("swappiness") { einval() } else { Ok(()) }
            },
            4096,
            Max,
            &num,
            &max,
        );
        assert!(!ok);
        assert_eq!(seen.len(), 2, "never the plain form: {seen:?}");
        assert!(!num.load(Ordering::Relaxed) && !max.load(Ordering::Relaxed));
        // EAGAIN (partial reclaim) is normal: no retry, still supported.
        let (num, max) = (AtomicBool::new(true), AtomicBool::new(true));
        let mut n = 0;
        let ok = super::reclaim_with(
            |_| {
                n += 1;
                Err(std::io::Error::from_raw_os_error(11))
            },
            4096,
            Max,
            &num,
            &max,
        );
        assert!(!ok);
        assert_eq!(n, 1);
        assert!(num.load(Ordering::Relaxed) && max.load(Ordering::Relaxed));
        // Skip writes nothing.
        let mut n = 0;
        assert!(!super::reclaim_with(|_| { n += 1; Ok(()) }, 4096, Skip, &num, &max));
        assert_eq!(n, 0);
        // What went to swap is credited from memory.swap.current, bounded by
        // what the cgroup held.
        assert_eq!(super::swapped_growth(100, 400, 1000), 300);
        assert_eq!(super::swapped_growth(400, 100, 1000), 0);
        assert_eq!(super::swapped_growth(0, 5000, 1000), 1000);
    }

    #[test]
    fn freezable_scopes() {
        let root = super::user_root();
        let s = |v: &[&str]| v.iter().map(|c| c.to_string()).collect::<Vec<String>>();
        let app = format!("{root}/app.slice/app-com.google.Chrome-1.scope");
        assert!(super::scope_safe_pure(&app, "app-com.google.Chrome-1.scope", &s(&["chrome"])));
        let acp = format!("{root}/app.slice/t3code-acp-17.scope");
        assert!(super::scope_safe_pure(&acp, "t3code-acp-17.scope", &s(&["claude", "node"])));
        let svc = format!("{root}/app.slice/app-firefox@autostart.service");
        assert!(super::scope_safe_pure(&svc, "app-firefox@autostart.service", &s(&["firefox"])));
        // A terminal's scope (the shell and agent inside would stop too).
        let term = format!("{root}/app.slice/app-xdg-terminal-exec-9.scope");
        assert!(!super::scope_safe_pure(&term, "app-xdg-terminal-exec-9.scope", &s(&["ghostty", "nvim"])));
        let dlg = format!("{root}/app.slice/app-hyprland-dialog-1.scope");
        assert!(!super::scope_safe_pure(&dlg, "app-hyprland-dialog-1.scope", &s(&["hyprland-dialog"])));
        let ses = format!("{root}/session.slice/app-x.scope");
        assert!(!super::scope_safe_pure(&ses, "app-x.scope", &s(&["x"])));
        let init = format!("{root}/init.scope");
        assert!(!super::scope_safe_pure(&init, "init.scope", &s(&["systemd"])));
        let us = format!("{root}/app.slice/omarchy-task-manager-1.scope");
        assert!(!super::scope_safe_pure(&us, "omarchy-task-manager-1.scope", &s(&["x"])));
        let slice = format!("{root}/app.slice");
        assert!(!super::scope_safe_pure(&slice, "app.slice", &s(&["x"])));
        assert!(!super::scope_safe_pure("/system.slice/x.scope", "x.scope", &s(&["x"])));
        assert!(super::EXCLUDE_COMMS.contains(&"hyprland-dialog"));
    }

    #[test]
    fn watchdog_threshold_follows_the_ram_profile() {
        // Env wins, then the saved pref, then the RAM-adaptive default.
        assert_eq!(super::crit_avail_from(Some(7.0), Some(80.0), 90), 7.0);
        assert_eq!(super::crit_avail_from(None, Some(80.0), 90), 20.0);
        assert_eq!(super::crit_avail_from(None, None, 90), 10.0);
        assert_eq!(super::crit_avail_from(None, None, 94), 6.0);
        assert_eq!(super::crit_avail_from(None, Some(100.0), 90), 1.0);
    }

    #[test]
    fn follow_forwards_every_veil_event() {
        for e in ["workspacev2>>", "focusedmonv2>>", "fullscreen>>", "activespecial>>", "pin>>", "activewindowv2>>"] {
            assert!(super::FOLLOW_EVENTS.contains(&e), "{e}");
        }
    }

    #[test]
    fn recovery_waits_restarts_and_spaces_apps() {
        let mut r = super::Recovery::default();
        let now = std::time::Instant::now();
        let at = |secs| now + std::time::Duration::from_secs(secs);
        assert!(!r.ready(at(0), true));
        assert!(!r.ready(at(29), true));
        assert!(!r.ready(at(30), false));
        assert!(!r.ready(at(31), true));
        assert!(!r.ready(at(60), true));
        assert!(r.ready(at(61), true));
        assert!(!r.ready(at(62), true));
        assert!(r.ready(at(91), true));
        assert!(!r.ready(at(92), false));
    }

    #[test]
    fn recovery_requires_memory_psi_and_cpu_headroom() {
        let healthy = |total, pct, some, full, cpu, cpu_max, crit| {
            super::recovery_healthy(total, pct, some, full, cpu, cpu_max, crit, 12.0)
        };
        assert!(healthy(16000, 30.0, 0.0, 0.0, 50.0, 90.0, 6.0));
        assert!(!healthy(0, 30.0, 0.0, 0.0, 50.0, 90.0, 6.0));
        assert!(!healthy(16000, 12.0, 0.0, 0.0, 50.0, 90.0, 6.0));
        assert!(!healthy(16000, 30.0, 10.0, 0.0, 50.0, 90.0, 6.0));
        assert!(!healthy(16000, 30.0, 0.0, 1.0, 50.0, 90.0, 6.0));
        assert!(!healthy(16000, 30.0, 0.0, 0.0, 80.0, 90.0, 6.0));
        assert!(!healthy(16000, 30.0, 0.0, 0.0, 50.0, 90.0, 21.0));
        assert!(healthy(16000, 30.0, 0.0, 0.0, 100.0, 0.0, 6.0));
    }

    #[test]
    fn targets() {
        assert_eq!(parse_target("1234"), Some(Target { pid: 1234, start: None }));
        assert_eq!(parse_target("1234:987654"), Some(Target { pid: 1234, start: Some(987654) }));
        assert_eq!(parse_target("1234:"), None);
        assert_eq!(parse_target(":5"), None);
        assert_eq!(parse_target("-5"), None);
        assert_eq!(parse_target("1"), None);
        assert_eq!(parse_target("12x"), None);
        assert_eq!(parse_target("99999999999"), None);
        assert_eq!(parse_target("12:3:4"), None);
    }

    #[test]
    fn starttime() {
        // comm with spaces and parens; starttime is field 22.
        let stat = "4242 (Web (Content) x) S 1 4242 4242 0 -1 4194560 100 0 0 0 5 6 0 0 20 0 1 0 778899 1000 50";
        assert_eq!(parse_starttime(stat), Some(778899));
        let zombie = "4242 (x) Z 1 4242 4242 0 -1 4194560 100 0 0 0 5 6 0 0 20 0 1 0 778899 1000 50";
        assert_eq!(parse_starttime(zombie), None);
        assert_eq!(parse_starttime("garbage"), None);
    }

    #[test]
    fn prefs_validation() {
        assert_eq!(pref_value("bool", "1").and_then(|v| v.as_bool()), Some(true));
        assert!(pref_value("bool", "yes").is_none());
        assert!(pref_value("mode", "graph").is_some());
        assert!(pref_value("mode", "x").is_none());
        assert!(pref_value("px", "200").is_none());
        assert!(pref_value("ram", "100").is_none());
        assert!(pref_value("cpu", "0").is_some());
        assert!(super::PREF_KEYS.contains(&("autoOpenOnPressure", "bool")));
    }

    #[test]
    fn performance_lab_prefs_are_validated_bools() {
        for key in ["govIoQos", "govTimerslack", "govFrameGuard", "govFocusBoost"] {
            let (_, kind) = super::PREF_KEYS
                .iter()
                .find(|(k, _)| *k == key)
                .unwrap_or_else(|| panic!("{key} not registered"));
            assert_eq!(*kind, "bool", "{key}");
            assert_eq!(pref_value(kind, "1").and_then(|v| v.as_bool()), Some(true));
            assert_eq!(pref_value(kind, "true").and_then(|v| v.as_bool()), Some(true));
            assert_eq!(pref_value(kind, "0").and_then(|v| v.as_bool()), Some(false));
            assert_eq!(pref_value(kind, "false").and_then(|v| v.as_bool()), Some(false));
            assert!(pref_value(kind, "on").is_none());
            assert!(pref_value(kind, "2").is_none());
            assert!(pref_value(kind, "").is_none());
        }
        // Defaults: timer coalescing on; I/O QoS off (rootless ioprio_set only
        // acts on bfq/mq-deadline, not stock kyber), frame guard and focus boost off.
        let d = crate::governor::LabPrefs::DEFAULT;
        assert!(!d.io_qos && d.timerslack && !d.frame_guard && !d.focus_boost);
    }

    /// `state` -> `governor` contract shared with the Python engine and the
    /// QML (v0.7 Performance Lab fields, next to every v0.6 one).
    #[test]
    fn state_governor_contract_v07() {
        let v = crate::json::from_str(&crate::governor::status_json()).unwrap();
        for k in ["io_qos_count", "io_psi_some10", "frame_guard_active", "focus_boost_active", "io_delegated", "btrfs_root", "sched_ext"] {
            assert!(v.get(k).is_some(), "v0.6 field {k} missing");
        }
        assert!(v["root_io_sched"].as_str().is_some(), "root_io_sched: string");
        assert!(v["io_max_count"].as_u64().is_some(), "io_max_count: integer");
        assert!(v["sched_ext_ops"].is_null() || v["sched_ext_ops"].as_str().is_some(), "sched_ext_ops: string|null");
        assert!(
            v["frame_guard_reason"].is_null() || v["frame_guard_reason"].as_str().is_some(),
            "frame_guard_reason: string|null"
        );
    }

    #[test]
    fn run_capture_refuses_relative_programs() {
        assert!(crate::run_capture("powerprofilesctl", &["get"], 100, 64).is_none());
        assert!(crate::run_capture("/nonexistent/powerprofilesctl", &["get"], 100, 64).is_none());
    }

    #[test]
    fn monitors_join_by_id_and_report_special_workspaces() {
        let mons = parse_monitors(
            &crate::json::from_str(
                r#"[{"id":0,"name":"eDP-1","activeWorkspace":{"id":1},"specialWorkspace":{"id":0,"name":""}},
                    {"id":3,"name":"HDMI-A-1","activeWorkspace":{"id":5},"specialWorkspace":{"id":-98,"name":"special:magic"}}]"#,
            )
            .unwrap(),
        );
        assert_eq!(mons.iter().map(|m| (m.id, m.special_ws)).collect::<Vec<_>>(), vec![(0, 0), (3, -98)]);
        assert_eq!(mons[1].special_name, "special:magic");
        let wins = parse_wins(
            &crate::json::from_str(
                r#"[{"pid":10,"address":"0xa","at":[0,0],"size":[1,1],"monitor":3,"fullscreen":1},
                    {"pid":11,"address":"0xb","at":[0,0],"size":[1,1],"monitor":1,"fullscreen":2},
                    {"pid":12,"address":"0xc","at":[0,0],"size":[1,1],"monitor":0}]"#,
            )
            .unwrap(),
            &mons,
        );
        // Monitor 3 is the SECOND entry; there is no monitor with id 1.
        assert_eq!(wins.iter().map(|w| w.monitor.as_str()).collect::<Vec<_>>(), vec!["HDMI-A-1", "", "eDP-1"]);
        assert_eq!(wins.iter().map(|w| w.fullscreen).collect::<Vec<_>>(), vec![false, true, false]);
    }

    #[test]
    fn focus_state_tells_empty_from_unknown() {
        let v = |t: &str| crate::json::from_str(t).unwrap();
        assert_eq!(parse_focus(Some(&v(r#"{"pid":42,"address":"0x1"}"#))), FocusState::Window(42));
        assert_eq!(parse_focus(Some(&v("{}"))), FocusState::Empty);
        assert_eq!(parse_focus(Some(&v(r#"{"pid":0}"#))), FocusState::Empty);
        assert_eq!(parse_focus(Some(&v(r#"{"address":"","pid":0}"#))), FocusState::Empty);
        assert_eq!(parse_focus(Some(&v("[]"))), FocusState::Unknown);
        assert_eq!(parse_focus(None), FocusState::Unknown);
        // A focused window exists (address) but its pid is missing or bad:
        // never Empty, or the foreground app could be frozen.
        assert_eq!(parse_focus(Some(&v(r#"{"address":"0x5"}"#))), FocusState::Unknown);
        assert_eq!(parse_focus(Some(&v(r#"{"address":"0x5","pid":0}"#))), FocusState::Unknown);
        assert_eq!(parse_focus(Some(&v(r#"{"address":"0x5","pid":-1}"#))), FocusState::Unknown);
        assert_eq!(parse_focus(Some(&v(r#"{"address":"0x5","pid":"7"}"#))), FocusState::Unknown);
        assert_eq!(parse_focus(Some(&v(r#"{"pid":-3}"#))), FocusState::Unknown);
    }

    #[test]
    fn protected_targets_are_refused() {
        let root = super::user_root();
        let app = format!("{root}/app.slice/app-chrome-1.scope");
        assert!(!protected_pure(500, true, "chrome", Some(&app)));
        for c in ["hyprland-dialog", "Hyprland", "quickshell", "qs", "pipewire", "ghostty", "bash", "task-manager", "hyprlock"] {
            assert!(protected_pure(500, true, c, Some(&app)), "{c}");
        }
        // `qs` (the shell started by its short name) is protected everywhere:
        // never a freeze target, never inside a freezable scope.
        assert!(super::EXCLUDE_COMMS.contains(&"qs") && crate::governor::PROTECT_COMMS.contains(&"qs"));
        let s = |v: &[&str]| v.iter().map(|c| c.to_string()).collect::<Vec<String>>();
        assert!(!super::scope_safe_pure(&app, "app-chrome-1.scope", &s(&["chrome", "qs"])));
        assert!(super::is_shell_name("qs") && super::is_shell_name("quickshell") && !super::is_shell_name("qsx"));
        assert!(protected_pure(1, true, "chrome", Some(&app)));
        assert!(protected_pure(500, false, "chrome", Some(&app)), "not ours");
        assert!(protected_pure(500, true, "chrome", None), "cgroup unknown");
        assert!(protected_pure(500, true, "x", Some(&format!("{root}/session.slice/x.scope"))));
        assert!(protected_pure(500, true, "x", Some(&format!("{root}/init.scope"))));
        assert!(protected_pure(500, true, "x", Some(&format!("{root}/app.slice/omarchy-task-manager-1.scope"))));
    }

    fn comms<'a>(map: &'a [(u64, &'a str)]) -> impl Fn(u64) -> String + 'a {
        move |p| map.iter().find(|(q, _)| *q == p).map(|(_, c)| c.to_string()).unwrap_or_else(|| "?".into())
    }

    fn facts(focus: FocusState, focus_cg: Option<&str>, windowed: &[u64]) -> VetoFacts {
        VetoFacts {
            focus,
            focus_cg: focus_cg.map(str::to_string),
            windowed: Some(windowed.iter().copied().collect()),
            markers_ok: true,
            marked_pids: Vec::new(),
            marked_scopes: Vec::new(),
        }
    }

    #[test]
    fn auto_freeze_vetoes_the_whole_affected_set() {
        let root = super::user_root();
        let svc = format!("{root}/app.slice/app-editor@autostart.service");
        let other = format!("{root}/app.slice/app-worker-2.scope");
        let names = [(10, "worker"), (11, "worker"), (20, "editor"), (30, "chrome"), (40, "pipewire"), (50, "notqs")];
        let veto = |aff: &super::Affected, focus: FocusState, focus_cg: Option<&str>| {
            candidate_veto("worker", aff, comms(&names), |p| p == 50, |_| None, &facts(focus, focus_cg, &[20, 30]), |_| false)
        };
        // A shared .service holding the worker AND an editor window: never.
        let aff = affected_set(&[10, 11], &[(svc.clone(), Some(vec![10, 20]))]);
        assert_eq!(aff.pids, [10, 11, 20].into_iter().collect());
        assert_eq!(veto(&aff, FocusState::Window(30), None), Some("shares a scope with another app's window"));
        // Same, and the editor has the focus.
        assert_eq!(veto(&aff, FocusState::Window(20), None), Some("holds the focused window"));
        // Unreadable cgroup.procs: unsafe.
        let aff = affected_set(&[10, 11], &[(svc.clone(), None)]);
        assert!(!aff.complete);
        assert_eq!(veto(&aff, FocusState::Empty, None), Some("scope membership unreadable"));
        // Every scope of a multi-scope family is checked, not just the first.
        let aff = affected_set(&[10, 11], &[(other.clone(), Some(vec![10])), (svc.clone(), Some(vec![11, 40]))]);
        assert_eq!(veto(&aff, FocusState::Empty, None), Some("holds a protected process"));
        // A shell process by executable (renamed comm) is protected too.
        let aff = affected_set(&[10, 11], &[(svc.clone(), Some(vec![11, 50]))]);
        assert_eq!(veto(&aff, FocusState::Empty, None), Some("holds a protected process"));
        let aff = affected_set(&[10, 11], &[(other.clone(), Some(vec![10])), (svc.clone(), Some(vec![11]))]);
        assert_eq!(veto(&aff, FocusState::Window(30), Some(&svc)), Some("holds the focused scope"));
        // The focused window lives in a SUB-cgroup of a scope we would freeze.
        assert_eq!(veto(&aff, FocusState::Window(30), Some(&format!("{svc}/sub"))), Some("holds the focused scope"));
        assert_eq!(veto(&aff, FocusState::Window(30), Some(&format!("{svc}x"))), None);
        assert_eq!(veto(&aff, FocusState::Window(30), None), None);
        assert_eq!(veto(&aff, FocusState::Empty, None), None);
        // IPC failure: nothing is frozen automatically.
        assert_eq!(veto(&aff, FocusState::Unknown, None), Some("focus unknown"));
        let mut f = facts(FocusState::Empty, None, &[]);
        f.windowed = None;
        assert_eq!(candidate_veto("worker", &aff, comms(&names), |_| false, |_| None, &f, |_| false), Some("windows unknown"));
        // Anything already frozen or marked.
        let mut f = facts(FocusState::Empty, None, &[20, 30]);
        f.marked_pids = vec![11];
        assert_eq!(candidate_veto("worker", &aff, comms(&names), |_| false, |_| None, &f, |_| false), Some("already frozen"));
        let f = facts(FocusState::Empty, None, &[20, 30]);
        assert_eq!(candidate_veto("worker", &aff, comms(&names), |_| false, |_| None, &f, |cg| cg == svc), Some("already frozen"));
    }

    #[test]
    fn scope_membership_covers_every_sub_cgroup() {
        let root = super::user_root();
        let app = format!("{root}/app.slice/app-x-1.scope");
        let sub = format!("{app}/helper");
        let deep = format!("{sub}/deeper");
        let kids = |cg: &str| -> Option<Vec<String>> {
            Some(match cg {
                c if c == app => vec!["helper".to_string()],
                c if c == sub => vec!["deeper".to_string()],
                _ => vec![],
            })
        };
        let procs = |cg: &str| -> Option<Vec<u64>> {
            Some(match cg {
                c if c == app => vec![10, 11],
                c if c == sub => vec![12],
                c if c == deep => vec![40], // pipewire, two levels down
                _ => vec![],
            })
        };
        let all = tree_procs(&app, kids, procs).unwrap();
        assert_eq!(all, vec![10, 11, 12, 40]);
        // The protected child below the scope makes the whole scope unsafe.
        let names = [(10, "x"), (11, "x"), (12, "x"), (40, "pipewire")];
        let comms_of: Vec<String> = all.iter().map(|p| comms(&names)(*p)).collect();
        assert!(!super::scope_safe_pure(&app, "app-x-1.scope", &comms_of));
        // ANY unreadable membership (here the sub-cgroup) is None: unsafe.
        let flaky = |cg: &str| -> Option<Vec<u64>> { if cg == sub { None } else { procs(cg) } };
        assert_eq!(tree_procs(&app, kids, flaky), None);
        let no_list = |cg: &str| -> Option<Vec<String>> { if cg == sub { None } else { kids(cg) } };
        assert_eq!(tree_procs(&app, no_list, procs), None);
        // Unbounded trees are refused.
        let endless = |_: &str| -> Option<Vec<String>> { Some(vec!["a".to_string()]) };
        assert_eq!(tree_procs(&app, endless, |_| Some(vec![])), None);
        let f = facts(FocusState::Empty, None, &[]);
        let aff = affected_set(&[10], &[(app.clone(), tree_procs(&app, kids, procs))]);
        assert_eq!(candidate_veto("x", &aff, comms(&names), |_| false, |_| None, &f, |_| false), Some("holds a protected process"));
    }

    #[test]
    fn final_veto_reruns_on_fresh_facts_after_the_anr_ipc() {
        let root = super::user_root();
        let app = format!("{root}/app.slice/app-x-1.scope");
        let scopes = vec![(app.clone(), "app-x-1.scope".to_string())];
        let names = [(10, "x"), (11, "x"), (30, "other")];
        let members = |_: &str| Some(vec![10, 11]);
        let run = |f: &VetoFacts, safe: bool| {
            final_veto("x", &[10], &scopes, f, |_, _| safe, members, comms(&names), |_| false, |_| None, |_| false)
        };
        // Before the IPC the focus was elsewhere: fine.
        assert_eq!(run(&facts(FocusState::Window(30), None, &[10, 30]), true), None);
        // During the IPC the user focused the candidate: abort.
        assert_eq!(run(&facts(FocusState::Window(11), None, &[10, 30]), true), Some("holds the focused window"));
        assert_eq!(run(&facts(FocusState::Unknown, None, &[10, 30]), true), Some("focus unknown"));
        // A protected process joined the scope meanwhile.
        assert_eq!(run(&facts(FocusState::Empty, None, &[]), false), Some("scope no longer safe to freeze"));
        // Membership now unreadable.
        let f = facts(FocusState::Empty, None, &[]);
        assert_eq!(
            final_veto("x", &[10], &scopes, &f, |_, _| true, |_| None, comms(&names), |_| false, |_| None, |_| false),
            Some("scope membership unreadable")
        );
        // Frozen by someone else meanwhile.
        let mut f = facts(FocusState::Empty, None, &[]);
        f.marked_scopes = vec![app.clone()];
        assert_eq!(run(&f, true), Some("already frozen"));
    }

    #[derive(Default)]
    struct FakeOps {
        freeze_ok: BTreeMap<String, bool>,
        members: BTreeMap<String, Vec<u64>>,
        /// frozen.json cannot be written.
        persist_fails: bool,
        gen: u64,
        log: Vec<String>,
    }

    impl FreezeOps for FakeOps {
        fn set_frozen(&mut self, cg: &str, on: bool) -> bool {
            self.log.push(format!("{} {cg}", if on { "freeze" } else { "thaw" }));
            !on || *self.freeze_ok.get(cg).unwrap_or(&true)
        }
        fn mark_scope(&mut self, cg: &str) -> Option<u64> {
            self.log.push(format!("mark {cg}"));
            if self.persist_fails {
                None
            } else {
                self.gen += 1;
                Some(self.gen)
            }
        }
        fn members(&mut self, cg: &str) -> Vec<u64> {
            self.members.get(cg).cloned().unwrap_or_default()
        }
        fn stop(&mut self, pid: u64, _: &str) -> Option<u64> {
            self.log.push(format!("stop {pid}"));
            Some(pid * 10)
        }
        fn cont(&mut self, pid: u64, st: u64) -> bool {
            self.log.push(format!("cont {pid}:{st}"));
            true
        }
        fn mark_pid(&mut self, pid: u64, _: u64) -> Option<u64> {
            self.log.push(format!("markpid {pid}"));
            if self.persist_fails {
                None
            } else {
                self.gen += 1;
                Some(self.gen)
            }
        }
        fn drain_and_squeeze(&mut self, cg: &str, _: std::time::Instant) {
            self.log.push(format!("drain {cg}"));
        }
    }

    #[test]
    fn failed_freeze_neither_drains_nor_hides_members_from_sigstop() {
        let root = super::user_root();
        let (a, b) = (format!("{root}/app.slice/a.scope"), format!("{root}/app.slice/b.scope"));
        let mut ops = FakeOps::default();
        ops.freeze_ok.insert(b.clone(), false);
        ops.members.insert(a.clone(), vec![1]);
        ops.members.insert(b.clone(), vec![2]);
        let m = freeze_members(&mut ops, "app", || {
            Some((vec![1, 2, 3], vec![(a.clone(), "a.scope".into()), (b.clone(), "b.scope".into())]))
        });
        assert_eq!(m.scopes, vec![a.clone()]);
        assert_eq!(m.pids, vec![(2, 20), (3, 30)], "b's member falls back to SIGSTOP");
        assert_eq!(
            ops.log,
            vec![
                format!("freeze {a}"),
                format!("mark {a}"),
                format!("freeze {b}"),
                "stop 2".into(),
                "markpid 2".into(),
                "stop 3".into(),
                "markpid 3".into(),
                format!("drain {a}")
            ]
        );
        // prepare() refusing (pid changed): nothing at all.
        let mut ops = FakeOps::default();
        let m = freeze_members(&mut ops, "app", || None);
        assert_eq!((m, ops.log.len()), (Marker::default(), 0));
    }

    #[test]
    fn unrecorded_freezes_and_stops_are_rolled_back() {
        let root = super::user_root();
        let a = format!("{root}/app.slice/a.scope");
        let mut ops = FakeOps { persist_fails: true, ..Default::default() };
        ops.members.insert(a.clone(), vec![1]);
        let m = freeze_members(&mut ops, "app", || Some((vec![1, 2], vec![(a.clone(), "a.scope".into())])));
        assert_eq!(m, Marker::default(), "nothing frozen without a record");
        assert_eq!(
            ops.log,
            vec![
                format!("freeze {a}"),
                format!("mark {a}"),
                format!("thaw {a}"),
                "stop 1".into(),
                "markpid 1".into(),
                "cont 1:10".into(),
                "stop 2".into(),
                "markpid 2".into(),
                "cont 2:20".into(),
            ],
            "the scope is thawed back and every stopped pid resumed; nothing is drained"
        );
    }

    /// Hold state.lock of this test thread's private runtime dir from
    /// another descriptor (exactly what another process would do).
    fn hold_state_lock() -> std::os::fd::OwnedFd {
        let d = crate::safefs::runtime().unwrap();
        super::lock_wait(&d, "state.lock", std::time::Duration::from_secs(1)).unwrap()
    }

    #[test]
    fn lock_contention_aborts_instead_of_running_unlocked() {
        let held = hold_state_lock();
        let t0 = std::time::Instant::now();
        assert!(super::state_lock().is_none(), "no lock within LOCK_WAIT: None");
        assert!(t0.elapsed() >= super::LOCK_WAIT);
        let mut ran = false;
        assert!(super::marker_update(|_| ran = true).is_none());
        assert!(!ran, "the transition never runs unlocked");
        assert!(!super::marker_add_pid(4242, 1));
        // A freeze does nothing at all: prepare (ANR) never runs.
        let mut ops = FakeOps::default();
        let mut prepared = false;
        let m = freeze_members(&mut ops, "app", || {
            prepared = true;
            Some((vec![1], vec![]))
        });
        assert!(!prepared && ops.log.is_empty() && m == Marker::default());
        drop(held);
        let g = super::state_lock();
        assert!(g.is_some());
        drop(g);
        assert!(super::marker_add_pid(4242, 1));
        assert_eq!(super::marker_read().pids, vec![(4242, 1)]);
        assert!(super::marker_remove(4242));
    }

    #[test]
    fn freeze_squeeze_keeps_and_restores_the_users_memory_high() {
        let root = super::user_root();
        let cg = format!("{root}/app.slice/a.scope");
        let floor = 48 * 1024 * 1024;
        let mut m = Marker { scopes: vec![cg.clone()], ..Default::default() };
        // A finite user limit (1 GiB) is recorded before our write...
        assert_eq!(squeeze_record(&mut m, &cg, Some("1073741824"), floor), Some(floor));
        assert_eq!(m.high.get(&cg), Some(&("1073741824".to_string(), floor)));
        // ...a second squeeze keeps the FIRST original...
        assert_eq!(squeeze_record(&mut m, &cg, Some(&floor.to_string()), floor), Some(floor));
        assert_eq!(m.high.get(&cg).unwrap().0, "1073741824");
        // ...and the thaw writes it back while our value is still there.
        let rec = m.high.get(&cg).cloned();
        assert_eq!(high_restore_value(Some(&floor.to_string()), rec.as_ref(), false, floor).as_deref(), Some("1073741824"));
        // Someone changed it since: theirs, untouched.
        assert_eq!(high_restore_value(Some("2147483648"), rec.as_ref(), false, floor), None);
        // Original unreadable, or already tighter, or scope not ours: no squeeze.
        let mut m2 = Marker { scopes: vec![cg.clone()], ..Default::default() };
        assert_eq!(squeeze_record(&mut m2, &cg, None, floor), None);
        assert_eq!(squeeze_record(&mut m2, &cg, Some("1048576"), floor), None);
        assert_eq!(squeeze_record(&mut Marker::default(), &cg, Some("max"), floor), None);
        // "max" original; legacy v1 marker wrote a variable clamp(cur/4, 96M, 512M)
        // without recording the original, so ambiguous v1 limits are preserved
        // (never guessing "max" on a 48 MiB user limit or 256 MiB old squeeze).
        assert_eq!(squeeze_record(&mut m2, &cg, Some("max"), floor), Some(floor));
        assert_eq!(high_restore_value(Some(&floor.to_string()), None, true, floor), None);
        assert_eq!(high_restore_value(Some(&(256 * 1024 * 1024u64).to_string()), None, true, floor), None);
        // A v2 scope without a record was never touched: never "max".
        assert_eq!(high_restore_value(Some(&floor.to_string()), None, false, floor), None);
        assert_eq!(super::align_high(floor + 4096), floor);
        // The record survives a marker round trip, and is dropped with its scope.
        let back = super::marker_parse(&super::marker_json(&m));
        assert_eq!(back, m);
        let legacy = super::marker_parse(&crate::json::from_str(&format!(r#"{{"pids":[[5,6]],"scopes":["{cg}"]}}"#)).unwrap());
        assert_eq!((legacy.pids.clone(), legacy.high.len(), legacy.legacy.clone()), (vec![(5, 6)], 0, vec![cg.clone()]));
        // A v1 scope keeps its legacy status across a rewrite.
        assert_eq!(super::marker_parse(&super::marker_json(&legacy)), legacy);
        let orphan = format!(r#"{{"pids":[],"scopes":[],"high":{{"{cg}":{{"orig":"max","wrote":1}}}}}}"#);
        assert!(super::marker_parse(&crate::json::from_str(&orphan).unwrap()).high.is_empty());
        let bad = format!(r#"{{"scopes":["{cg}"],"high":{{"{cg}":{{"orig":"1;rm","wrote":1}}}}}}"#);
        assert!(super::marker_parse(&crate::json::from_str(&bad).unwrap()).high.is_empty());
    }

    #[test]
    fn memory_high_ownership_is_explicit() {
        let root = super::user_root();
        let cg = format!("{root}/app.slice/a.scope");
        let floor = 48 * 1024 * 1024;
        let fs = floor.to_string();
        // The limit is already at (or below) the target: untouched, and NO
        // ownership record, so the thaw never writes anything back.
        for cur in [fs.as_str(), "1048576"] {
            let mut m = Marker { scopes: vec![cg.clone()], ..Default::default() };
            assert_eq!(squeeze_record(&mut m, &cg, Some(cur), floor), None, "{cur}");
            assert!(m.high.is_empty());
            assert_eq!(high_plan(Some(true), Some(cur), m.high.get(&cg), false, floor), HighPlan::Done);
        }
        // We lowered it: recorded (orig, wrote); the thaw restores orig while
        // our value is still live, and leaves someone else's change alone.
        let mut m = Marker { scopes: vec![cg.clone()], ..Default::default() };
        assert_eq!(squeeze_record(&mut m, &cg, Some("max"), floor), Some(floor));
        let rec = m.high.get(&cg).cloned();
        assert_eq!(high_plan(Some(true), Some(&fs), rec.as_ref(), false, floor), HighPlan::Write("max".into()));
        assert_eq!(high_plan(Some(true), Some("999"), rec.as_ref(), false, floor), HighPlan::Done);
        // Gone, or unreadable.
        assert_eq!(high_plan(Some(false), None, rec.as_ref(), false, floor), HighPlan::Done);
        assert_eq!(high_plan(None, None, rec.as_ref(), false, floor), HighPlan::Fail);
        assert_eq!(high_plan(Some(true), None, rec.as_ref(), false, floor), HighPlan::Fail);
        // v2 file (has "high") without an entry: never touched, never "max".
        let v2 = super::marker_parse(&crate::json::from_str(&format!(r#"{{"pids":[],"scopes":["{cg}"],"high":{{}}}}"#)).unwrap());
        assert!(v2.legacy.is_empty() && v2.high.is_empty());
        assert_eq!(high_plan(Some(true), Some(&fs), v2.high.get(&cg), v2.legacy.contains(&cg), floor), HighPlan::Done);
        // Legacy v1 file (no "high" key): previous engine wrote clamp(cur/4, 96M, 512M),
        // so both a 256 MiB old squeeze and a 48 MiB user limit are ambiguous and preserved.
        let v1 = super::marker_parse(&crate::json::from_str(&format!(r#"{{"pids":[],"scopes":["{cg}"]}}"#)).unwrap());
        let old_256 = (256 * 1024 * 1024u64).to_string();
        assert_eq!(
            high_plan(Some(true), Some(&fs), v1.high.get(&cg), v1.legacy.contains(&cg), floor),
            HighPlan::AmbiguousLegacy(fs.clone())
        );
        assert_eq!(
            high_plan(Some(true), Some(&old_256), v1.high.get(&cg), v1.legacy.contains(&cg), floor),
            HighPlan::AmbiguousLegacy(old_256)
        );
        assert_eq!(high_plan(Some(true), Some("max"), None, true, floor), HighPlan::Done);
    }

    #[test]
    fn unreadable_markers_capacity_recheck_and_resume_generation() {
        let root = super::user_root();
        let parent = format!("{root}/app.slice/app-parent.scope");
        let child = format!("{parent}/sub.scope");
        // H5/H8: corrupt/unreadable frozen.json aborts writes & reports NOT empty.
        let rt = super::runtime().unwrap();
        rt.write_atomic(super::MARKER, b"{not valid json").unwrap();
        assert!(super::marker_load().is_none());
        assert!(!super::nothing_frozen());
        assert!(!super::marker_add_pid(999, 1));
        assert!(rt.read_string(super::MARKER).unwrap().starts_with("{not valid"));
        let _ = rt.remove(super::MARKER);
        // H5: capacity enforced before accepting 4097th entry.
        let mut full = Marker::default();
        for i in 0..super::MARKER_CAP as u64 {
            full.pids.push((10_000 + i, 1));
            full.scopes.push(format!("{root}/app.slice/s-{i}.scope"));
        }
        assert!(super::marker_write(&full));
        assert!(!super::marker_add_pid(99_999, 1));
        assert!(!super::marker_add_scope(&format!("{root}/app.slice/s-extra.scope")));
        let _ = rt.remove(super::MARKER);
        // M9: SIGSTOP landing between stat1 (S) and status (State: T or stat2: T).
        let stat = |st: char| format!("9 (a) {st} 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1");
        let status_t = "Name:\ta\nState:\tT (stopped)\nSigPnd:\t0000000000000000\nShdPnd:\t0000000000000000\n";
        let status_s = "Name:\ta\nState:\tS (sleeping)\nSigPnd:\t0000000000000000\nShdPnd:\t0000000000000000\n";
        assert_eq!(super::classify_pid_pair(Some(&stat('S')), false, Some(status_t), Some(&stat('S')), 777), Seen::Stopped);
        assert_eq!(super::classify_pid_pair(Some(&stat('S')), false, Some(status_s), Some(&stat('T')), 777), Seen::Stopped);
        assert_eq!(super::classify_pid_pair(Some(&stat('S')), false, Some(status_s), Some(&stat('S')), 777), Seen::Running);
        // H8: resume_owned intersects with fresh marker and checks pause generation.
        let mut owned = Marker {
            scopes: vec![parent.clone()],
            pids: vec![(55, 7)],
            scope_gen: BTreeMap::from([(parent.clone(), 1)]),
            pid_gen: BTreeMap::from([(55, 2)]),
            ..Default::default()
        };
        let touched = std::cell::RefCell::new(Vec::new());
        // Empty current marker: nothing touched!
        let (sc, pd) = super::resume_owned(
            &mut owned.clone(),
            &Marker::default(),
            |cg| { touched.borrow_mut().push(cg.to_string()); true },
            |p, _| { touched.borrow_mut().push(p.to_string()); true },
        );
        assert!(sc.is_empty() && pd.is_empty() && touched.borrow().is_empty());
        // Manual re-freeze bumped generation (1 -> 3): auto-resume leaves it alone!
        let refrozen = Marker {
            scopes: vec![parent.clone()],
            pids: vec![(55, 7)],
            scope_gen: BTreeMap::from([(parent.clone(), 3)]),
            pid_gen: BTreeMap::from([(55, 2)]),
            ..Default::default()
        };
        let (sc, pd) = super::resume_owned(&mut owned, &refrozen, |cg| { touched.borrow_mut().push(cg.to_string()); true }, |_, _| true);
        assert!(sc.is_empty() && pd == vec![(55, 7)] && touched.borrow().is_empty());
        // H2: ancestor/descendant scope overlap, SIGSTOP pid inside a marked scope's subgroup,
        // and >1024 clients in all_client_pids_from.
        let mut f = facts(FocusState::Empty, None, &[]);
        f.marked_scopes = vec![child.clone()];
        let aff = affected_set(&[10], &[(parent.clone(), Some(vec![10]))]);
        assert_eq!(candidate_veto("x", &aff, comms(&[(10, "x")]), |_| false, |_| None, &f, |_| false), Some("already frozen"));
        // Windowed PID selected for SIGSTOP (no candidate scope) living inside marked parent/worker.
        let mut f_sub = facts(FocusState::Empty, None, &[10]);
        f_sub.marked_scopes = vec![parent.clone()];
        let aff_pid = affected_set(&[10], &[]);
        assert_eq!(
            candidate_veto("x", &aff_pid, comms(&[(10, "x")]), |_| false, |_| Some(child.clone()), &f_sub, |_| false),
            Some("already frozen")
        );
        // H5/H8: structurally corrupt or referentially broken JSON objects must fail marker_parse_strict.
        let dangling_scope = format!(
            r#"{{"pids":[],"high":{{"{parent}":{{"orig":"max","wrote":1}}}},"scope_gen":{{"{parent}":1}}}}"#
        );
        let orphan_scope = format!(
            r#"{{"pids":[],"scopes":[],"high":{{"{parent}":{{"orig":"max","wrote":1}}}},"scope_gen":{{"{parent}":1}}}}"#
        );
        for bad in [
            r#"{"pids":{"bad":1},"scopes":{"bad":1}}"#,
            r#"{"pids":["oops"],"scopes":[]}"#,
            r#"{"pids":[],"scopes":[123]}"#,
            r#"{"pids":[],"scopes":[],"high":[]}"#,
            r#"{"pids":[]}"#,
            r#"{"scopes":[]}"#,
            dangling_scope.as_str(),
            orphan_scope.as_str(),
        ] {
            let v = crate::json::from_str(bad).unwrap();
            assert!(super::marker_parse_strict(&v).is_none(), "{bad}");
        }
        // H1: read_kernel_exact rejects files exceeding cap instead of silently truncating.
        let tmp_dir = temp_runtime();
        let over_path = format!("{tmp_dir}/cmdline");
        std::fs::write(&over_path, vec![b'x'; 128]).unwrap();
        assert!(crate::safefs::read_kernel_exact(&over_path, 128).is_some());
        assert!(crate::safefs::read_kernel_exact(&over_path, 127).is_none());
        let _ = std::fs::remove_file(&over_path);
        let _ = std::fs::remove_dir(&tmp_dir);
        // H5: oversized serialized marker (> READ_CAP) is rejected by marker_write.
        let mut huge = Marker::default();
        let pad = "a".repeat(380);
        for i in 0..2600usize {
            huge.scopes.push(format!("{root}/app.slice/s-{i:04}-{pad}.scope"));
        }
        assert!(super::marker_json(&huge).to_string().len() as u64 > crate::safefs::READ_CAP);
        assert!(!super::marker_write(&huge));
        // H7/M11: pid_fully_stopped_stat requires actual T/t state (not S with pending SIGSTOP).
        let stat_s = "9 (a b) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1";
        let stat_t = "9 (a b) T 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1";
        assert!(!super::pid_fully_stopped_stat(Some(stat_s), 777));
        assert!(super::pid_fully_stopped_stat(Some(stat_t), 777));
        assert!(!super::pid_fully_stopped_stat(Some(stat_t), 778));
        let mut many = Vec::new();
        for i in 1..=1100u64 {
            many.push(json!({"mapped": true, "pid": i}));
        }
        let pids = super::all_client_pids_from(&super::Value::Array(many)).unwrap();
        assert_eq!(pids.len(), 1100);
        assert!(pids.contains(&1100));
        // M15: partial focus reply {"class":"app"} is Unknown, not Empty.
        assert_eq!(super::parse_focus(Some(&json!({"class": "app"}))), FocusState::Unknown);
        assert_eq!(super::parse_focus(Some(&json!({}))), FocusState::Empty);
        assert_eq!(super::parse_focus(Some(&json!({"address": "", "pid": 0}))), FocusState::Empty);
    }

    #[test]
    fn pending_sigstop_and_unreadable_pids_are_kept() {
        let stat = |st: char| format!("9 (a b) {st} 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1");
        let status = |pnd: &str, shd: &str| format!("Name:\tx\nSigPnd:\t{pnd}\nShdPnd:\t{shd}\n");
        let none = status("0000000000000000", "0000000000000000");
        let stop_pnd = status("0000000000040000", "0000000000000000");
        let stop_shd = status("0000000000000000", "0000000000040000");
        assert_eq!(classify_pid(Some(&stat('S')), false, Some(&none), 777), Seen::Running);
        // SIGSTOP sent but not acted on yet: about to stop, never pruned.
        assert_eq!(classify_pid(Some(&stat('S')), false, Some(&stop_pnd), 777), Seen::Stopped);
        assert_eq!(classify_pid(Some(&stat('R')), false, Some(&stop_shd), 777), Seen::Stopped);
        assert_eq!(classify_pid(Some(&stat('T')), false, None, 777), Seen::Stopped);
        assert_eq!(classify_pid(Some(&stat('t')), false, None, 777), Seen::Stopped);
        // Other pending signals (SIGTERM = bit 14) are not a stop.
        assert_eq!(classify_pid(Some(&stat('S')), false, Some(&status("0000000000004000", "0")), 777), Seen::Running);
        // Unreadable stat or status (but the process exists): Unknown.
        assert_eq!(classify_pid(None, false, None, 777), Seen::Unknown);
        assert_eq!(classify_pid(Some(&stat('S')), false, None, 777), Seen::Unknown);
        assert_eq!(classify_pid(None, true, None, 777), Seen::Gone);
        assert_eq!(classify_pid(Some(&stat('S')), false, Some(&none), 778), Seen::Gone, "reused pid");
        assert_eq!(classify_pid(Some(&stat('Z')), false, Some(&none), 777), Seen::Gone);
        // Reconciliation keeps a pid whose SIGSTOP is still pending.
        let m = Marker { pids: vec![(9, 777)], ..Default::default() };
        let (next, _) = reconcile_pure(&m, |_| Seen::Stopped, |_, st| classify_pid(Some(&stat('S')), false, Some(&stop_pnd), st));
        assert_eq!(next.pids, vec![(9, 777)]);
    }

    #[test]
    fn auto_pause_prune_keeps_unknown_entries() {
        let root = super::user_root();
        let (a, b, c) = (
            format!("{root}/app.slice/a.scope"),
            format!("{root}/app.slice/b.scope"),
            format!("{root}/app.slice/c.scope"),
        );
        let marker = Marker { pids: vec![(1, 1), (2, 2), (3, 3)], scopes: vec![a.clone(), b.clone(), c.clone()], ..Default::default() };
        let mut owned = marker.clone();
        let seen_scope = |cg: &str| if cg == a { Seen::Stopped } else if cg == b { Seen::Unknown } else { Seen::Running };
        let seen_pid = |p: u64, _: u64| [Seen::Stopped, Seen::Unknown, Seen::Gone][p as usize - 1];
        assert!(prune_owned(&mut owned, Some(&marker), seen_scope, seen_pid));
        assert_eq!(owned.scopes, vec![a.clone(), b.clone()], "Active and Unknown stay");
        assert_eq!(owned.pids, vec![(1, 1), (2, 2)]);
        // frozen.json unreadable: nothing is forgotten.
        let mut kept = marker.clone();
        assert!(prune_owned(&mut kept, None, |_| Seen::Running, |_, _| Seen::Gone));
        assert_eq!(kept, marker);
        // Only Unknown left: still an active auto-pause (stays in the list).
        let mut only = Marker { scopes: vec![b.clone()], ..Default::default() };
        assert!(prune_owned(&mut only, Some(&marker), seen_scope, seen_pid));
        // Entries that left frozen.json (thawed elsewhere) are Cleared.
        let mut gone = Marker { scopes: vec![a.clone()], ..Default::default() };
        assert!(!prune_owned(&mut gone, Some(&Marker::default()), seen_scope, seen_pid));
    }

    #[test]
    fn veil_targets_must_be_live_frozen() {
        let root = super::user_root();
        let (a, b) = (format!("{root}/app.slice/a.scope"), format!("{root}/app.slice/b.scope"));
        let m = Marker { pids: vec![(5, 50), (6, 60)], scopes: vec![a.clone(), b.clone()], ..Default::default() };
        let wins: Vec<(u64, String)> =
            vec![(5, "0x5".into()), (6, "0x6".into()), (7, "0x7".into()), (8, "0x8".into()), (9, "0x9".into())];
        let cg_of = |p: u64| match p {
            7 => Some(a.clone()),
            8 => Some(format!("{b}/sub")),
            9 => Some(format!("{a}x")),
            _ => None,
        };
        // pid 6 was resumed externally; scope b was thawed externally.
        let got = frozen_addrs_pure(&wins, &m, |p, _| p == 5, cg_of, |cg| cg == a);
        assert_eq!(got.into_iter().collect::<Vec<_>>(), vec!["0x5".to_string(), "0x7".to_string()]);
        // Both live: the window in b's SUB-cgroup counts too.
        let got = frozen_addrs_pure(&wins, &m, |_, _| true, cg_of, |_| true);
        assert_eq!(got.len(), 4);
        assert!(!got.contains("0x9"));
    }

    #[test]
    fn thaw_of_a_vanished_scope_is_confirmed() {
        let root = super::user_root();
        let cg = format!("{root}/app.slice/never-existed-{:x}.scope", crate::sys::random_u64());
        assert!(super::scope_is_thawed(&cg));
        assert!(super::thaw_scope_confirmed(&cg, &Marker::default()));
    }

    #[test]
    fn reconcile_prunes_vanished_and_resumed_entries() {
        let root = super::user_root();
        let (gone, thawed, frozen, flaky) = (
            format!("{root}/app.slice/gone.scope"),
            format!("{root}/app.slice/thawed.scope"),
            format!("{root}/app.slice/frozen.scope"),
            format!("{root}/app.slice/flaky.scope"),
        );
        let mut m = Marker {
            pids: vec![(1, 1), (2, 2), (3, 3), (4, 4)],
            scopes: vec![gone.clone(), thawed.clone(), frozen.clone(), flaky.clone()],
            ..Default::default()
        };
        m.high.insert(thawed.clone(), ("max".into(), 1));
        m.high.insert(frozen.clone(), ("max".into(), 1));
        let (next, resumed) = reconcile_pure(
            &m,
            |cg| match cg {
                c if c == gone => Seen::Gone,
                c if c == thawed => Seen::Running,
                c if c == frozen => Seen::Stopped,
                _ => Seen::Unknown,
            },
            |p, _| [Seen::Gone, Seen::Running, Seen::Stopped, Seen::Unknown][p as usize - 1],
        );
        assert_eq!(next.scopes, vec![frozen.clone(), flaky.clone()]);
        assert_eq!(next.pids, vec![(3, 3), (4, 4)]);
        assert_eq!(next.high.keys().cloned().collect::<Vec<_>>(), vec![frozen]);
        assert_eq!(resumed, vec![thawed]);
        assert_eq!(super::parse_state_start("9 (a b) T 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 1"), Some(('T', Some(777))));
    }

    #[test]
    fn shutdown_keeps_what_did_not_thaw_and_the_anr_dialog_off() {
        let root = super::user_root();
        let (ok, stuck) = (format!("{root}/app.slice/ok.scope"), format!("{root}/app.slice/stuck.scope"));
        let m = Marker { pids: vec![(10, 1), (11, 1)], scopes: vec![ok.clone(), stuck.clone()], ..Default::default() };
        let (scopes, pids) = release_marked(&m, |cg| cg == ok, |p, _| p == 10);
        assert_eq!((scopes.clone(), pids.clone()), (vec![ok.clone()], vec![(10, 1)]));
        let mut left = m.clone();
        left.scopes.retain(|c| !scopes.contains(c));
        left.pids.retain(|p| !pids.contains(p));
        assert_eq!((left.scopes.clone(), left.pids.clone()), (vec![stuck], vec![(11, 1)]));
        assert!(!AnrRelease::decide(&left), "ANR stays off while anything is still frozen");
        let (s2, p2) = release_marked(&left, |_| true, |_, _| true);
        left.scopes.retain(|c| !s2.contains(c));
        left.pids.retain(|p| !p2.contains(p));
        assert!(AnrRelease::decide(&left));
    }

    fn temp_runtime() -> String {
        use std::os::unix::fs::DirBuilderExt;
        let base = std::env::temp_dir().join(format!("tm-lock-test-{:016x}", crate::sys::random_u64()));
        std::fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
        base.to_string_lossy().into_owned()
    }

    #[test]
    fn state_lock_serializes_transitions_across_holders() {
        let base = temp_runtime();
        let d = crate::safefs::private_dir(&base).unwrap();
        // Contention: a second holder waits, then times out.
        let held = super::lock_wait(&d, "state.lock", std::time::Duration::from_secs(1)).unwrap();
        let t0 = std::time::Instant::now();
        assert!(super::lock_wait(&d, "state.lock", std::time::Duration::from_millis(150)).is_none());
        assert!(t0.elapsed() >= std::time::Duration::from_millis(150));
        drop(held);
        assert!(super::lock_wait(&d, "state.lock", std::time::Duration::from_millis(150)).is_some());
        // Serialization: read-modify-write under the lock never loses an update.
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let base = base.clone();
                std::thread::spawn(move || {
                    let d = crate::safefs::private_dir(&base).unwrap();
                    for _ in 0..10 {
                        let _g = super::lock_wait(&d, "state.lock", std::time::Duration::from_secs(5)).unwrap();
                        let n: u64 = d.read_string("counter").and_then(|t| t.parse().ok()).unwrap_or(0);
                        std::thread::sleep(std::time::Duration::from_micros(200));
                        d.write_atomic("counter", (n + 1).to_string().as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(d.read_string("counter").as_deref(), Some("80"));
        // Only the files this test created, then the two empty directories
        // (never a recursive delete).
        for name in ["counter", "state.lock"] {
            let _ = d.remove(name);
        }
        drop(d);
        let _ = std::fs::remove_dir(format!("{base}/omarchy-task-manager"));
        let _ = std::fs::remove_dir(&base);
    }

    #[test]
    fn freeze_only_at_real_scarcity() {
        // The 2026-10-20 false positive: 17% avail, psi_full 45.8.
        assert!(!freeze_critical(17.0, 6.0, 45.8, 30.0));
        // Plenty free, any stall: never.
        assert!(!freeze_critical(55.8, 6.0, 90.0, 30.0));
        // Below the critical margin: always.
        assert!(freeze_critical(5.0, 6.0, 0.0, 30.0));
        // Close to it with a severe stall: yes; with a mild one: no.
        assert!(freeze_critical(8.0, 6.0, 35.0, 30.0));
        assert!(!freeze_critical(8.0, 6.0, 15.0, 30.0));

        // v0.9 ZRAM-aware watchdog gate:
        // Raw 8.5% avail (< 10% crit) with 6 GiB empty zram (eff 35%) and psi_full 0 -> NO false pause!
        assert!(!super::freeze_critical_v2(8.5, 35.0, 10.0, 0.0, 30.0, true, 6144, 16384));
        // Raw 8.5% avail with genuine sustained stall (psi_full >= 10) -> YES.
        assert!(super::freeze_critical_v2(8.5, 35.0, 10.0, 12.0, 30.0, true, 6144, 16384));
        // Raw 8.5% avail when capped zram is below max(total/20, min(512, total/8)) -> YES.
        assert!(super::freeze_critical_v2(8.5, 9.0, 10.0, 0.0, 30.0, true, 512, 16384));
        // Extreme raw emergency floor (< 5% on crit=10%) -> ALWAYS YES even if zram claims headroom.
        assert!(super::freeze_critical_v2(4.5, 30.0, 10.0, 0.0, 30.0, true, 6144, 16384));
        // Respects user watchMaxRam=98 (crit=2%): raw floor caps at crit (2%), never 4%.
        assert!(!super::freeze_critical_v2(3.0, 30.0, 2.0, 0.0, 30.0, true, 6144, 16384));
        // Without zram -> behaves like raw threshold.
        assert!(super::freeze_critical_v2(8.5, 8.5, 10.0, 0.0, 30.0, false, 0, 16384));
        // 2 GB Mac mini (`total_mb=1792`): min_zram_free scales down to 224 MiB (total/8),
        // so 98 MiB capped swappable triggers critical, while 300 MiB with healthy eff_pct passes.
        assert!(super::freeze_critical_v2(10.0, 20.0, 12.0, 0.0, 30.0, true, 98, 1792));
        assert!(!super::freeze_critical_v2(10.0, 20.0, 12.0, 0.0, 30.0, true, 300, 1792));
    }

    #[test]
    fn v098_swappable_anon_gpu_reclaim_and_zram_floor() {
        // M2 Pro real snapshot: Unevictable (1434944 kB) MUST NOT be subtracted from
        // Active(anon)+Inactive(anon), while session.slice with swap.max=0 IS subtracted.
        let m2_mi = "Active(anon):     155024 kB\nInactive(anon):  3357984 kB\nUnevictable:     1434944 kB\nGPUReclaim:            0 kB\n";
        let m2_sess = "anon 770654208\ninactive_anon 834404352\nactive_anon 19316736\nunevictable 968032256\n";
        // (155024 + 3357984 - (834404352+19316736)/1024) / 1024 = 2616 MiB.
        assert_eq!(super::swappable_anon_mb_from(m2_mi, Some("0\n"), Some(m2_sess)), 2616);
        // When session.slice allows swap (`max`), nothing is subtracted.
        assert_eq!(super::swappable_anon_mb_from(m2_mi, Some("max\n"), Some(m2_sess)), 3430);
        assert_eq!(super::gpu_reclaim_mb_from(m2_mi), 0);

        // XPS 13 real snapshot with GPUReclaim: 2181036 kB (2129 MiB).
        let xps_mi = "Active(anon):    2664136 kB\nInactive(anon):  1243092 kB\nUnevictable:       80688 kB\nGPUReclaim:      2181036 kB\n";
        assert_eq!(super::gpu_reclaim_mb_from(xps_mi), 2129);
        // Conservative GPUReclaim / 2 credit boosts eff_pct at PSI=0, drops to 0 at PSI>=10.
        let base_eff = super::effective_avail_pct_full(15549, 5424, 0, false, 0, 0.0, 2.0);
        let with_gpu = super::effective_avail_pct_full(15549, 5424, 0, false, 2129, 0.0, 2.0);
        assert!((with_gpu - base_eff - (2129.0 * 0.5 / 15549.0 * 100.0)).abs() < 0.05);
        let high_psi = super::effective_avail_pct_full(15549, 5424, 0, false, 2129, 10.0, 2.0);
        assert!((high_psi - base_eff).abs() < 0.01);

        // zram ratio floor + mm_stat fold (`same_pages` excluded, `mem_limit` caps free).
        assert!((super::zram_effective_ratio_from(80 * 1024 * 1024, 20 * 1024 * 1024) - 2.0).abs() < 0.001);
        assert!((super::zram_effective_ratio_from(512 * 1024 * 1024, 128 * 1024 * 1024) - 4.0).abs() < 0.001);
        // 600 MiB orig, 100 MiB same_pages (25600 * 4K), 125 MiB used, 256 MiB mem_limit ->
        // orig_eff=500 MiB -> ratio=4.0, limit_room=131 MiB < base_free=4096 MiB -> eff_free=131 MiB.
        let mm = format!(
            "{} 0 {} {} 0 25600 0 0",
            600u64 * 1024 * 1024,
            125u64 * 1024 * 1024,
            256u64 * 1024 * 1024
        );
        let (r_fold, free_fold) = super::zram_effective_ratio_and_free_from(&[&mm], 4096, 4096);
        assert!((r_fold - 4.0).abs() < 0.01);
        assert_eq!(free_fold, 131);

        // Missing session.slice (`None`) skips subtraction cleanly.
        assert_eq!(super::swappable_anon_mb_from(m2_mi, None, None), 3430);

        // 99% clamp in effective_avail_pct_full.
        assert_eq!(super::effective_avail_pct_full(1000, 980, 1000, true, 500, 0.0, 4.0), 99.0);

        // pressure_eval proves capped_zram_free (not raw zram_free) feeds freeze_critical_v2
        // and GPUReclaim lifts eff_pct above crit when zram alone wouldn't.
        let (_, _, crit_mini) = super::pressure_eval(1792, 161, 0.0, 0.0, 12.0, 30.0, true, 1600, 2.0, 98, 0);
        assert!(crit_mini); // raw zram_free=1600 > 224, but swappable_cap=98 < 224 -> critical!
        let (_, eff_gpu, crit_gpu) = super::pressure_eval(16000, 1360, 0.0, 0.0, 12.0, 30.0, true, 4000, 2.0, 820, 2000);
        assert!(eff_gpu > 12.0 && !crit_gpu);
    }

    #[test]
    fn v09_smart_resume_and_swap_pss() {
        // 1538 MB crit floor on 16384 MB; 2000 MB avail -> 462 MB headroom:
        // 962 MB t3code needs 1202 MB (doesn't fit); 285 MB gliff needs 356 MB (fits!).
        assert_eq!(super::pick_resume_index(&[962, 587, 285], 2000, 1538, 16384), Some(2));
        // Only 1700 MB avail (162 MB headroom) -> nothing fits (< 256 MB min).
        assert_eq!(super::pick_resume_index(&[962, 285], 1700, 1538, 16384), None);
        // Plenty of headroom -> picks smallest first.
        assert_eq!(super::pick_resume_index(&[962, 400, 700], 4000, 1538, 16384), Some(1));
        // Large 6 GB browser on 16 GB caps need at 25% RAM (4096 MB) so it can still resume.
        assert_eq!(super::pick_resume_index(&[6000], 6000, 1538, 16384), Some(0));

        let rollup = "Rss: 100000 kB\nPss: 50000 kB\nSwap: 325984 kB\nSwapPss: 94983 kB\n";
        assert_eq!(super::parse_smaps_rollup_swap_pss_kb(rollup), 94983);
        assert_eq!(super::parse_smaps_rollup_swap_pss_kb("Pss: 50000 kB\n"), 0);
    }

    #[test]
    fn smaps_rollup_pss_and_gpu_dedup() {
        // Real Apple Silicon (aurora) Chrome GPU process shape: smaps_rollup
        // skips VM_PFNMAP /dev/dri/* GEM mappings, while /proc/PID/status
        // counts them in RssShmem and VmRSS.
        let rollup = "\
00010000-fffff6734000 ---p 00000000 00:00 0                              [rollup]
Rss:              104400 kB
Pss:               59894 kB
Pss_Dirty:         41912 kB
Pss_Anon:          42672 kB
Pss_File:          16846 kB
Pss_Shmem:           376 kB
";
        assert_eq!(super::parse_smaps_rollup_pss_kb(rollup), Some(59894));
        assert_eq!(super::parse_smaps_rollup_pss_kb(""), None);
        assert_eq!(super::parse_smaps_rollup_pss_kb("Pss_Dirty:\t41912 kB\n"), None);

        let status = "Name:\tchrome\nVmRSS:\t487968 kB\nRssAnon:\t42736 kB\nRssFile:\t61152 kB\nRssShmem:\t384080 kB\nVmSwap:\t71504 kB\n";
        assert_eq!(super::parse_status_kb(status), (487968, 71504, 384080));
        assert_eq!(super::parse_status_kb("VmRSS:\t1200 kB\nVmSwap:\t0 kB\n"), (1200, 0, 0));

        // When smaps_rollup is readable, family_mem_kb_from sums PSS directly:
        // shared binaries are deduplicated and DRM VM_PFNMAP buffers are not in
        // PSS, so adding drm_kb afterwards does not double-count GPU memory.
        let drm_kb = 446 * 1024;
        let procs = vec![
            (Some(132 * 1024), 191 * 1024, 1024),
            (Some(497 * 1024), 559 * 1024, 8 * 1024),
            (Some(58 * 1024), 476 * 1024, 375 * 1024),
        ];
        assert_eq!(super::family_mem_kb_from(&procs, drm_kb), (132 + 497 + 58) * 1024);

        // Fallback when smaps_rollup is unreadable: subtract RssShmem overlap
        // capped at drm_kb so unified GPU buffers are still not double-counted.
        let fallback = vec![(None, 476 * 1024, 375 * 1024)];
        assert_eq!(super::family_mem_kb_from(&fallback, drm_kb), (476 - 375) * 1024);
        // Non-GPU shmem beyond drm_kb is preserved.
        let extra_shmem = vec![(None, 500 * 1024, 300 * 1024)];
        assert_eq!(super::family_mem_kb_from(&extra_shmem, 100 * 1024), 400 * 1024);

        // Shared DRM clients across pids are attributed to a single owner pid
        // so per-pid sums match the family total.
        let entries = vec![
            (100, "aurora:266".to_string(), 400 * 1024),
            (101, "aurora:266".to_string(), 420 * 1024),
            (102, "aurora:267".to_string(), 50 * 1024),
        ];
        let per_pid = super::drm_clients_to_per_pid(&entries);
        assert_eq!(per_pid.get(&100), Some(&(420 * 1024)));
        assert_eq!(per_pid.get(&101), None);
        assert_eq!(per_pid.get(&102), Some(&(50 * 1024)));
    }

    #[test]
    fn drm_fdinfo_parses_unified_gpu_memory_and_units() {
        let asahi = "pos:\t0\ndrm-driver:\tasahi\ndrm-client-id:\t42\ndrm-resident-memory:\t294912 KiB\ndrm-shared-memory:\t8192 KiB\n";
        assert_eq!(super::parse_drm_fdinfo(asahi), Some(("asahi:42".to_string(), 294912)));

        let amd = "drm-driver:\tamdgpu\ndrm-client-id:\t7\ndrm-resident-vram:\t128 MiB\ndrm-resident-gtt:\t64 MiB\n";
        assert_eq!(super::parse_drm_fdinfo(amd), Some(("amdgpu:7".to_string(), (128 + 64) * 1024)));

        let bytes = "drm-driver:\txe\ndrm-client-id:\t3\ndrm-resident-system:\t4194304 B\n";
        assert_eq!(super::parse_drm_fdinfo(bytes), Some(("xe:3".to_string(), 4096)));

        assert_eq!(super::parse_drm_fdinfo("pos:\t0\nflags:\t02000002\n"), None);
        assert_eq!(super::parse_drm_fdinfo("drm-driver:\tasahi\ndrm-resident-memory:\t1024 KiB\n"), None);
    }

    #[test]
    fn effective_avail_includes_zram_headroom_only_when_healthy() {
        // Without zram: equals base avail_pct.
        assert!((super::effective_avail_pct(16000, 4000, 7500, false, 0.0) - 25.0).abs() < 0.01);
        // With 7.5 GB free zram and 0 PSI: adds compressible headroom (min(3750, 4000) = 3750 -> 48.4%).
        let eff = super::effective_avail_pct(16000, 4000, 7500, true, 0.0);
        assert!(eff > 45.0 && eff < 55.0, "eff={eff}");
        // Under heavy PSI (>= 10): zram credit vanishes back to strict avail_pct.
        assert!((super::effective_avail_pct(16000, 4000, 7500, true, 12.0) - 25.0).abs() < 0.01);
        assert_eq!(super::effective_avail_pct(0, 0, 0, true, 0.0), 0.0);
        // zram_free_mb_from counts only zram devices and ignores disk swapfiles.
        let swaps = "Filename\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
                     /dev/zram0                      partition\t7864316\t\t1048576\t\t100\n\
                     /swap/swapfile                  file\t\t16777212\t0\t\t10\n";
        assert_eq!(super::zram_free_mb_from(swaps), (7864316 - 1048576) / 1024);
        let disk_only = "Filename\tType\tSize\tUsed\tPriority\n/swap/swapfile\tfile\t16777212\t0\t10\n";
        assert_eq!(super::zram_free_mb_from(disk_only), 0);
    }

    #[test]
    fn v05_zram_mm_stat_disk_swap_and_mem_rules() {
        let mm = "7864320000 3500000000 3774873600 0 3774873600 123 456 789\n";
        assert_eq!(super::parse_zram_mm_stat(mm), Some((7864320000, 3500000000, 3774873600)));
        assert_eq!(super::parse_zram_mm_stat("bad"), None);

        let swaps = "Filename\tType\tSize\tUsed\tPriority\n\
                     /dev/zram0\tpartition\t7864316\t7840000\t100\n\
                     /swap/swapfile\tfile\t16777212\t4404019\t10\n";
        assert_eq!(super::disk_swap_used_mb_from(swaps), 4404019 / 1024);

        // memRules validation rejects generic shells and invalid modes.
        let raw = json!({"chrome": "eager", "obsidian": "pin", "bash": "pin", "firefox": "bogus"});
        let clean = super::validate_mem_rules(&raw);
        assert_eq!(clean.get("chrome").map(String::as_str), Some("eager"));
        assert_eq!(clean.get("obsidian").map(String::as_str), Some("pin"));
        assert!(!clean.contains_key("bash"));
        assert!(!clean.contains_key("firefox"));
    }

    #[test]
    fn v08_statm_and_pss_cache_estimation() {
        let pid = std::process::id() as u64;
        assert!(super::page_size_kb() >= 4);
        let (rss_kb, shared_kb) = super::statm_kb(pid).expect("own statm readable");
        assert!(rss_kb > 0);
        assert!(shared_kb <= rss_kb);
        assert!(!super::is_kthread_statm(pid));

        let mut cache = super::PssCache {
            entries: std::collections::BTreeMap::new(),
            refreshes_left: 1,
            dirty: false,
            now_s: 100,
        };
        let est1 = cache.estimate_pss_kb(pid, true).expect("first estimate");
        assert!(est1 > 0);
        cache.refreshes_left = 0;
        let est2 = cache.estimate_pss_kb(pid, false).expect("cached estimate");
        assert!(est2 > 0);
        assert!(est1.abs_diff(est2) <= 4096, "est1={est1} est2={est2}");
        // CoW anonymous projection never oscillates back to full RSS.
        assert_eq!(super::PssCache::project_pss(200_000, 200_000, 11_000), 11_000);
        assert_eq!(super::PssCache::project_pss(205_000, 200_000, 11_000), 16_000);
        assert_eq!(super::PssCache::project_pss(180_000, 200_000, 11_000), 0);
        // Future timestamp (backward clock step) is treated as stale.
        assert!(!cache.entry_fresh(200, 100_000, 100_000));
        assert!(cache.entry_fresh(95, 100_000, 100_000));
    }
}
