//! Live App Parking ("Aparcar"): zero-modification freeze + zram reclaim + hide
//! to isolated Hyprland special workspaces (`special:tm-parked-<id>-<idx>`) with
//! pre-move window thumbnails in `$XDG_RUNTIME_DIR` tmpfs (`0600`) and bit-exact
//! same-boot restoration.
//!
//! Safety guarantees:
//! - Never modifies any target app, desktop file, or launch command.
//! - Operates strictly at the process's exact cgroup scope (never broad
//!   `comm_family` across unrelated Electron/browser profiles).
//! - Freezes the scope BEFORE moving tiled windows so Hyprland never makes the
//!   app render at a hidden workspace's full-screen size.
//! - Protects desktop clipboard (`Ctrl+V`) via pre-freeze snapshot + 30ms
//!   post-freeze probe + `wl-copy` re-host (or clear for password managers).
//! - Polite close (`park-close`) ALWAYS thaws first and uses `hl.dsp.window.close`,
//!   bringing the window back to the foreground if an unsaved-changes dialog stays open.
//! - Stores state & thumbnails ONLY in `$XDG_RUNTIME_DIR` (`tmpfs`, `0600`), never
//!   on persistent SSD, and deletes thumbnails immediately on unpark/close/reconcile.

use crate::hypr;
use crate::json::{self, Value};
use crate::safefs;
use crate::sys;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PARK_FILE: &str = "parked.json";
const PARK_LOCK: &str = "parked.lock";
const THUMBS_DIR: &str = "parked-thumbs";
const PARK_CAP: u64 = 512 * 1024;
const MAX_ENTRIES: usize = 48;
const MAX_THUMBS_PER_ENTRY: usize = 4;
const CLOSE_WAIT_MS: u64 = 2500;
const SPECIAL_PREFIX: &str = "special:tm-parked-";

/// Cached JSON array of parked entries for zero-cost `state` / `watch` inclusion.
static PARK_CACHE: Mutex<Option<(Option<(u64, i64, i64, u64)>, String)>> = Mutex::new(None);

/// Pending relaunch prompt state (used when `parkRelaunchMode == "ask"`).
#[derive(Clone, Debug)]
pub struct RelaunchNotice {
    pub id: String,
    pub app: String,
    pub title: String,
    pub thumb: String,
    pub new_pid: u64,
    pub new_start: u64,
    pub countdown_s: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParkedWindow {
    pub address: String,
    pub stable_id: String,
    pub special_ws: String,
    pub title: String,
    pub class: String,
    pub ws: i64,
    pub monitor: String,
    pub mon_rect: [i64; 4],
    pub floating: bool,
    pub pinned: bool,
    pub fullscreen: i64,
    pub fullscreen_client: i64,
    pub at: [i64; 2],
    pub size: [i64; 2],
    pub thumb: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParkedEntry {
    pub id: String,
    pub app: String,
    pub title: String,
    pub class: String,
    pub desktop_id: String,
    pub pid: u64,
    pub start: u64,
    pub exe: String,
    pub cgroup: String,
    pub frozen: bool,
    pub ram_mb: u64,
    pub saved_ram_mb: u64,
    pub parked_at: u64,
    pub parked_at_ticks: u64,
    pub windows: Vec<ParkedWindow>,
}

impl ParkedWindow {
    pub fn to_value(&self) -> Value {
        json!({
            "address": self.address.clone(),
            "stable_id": self.stable_id.clone(),
            "special_ws": self.special_ws.clone(),
            "title": self.title.clone(),
            "class": self.class.clone(),
            "ws": self.ws,
            "monitor": self.monitor.clone(),
            "mon_rect": Value::Array(self.mon_rect.iter().map(|&n| Value::from(n)).collect()),
            "floating": self.floating,
            "pinned": self.pinned,
            "fullscreen": self.fullscreen,
            "fullscreen_client": self.fullscreen_client,
            "at": Value::Array(vec![Value::from(self.at[0]), Value::from(self.at[1])]),
            "size": Value::Array(vec![Value::from(self.size[0]), Value::from(self.size[1])]),
            "thumb": self.thumb.clone()
        })
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let address = v.get("address")?.as_str().filter(|a| hypr::valid_address(a))?.to_string();
        let special_ws = v
            .get("special_ws")
            .and_then(Value::as_str)
            .filter(|s| valid_parked_special(s))?
            .to_string();
        let stable_id = v
            .get("stable_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(64)
            .collect();
        let title = v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(240)
            .collect();
        let class = v
            .get("class")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(128)
            .collect();
        let ws = v.get("ws").and_then(Value::as_i64).unwrap_or(1);
        let monitor = v
            .get("monitor")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(64)
            .collect();
        let mon_rect = parse_i64_4(v.get("mon_rect"));
        let floating = v.get("floating").and_then(Value::as_bool).unwrap_or(false);
        let pinned = v.get("pinned").and_then(Value::as_bool).unwrap_or(false);
        let fullscreen = v.get("fullscreen").and_then(Value::as_i64).unwrap_or(0).clamp(0, 3);
        let fullscreen_client = v
            .get("fullscreen_client")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(0, 3);
        let at = parse_i64_2(v.get("at"));
        let size = parse_i64_2(v.get("size"));
        let thumb = v
            .get("thumb")
            .and_then(Value::as_str)
            .filter(|t| t.is_empty() || valid_thumb_path(t))
            .unwrap_or("")
            .to_string();
        Some(Self {
            address,
            stable_id,
            special_ws,
            title,
            class,
            ws,
            monitor,
            mon_rect,
            floating,
            pinned,
            fullscreen,
            fullscreen_client,
            at,
            size,
            thumb,
        })
    }
}

impl ParkedEntry {
    pub fn to_value(&self) -> Value {
        let primary = self.windows.first();
        let thumb = primary.map(|w| w.thumb.as_str()).unwrap_or("");
        let ws = primary.map(|w| w.ws).unwrap_or(1);
        let monitor = primary.map(|w| w.monitor.as_str()).unwrap_or("");
        let at = primary.map(|w| w.at).unwrap_or([0, 0]);
        let size = primary.map(|w| w.size).unwrap_or([0, 0]);
        let mon_rect = primary.map(|w| w.mon_rect).unwrap_or([0, 0, 1920, 1080]);
        json!({
            "id": self.id.clone(),
            "app": self.app.clone(),
            "title": self.title.clone(),
            "class": self.class.clone(),
            "desktop_id": self.desktop_id.clone(),
            "pid": self.pid,
            "start": self.start,
            "exe": self.exe.clone(),
            "cgroup": self.cgroup.clone(),
            "frozen": self.frozen,
            "ram_mb": self.ram_mb,
            "saved_ram_mb": self.saved_ram_mb,
            "parked_at": self.parked_at,
            "parked_at_ticks": self.parked_at_ticks,
            "window_count": self.windows.len() as u64,
            "thumb": thumb,
            "workspace": ws,
            "monitor": monitor,
            "at": Value::Array(vec![Value::from(at[0]), Value::from(at[1])]),
            "size": Value::Array(vec![Value::from(size[0]), Value::from(size[1])]),
            "mon_rect": Value::Array(mon_rect.iter().map(|&n| Value::from(n)).collect()),
            "windows": Value::Array(self.windows.iter().map(ParkedWindow::to_value).collect())
        })
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let id = v.get("id")?.as_str().filter(|s| valid_id(s))?.to_string();
        let app = v.get("app")?.as_str().filter(|s| !s.is_empty() && s.len() <= 128)?.to_string();
        let title = v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(240)
            .collect();
        let class = v
            .get("class")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(128)
            .collect();
        let desktop_id = v
            .get("desktop_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(128)
            .collect();
        let pid = v.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let start = v.get("start").and_then(Value::as_u64).unwrap_or(0);
        let exe = v
            .get("exe")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(512)
            .collect();
        let cgroup = v
            .get("cgroup")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(512)
            .collect();
        let frozen = v.get("frozen").and_then(Value::as_bool).unwrap_or(false);
        let ram_mb = v.get("ram_mb").and_then(Value::as_u64).unwrap_or(0);
        let saved_ram_mb = v.get("saved_ram_mb").and_then(Value::as_u64).unwrap_or(0);
        let parked_at = v.get("parked_at").and_then(Value::as_u64).unwrap_or(0);
        let parked_at_ticks = v.get("parked_at_ticks").and_then(Value::as_u64).unwrap_or(0);
        let windows: Vec<ParkedWindow> = v
            .get("windows")
            .and_then(Value::as_array)
            .map(|a| a.iter().take(64).filter_map(ParkedWindow::from_value).collect())
            .unwrap_or_default();
        if windows.is_empty() {
            return None;
        }
        Some(Self {
            id,
            app,
            title,
            class,
            desktop_id,
            pid,
            start,
            exe,
            cgroup,
            frozen,
            ram_mb,
            saved_ram_mb,
            parked_at,
            parked_at_ticks,
            windows,
        })
    }
}

fn parse_i64_2(v: Option<&Value>) -> [i64; 2] {
    let Some(a) = v.and_then(Value::as_array) else {
        return [0, 0];
    };
    [
        a.first().and_then(Value::as_i64).unwrap_or(0),
        a.get(1).and_then(Value::as_i64).unwrap_or(0),
    ]
}

fn parse_i64_4(v: Option<&Value>) -> [i64; 4] {
    let Some(a) = v.and_then(Value::as_array) else {
        return [0, 0, 1920, 1080];
    };
    [
        a.first().and_then(Value::as_i64).unwrap_or(0),
        a.get(1).and_then(Value::as_i64).unwrap_or(0),
        a.get(2).and_then(Value::as_i64).unwrap_or(1920),
        a.get(3).and_then(Value::as_i64).unwrap_or(1080),
    ]
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn valid_parked_special(s: &str) -> bool {
    s.len() <= 72
        && s.strip_prefix(SPECIAL_PREFIX).is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
}

fn valid_thumb_path(path: &str) -> bool {
    let Ok(rt) = safefs::xdg_runtime() else {
        return false;
    };
    let prefix = format!("{rt}/omarchy-task-manager/{THUMBS_DIR}/thumb-");
    path.starts_with(&prefix)
        && path.ends_with(".png")
        && !path.contains("..")
        && !path.contains('\0')
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Current kernel uptime in clock ticks (same monotonic clock as `/proc/<pid>/stat`
/// field 22 `starttime`), so relaunch detection can strictly ignore any process
/// that already existed before the app was parked!
fn now_boot_ticks() -> u64 {
    let up = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0);
    (up * (sys::clk_tck() as f64)).round() as u64
}

fn make_id(app: &str, pid: u64) -> String {
    let slug: String = app
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(10)
        .collect::<String>()
        .to_ascii_lowercase();
    let slug = if slug.is_empty() { "app".to_string() } else { slug };
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() % 1_000_000)
        .unwrap_or(0);
    format!("pk_{slug}_{pid}_{ms:06}")
}

fn park_lock() -> Option<std::os::fd::OwnedFd> {
    let rt = safefs::runtime().ok()?;
    for _ in 0..40 {
        if let Ok(Some(fd)) = rt.try_lock(PARK_LOCK) {
            return Some(fd);
        }
        thread::sleep(Duration::from_millis(25));
    }
    None
}

fn thumbs_dir() -> Option<PathBuf> {
    let rt = safefs::xdg_runtime().ok()?;
    let base = PathBuf::from(format!("{rt}/omarchy-task-manager"));
    let _ = fs::create_dir_all(&base);
    let _ = fs::set_permissions(&base, fs::Permissions::from_mode(0o700));
    let dir = base.join(THUMBS_DIR);
    fs::create_dir_all(&dir).ok()?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    Some(dir)
}

fn remove_thumbs(entry: &ParkedEntry) {
    for w in &entry.windows {
        if !w.thumb.is_empty() && valid_thumb_path(&w.thumb) {
            let _ = fs::remove_file(&w.thumb);
        }
    }
}

fn sweep_orphan_thumbs(entries: &[ParkedEntry]) {
    let Some(dir) = thumbs_dir() else { return };
    let live: BTreeSet<&str> = entries
        .iter()
        .flat_map(|e| e.windows.iter().map(|w| w.thumb.as_str()))
        .filter(|s| !s.is_empty())
        .collect();
    if let Ok(rd) = fs::read_dir(&dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if let Some(s) = p.to_str() {
                if !live.contains(s) {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
}

pub fn load_entries() -> Vec<ParkedEntry> {
    let Ok(rt) = safefs::runtime() else {
        return Vec::new();
    };
    let Ok(bytes) = rt.read_capped(PARK_FILE, PARK_CAP) else {
        return Vec::new();
    };
    let Ok(raw) = String::from_utf8(bytes) else {
        return Vec::new();
    };
    let Ok(val) = json::from_str(&raw) else {
        return Vec::new();
    };
    let cur_sig = hypr::instance_signature();
    if let (Some(saved_sig), Some(live_sig)) = (
        val.get("instance").and_then(Value::as_str).filter(|s| !s.is_empty()),
        cur_sig.as_deref(),
    ) {
        if saved_sig != live_sig {
            return Vec::new();
        }
    }
    val.get("entries")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .take(MAX_ENTRIES)
                .filter_map(ParkedEntry::from_value)
                .collect()
        })
        .unwrap_or_default()
}

pub fn save_entries(entries: &[ParkedEntry]) -> bool {
    let Ok(rt) = safefs::runtime() else {
        return false;
    };
    let sig = hypr::instance_signature().unwrap_or_default();
    let payload = json!({
        "v": 1u64,
        "instance": sig,
        "entries": Value::Array(entries.iter().take(MAX_ENTRIES).map(ParkedEntry::to_value).collect())
    });
    let text = format!("{payload}\n");
    let ok = rt.write_atomic(PARK_FILE, text.as_bytes()).is_ok();
    if ok {
        invalidate_cache();
    }
    ok
}

fn invalidate_cache() {
    if let Ok(mut g) = PARK_CACHE.lock() {
        *g = None;
    }
}

/// Zero-cost cached JSON array of parked entries for `state` / `StateLite`.
pub fn cached_entries_json() -> String {
    let meta = safefs::runtime()
        .ok()
        .and_then(|rt| rt.meta_key(PARK_FILE));
    if let Ok(g) = PARK_CACHE.lock() {
        if let Some((ref prev_meta, ref cached)) = *g {
            if *prev_meta == meta {
                return cached.clone();
            }
        }
    }
    let entries = load_entries();
    let arr = Value::Array(entries.iter().map(ParkedEntry::to_value).collect());
    let s = arr.to_string();
    if let Ok(mut g) = PARK_CACHE.lock() {
        *g = Some((meta, s.clone()));
    }
    s
}

/// All window addresses currently parked (used by `frozen_window_addrs` so
/// green Omi veils never spawn over or chase parked windows).
pub fn parked_window_addrs() -> BTreeSet<String> {
    load_entries()
        .into_iter()
        .flat_map(|e| e.windows.into_iter().map(|w| w.address))
        .collect()
}

/// All cgroup scopes currently parked (used by `release_everything` so a quick
/// shell restart does not prematurely thaw parked apps without restoring windows).
pub fn parked_scopes() -> BTreeSet<String> {
    load_entries()
        .into_iter()
        .filter(|e| !e.cgroup.is_empty())
        .map(|e| e.cgroup)
        .collect()
}

/// True when at least one frozen app is parked (gates the 0%-idle relaunch scan).
pub fn has_parked() -> bool {
    !load_entries().is_empty()
}

fn proc_exe(pid: u64) -> String {
    fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|p| p.to_str().map(|s| s.trim_end_matches(" (deleted)").to_string()))
        .unwrap_or_default()
}

fn parse_clients_map() -> Vec<Value> {
    hypr::query("clients")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn monitor_rects() -> BTreeMap<i64, (String, [i64; 4])> {
    let mut out = BTreeMap::new();
    let Some(arr) = hypr::query("monitors").and_then(|v| v.as_array().cloned()) else {
        return out;
    };
    for m in arr.iter().take(32) {
        let id = m.get("id").and_then(Value::as_i64).unwrap_or(-1);
        let name = m
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let x = m.get("x").and_then(Value::as_i64).unwrap_or(0);
        let y = m.get("y").and_then(Value::as_i64).unwrap_or(0);
        let w = m.get("width").and_then(Value::as_i64).unwrap_or(1920);
        let h = m.get("height").and_then(Value::as_i64).unwrap_or(1080);
        let scale = m.get("scale").and_then(Value::as_f64).unwrap_or(1.0).max(0.5);
        let lw = ((w as f64) / scale).round() as i64;
        let lh = ((h as f64) / scale).round() as i64;
        out.insert(id, (name, [x, y, lw.max(320), lh.max(200)]));
    }
    out
}

fn active_workspace_id() -> i64 {
    hypr::query("activeworkspace")
        .and_then(|v| v.get("id").and_then(Value::as_i64))
        .filter(|&id| id > 0)
        .unwrap_or(1)
}

/// Capture a single window thumbnail PNG via `grim -T <stableId>` into tmpfs.
/// Works even if the Task Manager popup is currently overlapping the window!
fn capture_window_thumb(stable_id: &str, dest: &Path) -> bool {
    if stable_id.is_empty()
        || stable_id.len() > 64
        || !stable_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return false;
    }
    let tmp = dest.with_extension("tmp.png");
    let mut child = match Command::new("grim")
        .args(["-T", stable_id, "-s", "0.5", "-l", "1"])
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    let deadline = Instant::now() + Duration::from_millis(650);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                if st.success() && tmp.exists() {
                    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
                    if fs::rename(&tmp, dest).is_ok() {
                        return true;
                    }
                }
                let _ = fs::remove_file(&tmp);
                return false;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = fs::remove_file(&tmp);
                    return false;
                }
                thread::sleep(Duration::from_millis(12));
            }
            Err(_) => {
                let _ = fs::remove_file(&tmp);
                return false;
            }
        }
    }
}

/// Best-effort pre-freeze clipboard snapshot (prevents 5-30s Ctrl+V desktop hangs
/// if the parked app owns the current Wayland selection).
struct ClipSnap {
    sensitive: bool,
    mime: String,
    bytes: Vec<u8>,
}

fn run_cmd_timeout(prog: &str, args: &[&str], timeout_ms: u64, cap: usize) -> Option<Vec<u8>> {
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                if !st.success() {
                    return None;
                }
                let mut out = Vec::new();
                if let Some(so) = child.stdout.take() {
                    use std::io::Read;
                    let _ = so.take(cap as u64).read_to_end(&mut out);
                }
                return Some(out);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(8));
            }
            Err(_) => return None,
        }
    }
}

fn snapshot_clipboard() -> Option<ClipSnap> {
    let types_raw = run_cmd_timeout("wl-paste", &["--list-types"], 120, 8192)?;
    let types_str = String::from_utf8_lossy(&types_raw);
    let types: Vec<&str> = types_str.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
    if types.is_empty() {
        return None;
    }
    if types.iter().any(|t| *t == "x-kde-passwordManagerHint") {
        return Some(ClipSnap {
            sensitive: true,
            mime: String::new(),
            bytes: Vec::new(),
        });
    }
    let mime = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "image/png"]
        .iter()
        .copied()
        .find(|m| types.contains(m))?;
    let bytes = run_cmd_timeout("wl-paste", &["--no-newline", "--type", mime], 150, 2 * 1024 * 1024)?;
    Some(ClipSnap {
        sensitive: false,
        mime: mime.to_string(),
        bytes,
    })
}

fn protect_clipboard_if_stalled(snap: Option<ClipSnap>) {
    let Some(snap) = snap else { return };
    // Probe with a tight 55 ms timeout: if reading now stalls, the freshly frozen
    // app was the live clipboard owner.
    if run_cmd_timeout("wl-paste", &["--list-types"], 55, 4096).is_some() {
        return;
    }
    if snap.sensitive {
        let _ = Command::new("wl-copy")
            .arg("--clear")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        return;
    }
    if let Ok(mut child) = Command::new("wl-copy")
        .args(["--type", &snap.mime])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut si) = child.stdin.take() {
            use std::io::Write;
            let _ = si.write_all(&snap.bytes);
        }
        // wl-copy forks a background owner and exits immediately.
        let _ = child.wait();
    }
}

/// Best-effort MPRIS Pause for media players before freezing so PipeWire audio
/// does not xrun.
fn pause_mpris_for_app(app: &str) {
    let low = app.to_ascii_lowercase();
    let media = [
        "spotify", "vlc", "mpv", "chromium", "chrome", "firefox", "zen", "brave", "rhythmbox",
        "amberol", "elisa", "strawberry",
    ];
    if !media.iter().any(|m| low.contains(m)) {
        return;
    }
    let Some(list_raw) = run_cmd_timeout("busctl", &["--user", "list", "--no-legend"], 150, 65536)
    else {
        return;
    };
    let list_str = String::from_utf8_lossy(&list_raw);
    for line in list_str.lines() {
        let Some(name) = line.split_whitespace().next() else {
            continue;
        };
        if !name.starts_with("org.mpris.MediaPlayer2.") {
            continue;
        }
        let nl = name.to_ascii_lowercase();
        if nl.contains(&low)
            || (low.contains("chrome") && nl.contains("chromium"))
            || (low.contains("chromium") && nl.contains("chrome"))
        {
            let _ = run_cmd_timeout(
                "busctl",
                &[
                    "--user",
                    "call",
                    name,
                    "/org/mpris/MediaPlayer2",
                    "org.mpris.MediaPlayer2.Player",
                    "Pause",
                ],
                120,
                512,
            );
        }
    }
}

/// Collect exact scope PIDs + scope cgroup path for `pid`.
/// Never expands across unrelated cgroups sharing a generic `comm` like `electron`.
fn scope_pids_for_target(pid: u64) -> (Vec<u64>, Option<String>) {
    if let Some((cg, unit)) = crate::proc_cgroup(pid) {
        if crate::scope_safe_to_freeze(&cg, &unit) {
            if let Some(pids) = crate::scope_all_procs(&cg) {
                if !pids.is_empty() {
                    return (pids, Some(cg));
                }
            }
        }
    }
    // Scopeless app: walk descendants of the target process root.
    let mut all = BTreeSet::new();
    all.insert(pid);
    if let Ok(rd) = fs::read_dir("/proc") {
        let mut children: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for ent in rd.flatten() {
            let Some(p) = ent.file_name().to_str().and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            if let Ok(st) = fs::read_to_string(format!("/proc/{p}/stat")) {
                if let Some(rp) = st.rfind(')') {
                    let parts: Vec<&str> = st[rp + 1..].split_whitespace().collect();
                    if let Some(ppid) = parts.get(1).and_then(|s| s.parse::<u64>().ok()) {
                        children.entry(ppid).or_default().push(p);
                    }
                }
            }
        }
        let mut stack = vec![pid];
        while let Some(cur) = stack.pop() {
            if let Some(kids) = children.get(&cur) {
                for &k in kids {
                    if all.insert(k) {
                        stack.push(k);
                    }
                }
            }
        }
    }
    (all.into_iter().collect(), None)
}

fn measure_pids_ram_mb(pids: &[u64]) -> u64 {
    let mut kb = 0u64;
    for &p in pids {
        if let Ok(s) = fs::read_to_string(format!("/proc/{p}/smaps_rollup")) {
            for line in s.lines() {
                if let Some(rest) = line.strip_prefix("Pss:") {
                    if let Some(v) = rest.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()) {
                        kb = kb.saturating_add(v);
                    }
                    break;
                }
            }
        }
    }
    kb / 1024
}

fn find_desktop_id(class: &str, app: &str) -> String {
    let mut cands = Vec::new();
    if !class.is_empty() {
        cands.push(class.to_string());
        cands.push(class.to_ascii_lowercase());
    }
    if !app.is_empty() {
        cands.push(app.to_string());
        cands.push(app.to_ascii_lowercase());
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let dirs = [
        format!("{home}/.local/share/applications"),
        "/usr/local/share/applications".to_string(),
        "/usr/share/applications".to_string(),
    ];
    for c in &cands {
        if c.contains('/') || c.contains("..") {
            continue;
        }
        for d in &dirs {
            let p = Path::new(d).join(format!("{c}.desktop"));
            if p.is_file() {
                return c.clone();
            }
        }
    }
    class.to_string()
}

fn clamp_floating_rect(at: [i64; 2], size: [i64; 2], mon_name: &str, mons: &BTreeMap<i64, (String, [i64; 4])>) -> ([i64; 2], [i64; 2]) {
    let mon = mons
        .values()
        .find(|(n, _)| n == mon_name)
        .or_else(|| mons.values().next())
        .map(|(_, r)| *r)
        .unwrap_or([0, 0, 1920, 1080]);
    let w = size[0].clamp(120, mon[2].max(320));
    let h = size[1].clamp(80, mon[3].max(200));
    let x = at[0].clamp(mon[0], (mon[0] + mon[2] - w).max(mon[0]));
    let y = at[1].clamp(mon[1], (mon[1] + mon[3] - h).max(mon[1]));
    ([x, y], [w, h])
}

fn lua_int(n: i64) -> i64 {
    n.clamp(-1_000_000, 1_000_000)
}

/// Schedule a short non-blocking reset of `no_anim` on the given windows so
/// future user window drags/closes keep Hyprland animations intact.
fn schedule_unset_no_anim(addrs: Vec<String>) {
    if addrs.is_empty() {
        return;
    }
    let _ = thread::Builder::new().name("tm-noanim-unset".into()).spawn(move || {
        thread::sleep(Duration::from_millis(380));
        let cmds: Vec<String> = addrs
            .iter()
            .filter(|a| hypr::valid_address(a))
            .map(|a| {
                format!(
                    "dispatch hl.dsp.window.set_prop({{ prop = \"no_anim\", value = \"unset\", window = \"address:{a}\" }})"
                )
            })
            .collect();
        if !cmds.is_empty() {
            let _ = hypr::batch(&cmds);
        }
    });
}

/// Reconcile `parked.json` against live Hyprland windows and live processes:
/// drops entries whose process died or whose windows all vanished, unfreezes
/// orphaned scopes if a parked window was killed externally, and cleans orphan
/// tmpfs thumbnails.
pub fn reconcile() -> Vec<ParkedEntry> {
    let Some(_g) = park_lock() else {
        return load_entries();
    };
    let mut entries = load_entries();
    if entries.is_empty() {
        sweep_orphan_thumbs(&entries);
        return entries;
    }
    let clients = parse_clients_map();
    let live_addrs: BTreeSet<String> = clients
        .iter()
        .filter_map(|c| c.get("address").and_then(Value::as_str).map(String::from))
        .collect();
    let mut changed = false;
    let mut kept = Vec::with_capacity(entries.len());
    for mut e in entries.drain(..) {
        let proc_alive = crate::start_time(e.pid) == Some(e.start);
        e.windows.retain(|w| live_addrs.contains(&w.address));
        if !proc_alive || e.windows.is_empty() {
            // If process died externally (e.g. OOM / SIGKILL) while frozen, thaw
            // the scope immediately so frozen child processes release SQLite locks!
            if e.frozen && !e.cgroup.is_empty() {
                crate::thaw_specific_scope(&e.cgroup);
            }
            remove_thumbs(&e);
            changed = true;
        } else {
            kept.push(e);
        }
    }
    if changed {
        save_entries(&kept);
    }
    sweep_orphan_thumbs(&kept);
    kept
}

/// CLI `task-manager parked`: print reconciled parked entries JSON.
pub fn cmd_parked() {
    let entries = reconcile();
    let arr = Value::Array(entries.iter().map(ParkedEntry::to_value).collect());
    println!("{arr}");
}

/// CLI `task-manager park <PID[:START]>`: live-park a windowed app without
/// closing or modifying it.
pub fn cmd_park(pid: u64) {
    let Some(st) = crate::start_time(pid) else {
        println!("{}", json!({"ok": false, "status": "gone", "error": "process exited"}));
        return;
    };
    if crate::is_protected_pid(pid) {
        println!("{}", json!({"ok": false, "status": "protected", "error": "protected process"}));
        return;
    }

    let app = crate::fresh_comm(pid);
    let exe = proc_exe(pid);
    let (scope_pids, scope_cg) = scope_pids_for_target(pid);
    let pid_set: BTreeSet<u64> = scope_pids.iter().copied().collect();

    let clients = parse_clients_map();
    let mons = monitor_rects();
    let active_ws = active_workspace_id();

    let mut matched_clients: Vec<&Value> = clients
        .iter()
        .filter(|c| {
            let cp = c.get("pid").and_then(Value::as_u64).unwrap_or(0);
            let mapped = c.get("mapped").and_then(Value::as_bool).unwrap_or(true);
            let ws_name = c
                .get("workspace")
                .and_then(|w| w.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            mapped && pid_set.contains(&cp) && !ws_name.starts_with(SPECIAL_PREFIX)
        })
        .collect();

    if matched_clients.is_empty() {
        println!("{}", json!({"ok": false, "status": "no_window", "error": "no visible windows for app"}));
        return;
    }

    // Order primary window first (lowest focusHistoryID = most recently focused).
    matched_clients.sort_by_key(|c| c.get("focusHistoryID").and_then(Value::as_i64).unwrap_or(i64::MAX));

    // Check if already parked.
    let id = make_id(&app, pid);
    let tdir = thumbs_dir();

    let mut parked_wins = Vec::new();
    for (idx, c) in matched_clients.iter().enumerate() {
        let Some(addr) = c.get("address").and_then(Value::as_str).filter(|a| hypr::valid_address(a)) else {
            continue;
        };
        let stable_id = c
            .get("stableId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let ws = c
            .get("workspace")
            .and_then(|w| w.get("id"))
            .and_then(Value::as_i64)
            .filter(|&n| n > 0)
            .unwrap_or(active_ws);
        let mon_id = c.get("monitor").and_then(Value::as_i64).unwrap_or(0);
        let (mon_name, mon_rect) = mons
            .get(&mon_id)
            .cloned()
            .unwrap_or_else(|| (String::new(), [0, 0, 1920, 1080]));
        let at = parse_i64_2(c.get("at"));
        let size = parse_i64_2(c.get("size"));
        let floating = c.get("floating").and_then(Value::as_bool).unwrap_or(false);
        let pinned = c.get("pinned").and_then(Value::as_bool).unwrap_or(false);
        let fullscreen = c.get("fullscreen").and_then(Value::as_i64).unwrap_or(0).clamp(0, 3);
        let fullscreen_client = c
            .get("fullscreenClient")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(0, 3);
        let title: String = c
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&app)
            .chars()
            .take(240)
            .collect();
        let class: String = c
            .get("class")
            .and_then(Value::as_str)
            .unwrap_or(&app)
            .chars()
            .take(128)
            .collect();

        let special_ws = format!("{SPECIAL_PREFIX}{id}-{idx}");
        let mut thumb_path = String::new();
        if idx < MAX_THUMBS_PER_ENTRY {
            if let Some(ref d) = tdir {
                let p = d.join(format!("thumb-{id}-{idx}.png"));
                if capture_window_thumb(&stable_id, &p) {
                    if let Some(s) = p.to_str() {
                        thumb_path = s.to_string();
                    }
                }
            }
        }
        parked_wins.push(ParkedWindow {
            address: addr.to_string(),
            stable_id,
            special_ws,
            title,
            class,
            ws,
            monitor: mon_name,
            mon_rect,
            floating,
            pinned,
            fullscreen,
            fullscreen_client,
            at,
            size,
            thumb: thumb_path,
        });
    }

    if parked_wins.is_empty() {
        println!("{}", json!({"ok": false, "status": "no_window"}));
        return;
    }

    let ram_before = measure_pids_ram_mb(&scope_pids);
    let primary_class = parked_wins[0].class.clone();
    let primary_title = parked_wins[0].title.clone();
    let desktop_id = find_desktop_id(&primary_class, &app);

    // Pause media players politely and snapshot clipboard before freezing.
    pause_mpris_for_app(&app);
    let clip_snap = snapshot_clipboard();

    // Decide whether to freeze: terminals / excluded comms are hidden-only so we
    // never hang active builds/shells while still letting them park cleanly.
    let can_freeze = !crate::is_freeze_excluded(&app);

    let mut entry = ParkedEntry {
        id: id.clone(),
        app: app.clone(),
        title: primary_title,
        class: primary_class,
        desktop_id,
        pid,
        start: st,
        exe,
        cgroup: scope_cg.clone().unwrap_or_default(),
        frozen: false,
        ram_mb: ram_before,
        saved_ram_mb: 0,
        parked_at: now_secs(),
        parked_at_ticks: now_boot_ticks(),
        windows: parked_wins.clone(),
    };

    // Persist entry BEFORE moving/freezing (crash-safe commit-before-action).
    {
        let Some(_g) = park_lock() else {
            remove_thumbs(&entry);
            println!("{}", json!({"ok": false, "status": "lock_error"}));
            return;
        };
        let mut entries = load_entries();
        entries.retain(|e| !(e.pid == pid && e.start == st));
        entries.insert(0, entry.clone());
        if !save_entries(&entries) {
            remove_thumbs(&entry);
            println!("{}", json!({"ok": false, "status": "save_error"}));
            return;
        }
    }

    // Freeze BEFORE moving (Opus 5.6 finding): prevents tiled windows from ever
    // rendering at the hidden workspace's full-screen resize!
    if can_freeze {
        let frozen_ok = crate::freeze_exact_scope(pid, st, &app, scope_cg.as_deref(), &scope_pids);
        entry.frozen = frozen_ok;
        if frozen_ok {
            protect_clipboard_if_stalled(clip_snap);
        }
    }

    // Move all windows to their own isolated `special:tm-parked-<id>-<idx>`
    // in ONE atomic Hyprland batch, with `no_anim=1` so our QML implosion runs cleanly.
    let mut cmds = Vec::new();
    let mut addrs = Vec::new();
    for w in &entry.windows {
        addrs.push(w.address.clone());
        cmds.push(format!(
            "dispatch hl.dsp.window.set_prop({{ prop = \"no_anim\", value = \"1\", window = \"address:{}\" }})",
            w.address
        ));
        if w.pinned {
            cmds.push(format!(
                "dispatch hl.dsp.window.pin({{ window = \"address:{}\" }})",
                w.address
            ));
        }
        if w.fullscreen > 0 {
            cmds.push(format!(
                "dispatch hl.dsp.window.fullscreen({{ mode = 0, window = \"address:{}\" }})",
                w.address
            ));
        }
        cmds.push(format!(
            "dispatch hl.dsp.window.move({{ workspace = \"{}\", follow = false, window = \"address:{}\" }})",
            w.special_ws, w.address
        ));
    }
    cmds.push(format!("dispatch hl.dsp.focus({{ workspace = \"{}\" }})", active_ws));
    let _ = hypr::batch(&cmds);
    schedule_unset_no_anim(addrs);

    // Update entry with confirmed frozen flag.
    if let Some(_g) = park_lock() {
        let mut entries = load_entries();
        if let Some(found) = entries.iter_mut().find(|e| e.id == entry.id) {
            found.frozen = entry.frozen;
        }
        save_entries(&entries);
    }

    // Perform zram-only anonymous drain in the background and record net saved MB.
    if entry.frozen {
        if let Some(cg) = scope_cg.clone() {
            let entry_id = entry.id.clone();
            let pids_bg = scope_pids.clone();
            let ram_init = ram_before;
            let _ = thread::Builder::new().name("tm-park-drain".into()).spawn(move || {
                let drained = crate::drain_scope_zram_only(&cg);
                let ram_after = measure_pids_ram_mb(&pids_bg);
                let saved = ram_init.saturating_sub(ram_after).max(drained / (1024 * 1024));
                if let Some(_g) = park_lock() {
                    let mut entries = load_entries();
                    if let Some(found) = entries.iter_mut().find(|e| e.id == entry_id) {
                        found.saved_ram_mb = saved;
                        let _ = save_entries(&entries);
                    }
                }
            });
        }
    }

    println!("{}", json!({"ok": true, "status": "parked", "entry": entry.to_value()}));
}

/// Internal unpark helper: moves windows back while frozen, thaws scope, restores
/// floating geometry / pin / fullscreen / z-order / focus, removes thumbs & entry.
pub fn unpark_entry(id: &str, focus_origin: bool) -> Option<ParkedEntry> {
    if !valid_id(id) {
        return None;
    }
    let entry = {
        let _g = park_lock()?;
        let entries = load_entries();
        entries.into_iter().find(|e| e.id == id)?
    };

    let mons = monitor_rects();
    let mut cmds = Vec::new();
    let mut addrs = Vec::new();
    let mut primary_ws = 1i64;
    let mut primary_addr = String::new();

    for (idx, w) in entry.windows.iter().enumerate() {
        if !hypr::valid_address(&w.address) {
            continue;
        }
        if idx == 0 {
            primary_ws = w.ws.max(1);
            primary_addr = w.address.clone();
        }
        addrs.push(w.address.clone());
        cmds.push(format!(
            "dispatch hl.dsp.window.set_prop({{ prop = \"no_anim\", value = \"1\", window = \"address:{}\" }})",
            w.address
        ));
        cmds.push(format!(
            "dispatch hl.dsp.window.move({{ workspace = \"{}\", follow = false, window = \"address:{}\" }})",
            w.ws.max(1),
            w.address
        ));
        if w.floating {
            let (at, sz) = clamp_floating_rect(w.at, w.size, &w.monitor, &mons);
            cmds.push(format!(
                "dispatch hl.dsp.window.resize({{ window = \"address:{}\", x = {}, y = {} }})",
                w.address,
                lua_int(sz[0]),
                lua_int(sz[1])
            ));
            cmds.push(format!(
                "dispatch hl.dsp.window.move({{ window = \"address:{}\", x = {}, y = {} }})",
                w.address,
                lua_int(at[0]),
                lua_int(at[1])
            ));
        }
        if w.pinned {
            cmds.push(format!(
                "dispatch hl.dsp.window.pin({{ window = \"address:{}\" }})",
                w.address
            ));
        }
        if w.fullscreen > 0 {
            let mode = if w.fullscreen >= 2 { 0 } else { 1 };
            cmds.push(format!(
                "dispatch hl.dsp.window.fullscreen({{ mode = {}, window = \"address:{}\" }})",
                mode, w.address
            ));
        }
    }

    if focus_origin && !primary_addr.is_empty() {
        cmds.push(format!("dispatch hl.dsp.focus({{ workspace = \"{}\" }})", primary_ws));
        cmds.push(format!(
            "dispatch hl.dsp.window.focus({{ window = \"address:{}\" }})",
            primary_addr
        ));
        cmds.push(format!(
            "dispatch hl.dsp.window.alter_zorder({{ mode = \"top\", window = \"address:{}\" }})",
            primary_addr
        ));
    }

    if !cmds.is_empty() {
        let _ = hypr::batch(&cmds);
    }

    // Thaw AFTER moving back so tiled apps only process the final target workspace size.
    if entry.frozen {
        if !entry.cgroup.is_empty() {
            crate::thaw_specific_scope(&entry.cgroup);
        } else {
            crate::thaw_exact_pids(entry.pid, entry.start);
        }
    }

    schedule_unset_no_anim(addrs);
    remove_thumbs(&entry);

    if let Some(_g) = park_lock() {
        let mut entries = load_entries();
        entries.retain(|e| e.id != entry.id);
        save_entries(&entries);
    }

    Some(entry)
}

/// CLI `task-manager unpark <ID>` or `task-manager unpark --all`.
pub fn cmd_unpark(arg: &str) {
    if arg == "--all" {
        let ids: Vec<String> = load_entries().into_iter().map(|e| e.id).collect();
        let mut restored = Vec::new();
        for id in ids {
            if let Some(e) = unpark_entry(&id, false) {
                restored.push(e.to_value());
            }
        }
        println!("{}", json!({"ok": true, "status": "unparked_all", "entries": Value::Array(restored)}));
        return;
    }
    match unpark_entry(arg, true) {
        Some(e) => println!("{}", json!({"ok": true, "status": "unparked", "entry": e.to_value()})),
        None => println!("{}", json!({"ok": false, "status": "not_found"})),
    }
}

/// Called on shutdown (`openlayer>>omarchy-shutdown`) or recovery guard so every
/// parked app is thawed and returned before close-all runs.
pub fn unpark_all_silent() -> usize {
    let ids: Vec<String> = load_entries().into_iter().map(|e| e.id).collect();
    let mut n = 0;
    for id in ids {
        if unpark_entry(&id, false).is_some() {
            n += 1;
        }
    }
    n
}

/// CLI `task-manager park-close <ID>`: thaw and politely close a parked app.
/// Never sends blind SIGKILL: if a window stays open (unsaved-changes dialog),
/// brings it back to the foreground so the user never loses data!
pub fn cmd_park_close(id: &str) {
    if !valid_id(id) {
        println!("{}", json!({"ok": false, "status": "invalid_id"}));
        return;
    }
    let Some(entry) = load_entries().into_iter().find(|e| e.id == id) else {
        println!("{}", json!({"ok": false, "status": "not_found"}));
        return;
    };

    // Thaw first so the app can respond to close requests and flush state.
    if entry.frozen {
        if !entry.cgroup.is_empty() {
            crate::thaw_specific_scope(&entry.cgroup);
        } else {
            crate::thaw_exact_pids(entry.pid, entry.start);
        }
    }

    let close_cmds: Vec<String> = entry
        .windows
        .iter()
        .filter(|w| hypr::valid_address(&w.address))
        .map(|w| format!("dispatch hl.dsp.window.close({{ window = \"address:{}\" }})", w.address))
        .collect();
    if !close_cmds.is_empty() {
        let _ = hypr::batch(&close_cmds);
    }

    let wanted: BTreeSet<String> = entry.windows.iter().map(|w| w.address.clone()).collect();
    let deadline = Instant::now() + Duration::from_millis(CLOSE_WAIT_MS);
    let mut remaining = wanted.len();
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(120));
        let live: BTreeSet<String> = parse_clients_map()
            .into_iter()
            .filter_map(|c| c.get("address").and_then(Value::as_str).map(String::from))
            .collect();
        remaining = wanted.iter().filter(|a| live.contains(*a)).count();
        if remaining == 0 {
            break;
        }
    }

    if remaining > 0 {
        // A window stayed open (likely a "Save changes?" prompt!) -> unpark to foreground!
        let restored = unpark_entry(&entry.id, true).unwrap_or(entry);
        println!("{}", json!({"ok": true, "status": "prompting", "entry": restored.to_value()}));
        return;
    }

    remove_thumbs(&entry);
    if let Some(_g) = park_lock() {
        let mut entries = load_entries();
        entries.retain(|e| e.id != entry.id);
        save_entries(&entries);
    }
    println!("{}", json!({"ok": true, "status": "closed", "id": entry.id}));
}

/// CLI `task-manager park-relaunch-resolve <ID> <restore|new> [NEW_PID[:START]]`
/// Used by `RelaunchPrompt.qml` when `parkRelaunchMode == "ask"`.
pub fn cmd_relaunch_resolve(id: &str, choice: &str, new_pid: Option<(u64, u64)>) {
    if !valid_id(id) {
        println!("{}", json!({"ok": false, "status": "invalid_id"}));
        return;
    }
    if choice == "restore" {
        if let Some((np, ns)) = new_pid {
            if np > 1 && crate::start_time(np) == Some(ns) {
                // Terminate the paused transient launcher process before thawing
                // so a single-instance app doesn't open an extra window when possible.
                if let Ok(f) = sys::Pidfd::open(np) {
                    let _ = f.signal(sys::SIGTERM);
                    let _ = f.signal(sys::SIGCONT);
                }
            }
        }
        cmd_unpark(id);
    } else if choice == "new" {
        // Politely close the parked app first; only resume the new launcher if
        // the parked app closed cleanly (no unsaved-changes dialog!).
        let Some(entry) = load_entries().into_iter().find(|e| e.id == id) else {
            if let Some((np, ns)) = new_pid {
                if np > 1 && crate::start_time(np) == Some(ns) {
                    if let Ok(f) = sys::Pidfd::open(np) {
                        let _ = f.signal(sys::SIGCONT);
                    }
                }
            }
            println!("{}", json!({"ok": true, "status": "closed", "id": id}));
            return;
        };
        if entry.frozen {
            if !entry.cgroup.is_empty() {
                crate::thaw_specific_scope(&entry.cgroup);
            } else {
                crate::thaw_exact_pids(entry.pid, entry.start);
            }
        }
        let close_cmds: Vec<String> = entry
            .windows
            .iter()
            .filter(|w| hypr::valid_address(&w.address))
            .map(|w| format!("dispatch hl.dsp.window.close({{ window = \"address:{}\" }})", w.address))
            .collect();
        if !close_cmds.is_empty() {
            let _ = hypr::batch(&close_cmds);
        }
        let wanted: BTreeSet<String> = entry.windows.iter().map(|w| w.address.clone()).collect();
        let deadline = Instant::now() + Duration::from_millis(CLOSE_WAIT_MS);
        let mut remaining = wanted.len();
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(120));
            let live: BTreeSet<String> = parse_clients_map()
                .into_iter()
                .filter_map(|c| c.get("address").and_then(Value::as_str).map(String::from))
                .collect();
            remaining = wanted.iter().filter(|a| live.contains(*a)).count();
            if remaining == 0 {
                break;
            }
        }
        if remaining > 0 {
            if let Some((np, ns)) = new_pid {
                if np > 1 && crate::start_time(np) == Some(ns) {
                    if let Ok(f) = sys::Pidfd::open(np) {
                        let _ = f.signal(sys::SIGTERM);
                        let _ = f.signal(sys::SIGCONT);
                    }
                }
            }
            let restored = unpark_entry(&entry.id, true).unwrap_or(entry);
            println!("{}", json!({"ok": true, "status": "prompting", "entry": restored.to_value()}));
            return;
        }
        // Also wait briefly for the main PID to exit (so Chromium/Firefox release SingletonLock)
        let pid_deadline = Instant::now() + Duration::from_millis(2000);
        while Instant::now() < pid_deadline && crate::start_time(entry.pid) == Some(entry.start) {
            if let Ok(f) = sys::Pidfd::open(entry.pid) {
                let _ = f.signal(sys::SIGTERM);
            }
            thread::sleep(Duration::from_millis(100));
        }
        remove_thumbs(&entry);
        if let Some(_g) = park_lock() {
            let mut entries = load_entries();
            entries.retain(|e| e.id != entry.id);
            save_entries(&entries);
        }
        if let Some((np, ns)) = new_pid {
            if np > 1 && crate::start_time(np) == Some(ns) {
                if let Ok(f) = sys::Pidfd::open(np) {
                    let _ = f.signal(sys::SIGCONT);
                }
            }
        }
        println!("{}", json!({"ok": true, "status": "opened_new", "id": entry.id}));
    } else {
        println!("{}", json!({"ok": false, "status": "bad_choice"}));
    }
}

/// Handle a Hyprland `activespecial>>special:tm-parked-...` or `openwindow>>...`
/// event in `watch`: returns `Some(RelaunchNotice)` if `parkRelaunchMode == "ask"`,
/// or auto-unparks immediately when `parkRelaunchMode == "restore"` (default).
pub fn handle_hypr_relaunch_event(line: &str, ask_mode: bool) -> Option<RelaunchNotice> {
    let entries = load_entries();
    if entries.is_empty() {
        return None;
    }

    if let Some(rest) = line.strip_prefix("activespecial>>") {
        let ws = rest.split(',').next().unwrap_or("");
        if let Some(entry) = entries
            .iter()
            .find(|e| e.windows.iter().any(|w| w.special_ws == ws))
        {
            // Close the special workspace overlay immediately so it never flashes frozen!
            if let Some(short) = ws.strip_prefix("special:") {
                let _ = hypr::dispatch(&format!(
                    "hl.dsp.workspace.toggle_special({{ name = \"{short}\" }})"
                ));
            }
            if !ask_mode {
                let _ = unpark_entry(&entry.id, true);
                return None;
            }
            return Some(RelaunchNotice {
                id: entry.id.clone(),
                app: entry.app.clone(),
                title: entry.title.clone(),
                thumb: entry.windows.first().map(|w| w.thumb.clone()).unwrap_or_default(),
                new_pid: 0,
                new_start: 0,
                countdown_s: 8,
            });
        }
    } else if let Some(rest) = line.strip_prefix("openwindow>>") {
        // Format: ADDRESS,WORKSPACENAME,WINDOWCLASS,WINDOWTITLE
        let mut parts = rest.splitn(4, ',');
        let addr_hex = parts.next().unwrap_or("");
        let _ws = parts.next().unwrap_or("");
        let wclass = parts.next().unwrap_or("");
        let full_addr = format!("0x{addr_hex}");
        if wclass.is_empty() {
            return None;
        }
        let wclass_low = wclass.to_ascii_lowercase();
        if let Some(entry) = entries.iter().find(|e| {
            !e.windows.iter().any(|w| w.address == full_addr)
                && (e.class.eq_ignore_ascii_case(wclass)
                    || e.app.eq_ignore_ascii_case(wclass)
                    || e.desktop_id.eq_ignore_ascii_case(&wclass_low))
        }) {
            if !ask_mode {
                let _ = unpark_entry(&entry.id, true);
                return None;
            }
            return Some(RelaunchNotice {
                id: entry.id.clone(),
                app: entry.app.clone(),
                title: entry.title.clone(),
                thumb: entry.windows.first().map(|w| w.thumb.clone()).unwrap_or_default(),
                new_pid: 0,
                new_start: 0,
                countdown_s: 8,
            });
        }
    } else if let Some(rest) = line.strip_prefix("closewindow>>") {
        let full_addr = format!("0x{}", rest.trim());
        if entries
            .iter()
            .any(|e| e.windows.iter().any(|w| w.address == full_addr))
        {
            let _ = reconcile();
        }
    } else if line.starts_with("openlayer>>omarchy-shutdown") {
        let _ = unpark_all_silent();
    }
    None
}

/// Fast single-instance relaunch scan (called every ~500ms ONLY while >=1 frozen
/// app is parked): catches a newly launched Chromium / Electron / Firefox / GTK
/// process within <1s — well BEFORE Chromium's 20s `ProcessSingletonPosix` SIGKILL!
pub fn poll_single_instance_relaunch(
    seen_pids: &mut BTreeSet<(u64, u64)>,
    ask_mode: bool,
) -> Option<RelaunchNotice> {
    let entries = load_entries();
    let frozen_entries: Vec<&ParkedEntry> = entries
        .iter()
        .filter(|e| e.frozen && !e.exe.is_empty())
        .collect();
    if frozen_entries.is_empty() {
        seen_pids.clear();
        return None;
    }

    let mut parked_scopes: BTreeSet<&str> = BTreeSet::new();
    let mut parked_pids: BTreeSet<u64> = BTreeSet::new();
    for e in &frozen_entries {
        parked_pids.insert(e.pid);
        if !e.cgroup.is_empty() {
            parked_scopes.insert(&e.cgroup);
        }
    }

    let Ok(rd) = fs::read_dir("/proc") else {
        return None;
    };
    let my_uid = crate::current_uid();
    for ent in rd.flatten() {
        let Some(p) = ent.file_name().to_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        if parked_pids.contains(&p) || p <= 2 {
            continue;
        }
        let Some(st) = crate::start_time(p) else {
            continue;
        };
        if seen_pids.contains(&(p, st)) {
            continue;
        }
        if crate::proc_uid(p) != Some(my_uid) {
            seen_pids.insert((p, st));
            continue;
        }
        // Ignore helper processes already inside the parked scope itself.
        if let Some((cg, _)) = crate::proc_cgroup(p) {
            if parked_scopes.iter().any(|ps| cg == *ps || cg.starts_with(&format!("{ps}/"))) {
                seen_pids.insert((p, st));
                continue;
            }
        }
        let exe = proc_exe(p);
        if exe.is_empty() {
            continue;
        }
        seen_pids.insert((p, st));
        // Only treat processes spawned STRICTLY AFTER the app was parked (with a
        // 1 s margin for helpers still finishing startup) as a user relaunch,
        // and ignore child workers forked by an existing process of the same exe!
        let margin = sys::clk_tck();
        let ppid_same_exe = fs::read_to_string(format!("/proc/{p}/stat"))
            .ok()
            .and_then(|s| {
                let rp = s.rfind(')')?;
                let ppid = s[rp + 1..].split_whitespace().nth(1)?.parse::<u64>().ok()?;
                Some(proc_exe(ppid) == exe)
            })
            .unwrap_or(false);
        if ppid_same_exe {
            continue;
        }
        if let Some(entry) = frozen_entries.iter().find(|e| {
            e.exe == exe
                && e.parked_at_ticks > 0
                && st > e.parked_at_ticks.saturating_add(margin)
        }) {
            if !ask_mode {
                let _ = unpark_entry(&entry.id, true);
                return None;
            }
            // Pause the newly spawned launcher process immediately so its 20s
            // SingletonSocket SIGKILL timer cannot fire while the user decides!
            if let Ok(f) = sys::Pidfd::open(p) {
                let _ = f.signal(sys::SIGSTOP);
            }
            return Some(RelaunchNotice {
                id: entry.id.clone(),
                app: entry.app.clone(),
                title: entry.title.clone(),
                thumb: entry.windows.first().map(|w| w.thumb.clone()).unwrap_or_default(),
                new_pid: p,
                new_start: st,
                countdown_s: 8,
            });
        }
    }
    None
}

/// Spawn a detached 15-second crash-recovery timer when `watch` exits on EOF:
/// if a quick `omarchy-restart-shell` brings a new watcher back within 15s,
/// parked apps stay cleanly parked; if the shell truly died, `unpark --all`
/// restores every parked app so nothing is ever orphaned frozen & invisible.
pub fn arm_disconnect_recovery_guard() {
    if !has_parked() {
        return;
    }
    let Ok(self_exe) = std::env::current_exe() else {
        return;
    };
    let Some(exe_str) = self_exe.to_str() else {
        return;
    };
    let Ok(rt) = safefs::xdg_runtime() else {
        return;
    };
    let lock_path = format!("{rt}/omarchy-task-manager/watch.lock");
    // Prefer a transient systemd --user timer; fall back to detached sh if absent.
    let script = format!(
        "sleep 15; if ! flock -n \"{lock_path}\" true 2>/dev/null; then exit 0; fi; exec \"{exe_str}\" unpark --all"
    );
    let _ = Command::new("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--unit=omarchy-tm-park-recovery",
            "--",
            "/bin/sh",
            "-c",
            &script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ids_and_specials() {
        assert!(valid_id("pk_chrome_2802_123456"));
        assert!(!valid_id(""));
        assert!(!valid_id("../bad"));
        assert!(!valid_id("a;b"));
        assert!(valid_parked_special("special:tm-parked-pk_chrome_1-0"));
        assert!(!valid_parked_special("special:minimized"));
        assert!(!valid_parked_special("special:tm-parked-a;b"));
    }

    #[test]
    fn clamp_floating_rect_keeps_window_on_monitor() {
        let mut mons = BTreeMap::new();
        mons.insert(0, ("DP-1".to_string(), [0, 0, 1920, 1080]));
        let (at, sz) = clamp_floating_rect([2500, 1200], [800, 600], "HDMI-1", &mons);
        assert_eq!(sz, [800, 600]);
        assert_eq!(at, [1120, 480]);
    }

    #[test]
    fn parked_entry_json_roundtrip() {
        let entry = ParkedEntry {
            id: "pk_chrome_100_000001".to_string(),
            app: "chrome".to_string(),
            title: "GitHub".to_string(),
            class: "google-chrome".to_string(),
            desktop_id: "google-chrome".to_string(),
            pid: 100,
            start: 42,
            exe: "/opt/google/chrome/chrome".to_string(),
            cgroup: "/user.slice/user-1000.slice/user@1000.service/app.slice/app-chrome.scope".to_string(),
            frozen: true,
            ram_mb: 1500,
            saved_ram_mb: 900,
            parked_at: 1700000000,
            parked_at_ticks: 500000,
            windows: vec![ParkedWindow {
                address: "0x1234abcd".to_string(),
                stable_id: "win-1".to_string(),
                special_ws: "special:tm-parked-pk_chrome_100_000001-0".to_string(),
                title: "GitHub".to_string(),
                class: "google-chrome".to_string(),
                ws: 2,
                monitor: "DP-1".to_string(),
                mon_rect: [0, 0, 1920, 1080],
                floating: true,
                pinned: false,
                fullscreen: 0,
                fullscreen_client: 0,
                at: [100, 120],
                size: [900, 700],
                thumb: String::new(),
            }],
        };
        let v = entry.to_value();
        let parsed = ParkedEntry::from_value(&v).expect("roundtrip");
        assert_eq!(parsed, entry);
    }
}
