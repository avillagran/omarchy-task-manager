//! App Parking ("Aparcar / Shelve") + Persistent Shelf + Lazy Restore + Ghost Windows.
//!
//! Polite, 100% rootless app hibernation:
//! - Captures window topology (workspace, monitor, floating, geometry), desktop
//!   entry / sanitized argv (never env vars or secret flags), working directory
//!   (walking to child shell cwd for terminals), and freed RAM/GPU accounting.
//! - Closes apps politely via Hyprland `hl.dsp.window.close` (or graceful main-PID
//!   SIGTERM for multi-window browsers so all windows save together). Never
//!   escalates to SIGKILL.
//! - Distinguishes three outcomes cleanly:
//!   1. `parked`: windows closed AND processes exited -> persisted to `shelf.json` (0600).
//!   2. `prompting`: a window stayed open (e.g. unsaved changes modal) -> focuses
//!      that window and aborts cleanly.
//!   3. `tray_alive`: windows closed but process stays in background tray ->
//!      returns details so the UI can offer an explicit "Quit completely & park"
//!      action (`park-quit`), which sends graceful SIGTERM only on user click.
//! - `shelf.json` lives in `safefs::state()` (`~/.local/state/omarchy-task-manager`),
//!   so parked apps survive reboots and wake lazily on click.

use crate::hypr;
use crate::json::{self, Value};
use crate::safefs;
use crate::sys;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SHELF_FILE: &str = "shelf.json";
const SHELF_LOCK: &str = "shelf.lock";
const SHELF_CAP: u64 = 512 * 1024;
const MAX_ENTRIES: usize = 64;
const CLOSE_TIMEOUT_MS: u64 = 4000;
const EXIT_GRACE_MS: u64 = 7500;
const QUIT_TIMEOUT_MS: u64 = 3500;
const WAKE_PLACE_TIMEOUT_MS: u64 = 2400;

/// Metadata cached for zero-cost `state` / `watch` inclusion.
static SHELF_CACHE: Mutex<Option<(Option<(u64, i64, i64, u64)>, String)>> = Mutex::new(None);

#[derive(Clone, Debug, PartialEq)]
pub struct ShelfEntry {
    pub id: String,
    pub app: String,
    pub title: String,
    pub class: String,
    pub desktop_id: String,
    pub argv: Vec<String>,
    pub cwd: String,
    pub adapter: String,
    pub fidelity: String,
    pub workspace: i64,
    pub workspace_name: String,
    pub monitor: String,
    pub floating: bool,
    pub fullscreen: i64,
    pub at: [i64; 2],
    pub size: [i64; 2],
    pub freed_ram_mb: u64,
    pub freed_gpu_mb: u64,
    pub parked_at: u64,
    pub ghost: bool,
    pub tray_alive: bool,
    pub tray_pid: u64,
    pub note: String,
}

impl ShelfEntry {
    pub fn to_value(&self) -> Value {
        let argv_vals: Vec<Value> = self.argv.iter().map(|s| Value::String(s.clone())).collect();
        let at_val = Value::Array(vec![Value::from(self.at[0]), Value::from(self.at[1])]);
        let size_val = Value::Array(vec![Value::from(self.size[0]), Value::from(self.size[1])]);
        json!({
            "id": self.id.clone(),
            "app": self.app.clone(),
            "title": self.title.clone(),
            "class": self.class.clone(),
            "desktop_id": self.desktop_id.clone(),
            "argv": Value::Array(argv_vals),
            "cwd": self.cwd.clone(),
            "adapter": self.adapter.clone(),
            "fidelity": self.fidelity.clone(),
            "workspace": self.workspace,
            "workspace_name": self.workspace_name.clone(),
            "monitor": self.monitor.clone(),
            "floating": self.floating,
            "fullscreen": self.fullscreen,
            "at": at_val,
            "size": size_val,
            "freed_ram_mb": self.freed_ram_mb,
            "freed_gpu_mb": self.freed_gpu_mb,
            "parked_at": self.parked_at,
            "ghost": self.ghost,
            "tray_alive": self.tray_alive,
            "tray_pid": self.tray_pid,
            "note": self.note.clone()
        })
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let id = v.get("id")?.as_str()?.to_string();
        if !valid_id(&id) {
            return None;
        }
        let app = v.get("app")?.as_str()?.to_string();
        if app.is_empty() || app.len() > 128 {
            return None;
        }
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
            .take(160)
            .collect();
        let argv: Vec<String> = v
            .get("argv")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .take(32)
                    .map(|s| s.chars().take(512).collect())
                    .collect()
            })
            .unwrap_or_default();
        let cwd = v
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(512)
            .collect();
        let adapter = v
            .get("adapter")
            .and_then(Value::as_str)
            .unwrap_or("generic")
            .to_string();
        let fidelity = v
            .get("fidelity")
            .and_then(Value::as_str)
            .unwrap_or("low")
            .to_string();
        let workspace = v.get("workspace").and_then(Value::as_i64).unwrap_or(1);
        let workspace_name = v
            .get("workspace_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(64)
            .collect();
        let monitor = v
            .get("monitor")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(64)
            .collect();
        let floating = v.get("floating").and_then(Value::as_bool).unwrap_or(false);
        let fullscreen = v.get("fullscreen").and_then(Value::as_i64).unwrap_or(0);
        let at_arr = v.get("at").and_then(Value::as_array);
        let at = [
            at_arr.and_then(|a| a.first()).and_then(Value::as_i64).unwrap_or(0),
            at_arr.and_then(|a| a.get(1)).and_then(Value::as_i64).unwrap_or(0),
        ];
        let sz_arr = v.get("size").and_then(Value::as_array);
        let size = [
            sz_arr.and_then(|a| a.first()).and_then(Value::as_i64).unwrap_or(960),
            sz_arr.and_then(|a| a.get(1)).and_then(Value::as_i64).unwrap_or(640),
        ];
        let freed_ram_mb = v.get("freed_ram_mb").and_then(Value::as_u64).unwrap_or(0);
        let freed_gpu_mb = v.get("freed_gpu_mb").and_then(Value::as_u64).unwrap_or(0);
        let parked_at = v.get("parked_at").and_then(Value::as_u64).unwrap_or(0);
        let ghost = v.get("ghost").and_then(Value::as_bool).unwrap_or(false);
        let mut tray_alive = v.get("tray_alive").and_then(Value::as_bool).unwrap_or(false);
        let mut tray_pid = v.get("tray_pid").and_then(Value::as_u64).unwrap_or(0);
        // Auto-promote: if a tray/slow-shutdown app finished exiting on its own,
        // clear tray_alive so the GUI shows it as fully parked.
        if tray_alive && (tray_pid == 0 || !pid_is_alive(tray_pid)) {
            tray_alive = false;
            tray_pid = 0;
        }
        let note = v
            .get("note")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(240)
            .collect();
        Some(ShelfEntry {
            id,
            app,
            title,
            class,
            desktop_id,
            argv,
            cwd,
            adapter,
            fidelity,
            workspace,
            workspace_name,
            monitor,
            floating,
            fullscreen,
            at,
            size,
            freed_ram_mb,
            freed_gpu_mb,
            parked_at,
            ghost,
            tray_alive,
            tray_pid,
            note,
        })
    }
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn make_id(app: &str) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let clean: String = app
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect::<String>()
        .to_ascii_lowercase();
    let tag = if clean.is_empty() { "app" } else { &clean };
    format!("sh_{}_{}", tag, ts)
}

fn read_entries_from(dir: &safefs::Dir) -> Vec<ShelfEntry> {
    let Ok(bytes) = dir.read_capped(SHELF_FILE, SHELF_CAP) else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Vec::new();
    };
    let Ok(val) = json::from_str(text) else {
        return Vec::new();
    };
    let Some(arr) = val.get("entries").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(ShelfEntry::from_value)
        .take(MAX_ENTRIES)
        .collect()
}

fn write_entries_to(dir: &safefs::Dir, entries: &[ShelfEntry]) -> bool {
    let vals: Vec<Value> = entries.iter().take(MAX_ENTRIES).map(ShelfEntry::to_value).collect();
    let doc = json!({
        "v": 1,
        "entries": Value::Array(vals)
    });
    let text = doc.to_string();
    if text.len() as u64 > SHELF_CAP {
        return false;
    }
    let ok = dir.write_atomic(SHELF_FILE, text.as_bytes()).is_ok();
    if ok {
        if let Ok(mut guard) = SHELF_CACHE.lock() {
            *guard = None;
        }
    }
    ok
}

fn with_shelf_lock<T>(f: impl FnOnce(&safefs::Dir, &mut Vec<ShelfEntry>) -> T) -> Option<T> {
    let dir = safefs::state().ok()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let _lock = loop {
        match dir.try_lock(SHELF_LOCK) {
            Ok(Some(fd)) => break fd,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => return None,
        }
    };
    let mut entries = read_entries_from(&dir);
    Some(f(&dir, &mut entries))
}

/// Fast mtime-cached JSON array for inclusion in `build_state_json`.
pub fn cached_entries_json() -> String {
    let Ok(dir) = safefs::state() else {
        return "[]".to_string();
    };
    let key = dir.meta_key(SHELF_FILE);
    if let Ok(guard) = SHELF_CACHE.lock() {
        if let Some((cached_key, ref cached_json)) = *guard {
            if cached_key == key {
                return cached_json.clone();
            }
        }
    }
    let entries = read_entries_from(&dir);
    let arr = Value::Array(entries.iter().map(ShelfEntry::to_value).collect()).to_string();
    if let Ok(mut guard) = SHELF_CACHE.lock() {
        *guard = Some((key, arr.clone()));
    }
    arr
}

/// Inspect adapter & fidelity class from window class / process name.
pub fn classify_app(class: &str, app: &str, desktop_id: &str) -> (&'static str, &'static str, &'static str) {
    let c = class.to_ascii_lowercase();
    let a = app.to_ascii_lowercase();
    let has = |list: &[&str]| list.iter().any(|k| c.contains(k) || a.contains(k));

    if has(&[
        "google-chrome",
        "chromium",
        "brave-browser",
        "brave",
        "vivaldi",
        "microsoft-edge",
        "thorium",
        "helium",
        "opera",
    ]) {
        return ("chromium", "high", "Restores browser windows & tabs");
    }
    if has(&["firefox", "librewolf", "zen-browser", "zen", "waterfox", "floorp"]) {
        return ("firefox", "high", "Restores browser session");
    }
    if has(&["t3code", "t3-code", "com.t3tools.t3code"]) {
        return ("editor", "partial", "Threads stay on disk; active agent runs stop");
    }
    if has(&[
        "code",
        "cursor",
        "zed",
        "obsidian",
        "neovide",
        "codium",
        "windsurf",
        "sublime_text",
    ]) {
        return ("editor", "high", "App restores workspace & unsaved buffers");
    }
    if has(&[
        "ghostty",
        "alacritty",
        "kitty",
        "foot",
        "wezterm",
        "konsole",
        "gnome-terminal",
    ]) {
        return (
            "terminal",
            "partial",
            "Reopens in working directory; live shell jobs stop",
        );
    }
    if has(&["spotify", "discord", "vesktop", "slack", "telegram", "signal", "whatsapp"]) {
        return ("desktop", "high", "Cloud/app state reloads on launch");
    }
    if !desktop_id.is_empty() {
        return ("desktop", "partial", "Relaunches app; internal state is app-managed");
    }
    ("generic", "low", "Relaunches process without internal RAM state")
}

/// Strip sensitive flags and values from argv before persisting to disk.
pub fn sanitize_argv(raw: &[String]) -> Vec<String> {
    const SECRET_KEYS: &[&str] = &[
        "token",
        "password",
        "passwd",
        "secret",
        "api-key",
        "apikey",
        "api_key",
        "auth",
        "bearer",
        "cookie",
        "session-key",
        "private-key",
        "access-key",
    ];
    let mut out = Vec::new();
    let mut skip_next = false;
    for (idx, arg) in raw.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if idx == 0 {
            out.push(arg.clone());
            continue;
        }
        let lower = arg.to_ascii_lowercase();
        if lower.starts_with('-') {
            if let Some((k, _)) = lower.split_once('=') {
                if SECRET_KEYS.iter().any(|sk| k.contains(sk)) {
                    continue;
                }
            } else if SECRET_KEYS.iter().any(|sk| lower.contains(sk)) {
                skip_next = true;
                continue;
            }
        }
        if out.len() >= 32 {
            break;
        }
        out.push(arg.chars().take(512).collect());
    }
    out
}

/// Parse a `.desktop` Exec= value into argv tokens without invoking a shell,
/// stripping freedesktop field codes (%u, %U, %f, %F, %i, %c, %k, etc.) and
/// leading `env KEY=VAL` wrappers.
pub fn parse_desktop_exec(exec: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;

    for ch in exec.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => escape = true,
                _ => cur.push(ch),
            }
            continue;
        }
        match ch {
            '\\' => escape = true,
            '\'' => in_single = true,
            '"' => in_double = true,
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }

    // Drop leading `env` and `KEY=VALUE` assignments so we never run env/shell tricks.
    let mut i = 0;
    if tokens.first().map(String::as_str) == Some("env") {
        i = 1;
        while i < tokens.len() && tokens[i].contains('=') && !tokens[i].starts_with('-') {
            i += 1;
        }
    }

    let mut out = Vec::new();
    for tok in tokens.into_iter().skip(i) {
        if tok.len() == 2 && tok.starts_with('%') {
            continue;
        }
        if tok == "%%" {
            out.push("%".to_string());
            continue;
        }
        out.push(tok);
    }
    out
}

/// Unescape systemd unit instance fragments like `app-com.google.Chrome-2740.scope`
/// or `app-gnome-org.gnome.Nautilus-123.scope` into a candidate `.desktop` id.
pub fn desktop_id_from_unit(unit: &str) -> Option<String> {
    let body = unit.strip_prefix("app-")?;
    let body = body
        .strip_suffix(".scope")
        .or_else(|| body.strip_suffix(".service"))?;
    // Strip trailing `-<digits>` or `@<instance>`
    let stem = if let Some((head, tail)) = body.rsplit_once('-') {
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_hexdigit()) {
            head
        } else {
            body
        }
    } else {
        body
    };
    let stem = stem.split('@').next().unwrap_or(stem);
    // Strip launcher prefix like `flatpak-`, `gnome-`, `hyprland-`, `uwsm-`
    let cleaned = stem
        .strip_prefix("uwsm-")
        .or_else(|| stem.strip_prefix("hyprland-"))
        .or_else(|| stem.strip_prefix("gnome-"))
        .unwrap_or(stem);
    if cleaned.is_empty() {
        return None;
    }
    // Decode basic systemd `\x2d` -> `-`
    let decoded = cleaned.replace("\\x2d", "-");
    if decoded.ends_with(".desktop") {
        Some(decoded)
    } else {
        Some(format!("{decoded}.desktop"))
    }
}

fn desktop_search_dirs() -> Vec<String> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(format!("{home}/.local/share/applications"));
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_DIRS") {
        for part in xdg.split(':') {
            if !part.is_empty() {
                dirs.push(format!("{}/applications", part.trim_end_matches('/')));
            }
        }
    } else {
        dirs.push("/usr/local/share/applications".to_string());
        dirs.push("/usr/share/applications".to_string());
    }
    dirs
}

fn read_desktop_exec_for_id(desktop_id: &str) -> Option<Vec<String>> {
    if desktop_id.is_empty() || desktop_id.contains('/') || desktop_id.contains("..") {
        return None;
    }
    for dir in desktop_search_dirs() {
        let p = Path::new(&dir).join(desktop_id);
        let Ok(text) = fs::read_to_string(&p) else {
            continue;
        };
        if let Some(argv) = extract_desktop_exec_from_text(&text) {
            return Some(argv);
        }
    }
    None
}

fn extract_desktop_exec_from_text(text: &str) -> Option<Vec<String>> {
    let mut in_entry = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_entry = t == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(rest) = t.strip_prefix("Exec=") {
            let argv = parse_desktop_exec(rest.trim());
            if !argv.is_empty() {
                return Some(argv);
            }
        }
    }
    None
}

fn find_desktop_for_class(unit: &str, class: &str, app: &str) -> (String, Option<Vec<String>>) {
    // 1. Try systemd scope unit name first.
    if let Some(id) = desktop_id_from_unit(unit) {
        if let Some(argv) = read_desktop_exec_for_id(&id) {
            return (id, Some(argv));
        }
        let lower = id.to_ascii_lowercase();
        if lower != id {
            if let Some(argv) = read_desktop_exec_for_id(&lower) {
                return (lower, Some(argv));
            }
        }
    }
    // 2. Try direct `<class>.desktop` and `<app>.desktop`.
    for cand in [class, app] {
        let c = cand.trim();
        if c.is_empty() || c.contains('/') {
            continue;
        }
        for name in [format!("{c}.desktop"), format!("{}.desktop", c.to_ascii_lowercase())] {
            if let Some(argv) = read_desktop_exec_for_id(&name) {
                return (name, Some(argv));
            }
        }
    }
    // 3. Scan StartupWMClass in application desktop files (bounded).
    let target_c = class.to_ascii_lowercase();
    if !target_c.is_empty() {
        let mut scanned = 0usize;
        for dir in desktop_search_dirs() {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for ent in rd.flatten() {
                if scanned >= 400 {
                    break;
                }
                let fname = ent.file_name();
                let Some(name) = fname.to_str() else {
                    continue;
                };
                if !name.ends_with(".desktop") {
                    continue;
                }
                scanned += 1;
                let Ok(text) = fs::read_to_string(ent.path()) else {
                    continue;
                };
                let mut in_entry = false;
                let mut matched = false;
                for line in text.lines() {
                    let t = line.trim();
                    if t.starts_with('[') {
                        in_entry = t == "[Desktop Entry]";
                        continue;
                    }
                    if !in_entry {
                        continue;
                    }
                    if let Some(wm) = t.strip_prefix("StartupWMClass=") {
                        if wm.trim().eq_ignore_ascii_case(&target_c) {
                            matched = true;
                            break;
                        }
                    }
                }
                if matched {
                    if let Some(argv) = extract_desktop_exec_from_text(&text) {
                        return (name.to_string(), Some(argv));
                    }
                }
            }
        }
    }
    (String::new(), None)
}

fn read_proc_argv(pid: u64) -> Vec<String> {
    let Some(raw) = safefs::read_kernel(&format!("/proc/{pid}/cmdline"), 32 * 1024) else {
        return Vec::new();
    };
    let parts: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    sanitize_argv(&parts)
}

fn read_proc_cwd(pid: u64) -> String {
    fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .filter(|s| s.starts_with('/'))
        .unwrap_or_default()
}

/// For terminals, walk immediate child processes to find the active shell's cwd.
fn resolve_terminal_cwd(pid: u64) -> String {
    if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
        for t in tasks.flatten() {
            let p = t.path().join("children");
            if let Ok(text) = fs::read_to_string(p) {
                for tok in text.split_whitespace() {
                    if let Ok(cpid) = tok.parse::<u64>() {
                        let cwd = read_proc_cwd(cpid);
                        if !cwd.is_empty() && cwd != "/" {
                            return cwd;
                        }
                    }
                }
            }
        }
    }
    read_proc_cwd(pid)
}

#[derive(Clone, Debug)]
struct RawClient {
    address: String,
    pid: u64,
    class: String,
    initial_class: String,
    title: String,
    workspace: i64,
    workspace_name: String,
    monitor_id: i64,
    floating: bool,
    fullscreen: i64,
    at: [i64; 2],
    size: [i64; 2],
}

fn query_raw_clients() -> Vec<RawClient> {
    let Some(val) = hypr::query("j/clients") else {
        return Vec::new();
    };
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for c in arr {
        let addr = c.get("address").and_then(Value::as_str).unwrap_or("").to_string();
        if !hypr::valid_address(&addr) {
            continue;
        }
        let pid = c.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let title = c.get("title").and_then(Value::as_str).unwrap_or("").to_string();
        if title.starts_with(crate::veil::VEIL_PREFIX) || title.starts_with("tm-ghost:") {
            continue;
        }
        let class = c.get("class").and_then(Value::as_str).unwrap_or("").to_string();
        let initial_class = c
            .get("initialClass")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let ws_obj = c.get("workspace");
        let workspace = ws_obj.and_then(|w| w.get("id")).and_then(Value::as_i64).unwrap_or(1);
        let workspace_name = ws_obj
            .and_then(|w| w.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let monitor_id = c.get("monitor").and_then(Value::as_i64).unwrap_or(0);
        let floating = c.get("floating").and_then(Value::as_bool).unwrap_or(false);
        let fullscreen = c.get("fullscreen").and_then(Value::as_i64).unwrap_or(0);
        let at_arr = c.get("at").and_then(Value::as_array);
        let at = [
            at_arr.and_then(|a| a.first()).and_then(Value::as_i64).unwrap_or(0),
            at_arr.and_then(|a| a.get(1)).and_then(Value::as_i64).unwrap_or(0),
        ];
        let sz_arr = c.get("size").and_then(Value::as_array);
        let size = [
            sz_arr.and_then(|a| a.first()).and_then(Value::as_i64).unwrap_or(960),
            sz_arr.and_then(|a| a.get(1)).and_then(Value::as_i64).unwrap_or(640),
        ];
        out.push(RawClient {
            address: addr,
            pid,
            class,
            initial_class,
            title,
            workspace,
            workspace_name,
            monitor_id,
            floating,
            fullscreen,
            at,
            size,
        });
    }
    out
}

fn monitor_names() -> BTreeMap<i64, String> {
    let mut map = BTreeMap::new();
    if let Some(val) = hypr::query("j/monitors") {
        if let Some(arr) = val.as_array() {
            for m in arr {
                if let (Some(id), Some(name)) = (
                    m.get("id").and_then(Value::as_i64),
                    m.get("name").and_then(Value::as_str),
                ) {
                    map.insert(id, name.to_string());
                }
            }
        }
    }
    map
}

fn family_members(pid: u64) -> (Vec<u64>, String) {
    if let Some((cgpath, unit)) = crate::proc_cgroup(pid) {
        if crate::scope_safe_to_freeze(&cgpath, &unit) {
            if let Some(pids) = crate::scope_all_procs(&cgpath) {
                if !pids.is_empty() {
                    return (pids, unit);
                }
            }
        }
        return (vec![pid], unit);
    }
    (vec![pid], String::new())
}

fn is_crashpad_helper(pid: u64) -> bool {
    let Some(raw) = safefs::read_kernel(&format!("/proc/{pid}/comm"), 128) else {
        return false;
    };
    let c = String::from_utf8_lossy(&raw).trim().to_ascii_lowercase();
    c.contains("crashpad")
}

fn family_alive_pids(members: &[u64], unit: &str, cgpath: Option<&str>) -> Vec<u64> {
    let raw = if let Some(cg) = cgpath {
        if !unit.is_empty() {
            crate::scope_all_procs(cg).unwrap_or_else(|| members.to_vec())
        } else {
            members.to_vec()
        }
    } else {
        members.to_vec()
    };
    raw.into_iter()
        .filter(|&p| pid_is_alive(p) && !is_crashpad_helper(p))
        .collect()
}

fn pid_is_alive(pid: u64) -> bool {
    let Some(raw) = safefs::read_kernel(&format!("/proc/{pid}/stat"), 4096) else {
        return false;
    };
    let text = String::from_utf8_lossy(&raw);
    let Some((_, rest)) = text.rsplit_once(')') else {
        return false;
    };
    let state = rest.trim_start().chars().next().unwrap_or('Z');
    state != 'Z' && state != 'X'
}

fn is_self_or_protected(pid: u64, class: &str, app: &str) -> bool {
    if crate::is_protected_pid(pid) || crate::is_protected_comm(app) {
        return true;
    }
    let c = class.to_ascii_lowercase();
    let a = app.to_ascii_lowercase();
    c.contains("quickshell")
        || a.contains("quickshell")
        || c == "omarchy-task-manager"
        || a == "task-manager"
}

fn measure_family_mem(pids: &[u64]) -> (u64, u64) {
    let mut rss_kb = 0u64;
    let mut gpu_kb = 0u64;
    for &p in pids {
        if let Some(raw) = safefs::read_kernel(&format!("/proc/{p}/status"), 16384) {
            let s = String::from_utf8_lossy(&raw);
            for line in s.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    if let Some(n) = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()) {
                        rss_kb += n;
                    }
                    break;
                }
            }
        }
        // Best-effort DRM resident memory via fdinfo
        if let Ok(fds) = fs::read_dir(format!("/proc/{p}/fdinfo")) {
            let mut seen_clients = BTreeSet::new();
            for ent in fds.flatten().take(128) {
                if let Ok(txt) = fs::read_to_string(ent.path()) {
                    let mut cid = String::new();
                    let mut res_kb = 0u64;
                    for line in txt.lines() {
                        if let Some(v) = line.strip_prefix("drm-client-id:") {
                            cid = v.trim().to_string();
                        } else if let Some(v) = line.strip_prefix("drm-resident-memory:")
                            .or_else(|| line.strip_prefix("drm-resident-vram:"))
                            .or_else(|| line.strip_prefix("drm-resident-gtt:"))
                        {
                            let mut it = v.split_whitespace();
                            if let Some(num) = it.next().and_then(|x| x.parse::<u64>().ok()) {
                                let unit = it.next().unwrap_or("KiB");
                                res_kb += match unit {
                                    "MiB" => num * 1024,
                                    "GiB" => num * 1024 * 1024,
                                    "B" => num / 1024,
                                    _ => num,
                                };
                            }
                        }
                    }
                    if res_kb > 0 && (cid.is_empty() || seen_clients.insert(cid)) {
                        gpu_kb += res_kb;
                    }
                }
            }
        }
    }
    (rss_kb / 1024, gpu_kb / 1024)
}

fn build_candidate_entry(pid: u64, ghost: bool) -> Result<(ShelfEntry, Vec<RawClient>, Vec<u64>, Option<String>, String), String> {
    let cg_info = crate::proc_cgroup(pid);
    let cgpath = cg_info.as_ref().and_then(|(cg, u)| {
        crate::scope_safe_to_freeze(cg, u).then(|| cg.clone())
    });
    let (members, unit) = family_members(pid);
    let member_set: BTreeSet<u64> = members.iter().copied().collect();

    let all_clients = query_raw_clients();
    let app_wins: Vec<RawClient> = all_clients
        .into_iter()
        .filter(|w| member_set.contains(&w.pid))
        .collect();

    let primary = app_wins.first().cloned();
    let comm = safefs::read_kernel(&format!("/proc/{pid}/comm"), 256)
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_default();
    let class = primary
        .as_ref()
        .map(|w| {
            if !w.class.is_empty() {
                w.class.clone()
            } else {
                w.initial_class.clone()
            }
        })
        .unwrap_or_default();
    let app = if !class.is_empty() {
        class.clone()
    } else if !comm.is_empty() {
        comm.clone()
    } else {
        format!("pid-{pid}")
    };

    if is_self_or_protected(pid, &class, &app) {
        return Err("protected_process".to_string());
    }

    let (desktop_id, desktop_argv) = find_desktop_for_class(&unit, &class, &app);
    let (adapter, fidelity, note) = classify_app(&class, &app, &desktop_id);

    let mut argv = desktop_argv.unwrap_or_else(|| read_proc_argv(pid));
    if argv.is_empty() && !comm.is_empty() {
        argv.push(comm);
    }
    if adapter == "chromium" && !argv.iter().any(|a| a == "--restore-last-session") {
        argv.push("--restore-last-session".to_string());
    }

    let cwd = if adapter == "terminal" {
        resolve_terminal_cwd(pid)
    } else {
        read_proc_cwd(pid)
    };

    let mon_map = monitor_names();
    let (freed_ram_mb, freed_gpu_mb) = measure_family_mem(&members);

    let entry = ShelfEntry {
        id: make_id(&app),
        app: app.clone(),
        title: primary.as_ref().map(|w| w.title.clone()).unwrap_or_else(|| app.clone()),
        class,
        desktop_id,
        argv,
        cwd,
        adapter: adapter.to_string(),
        fidelity: fidelity.to_string(),
        workspace: primary.as_ref().map(|w| w.workspace).unwrap_or(1),
        workspace_name: primary
            .as_ref()
            .map(|w| w.workspace_name.clone())
            .unwrap_or_else(|| "1".to_string()),
        monitor: primary
            .as_ref()
            .and_then(|w| mon_map.get(&w.monitor_id).cloned())
            .unwrap_or_default(),
        floating: primary.as_ref().map(|w| w.floating).unwrap_or(false),
        fullscreen: primary.as_ref().map(|w| w.fullscreen).unwrap_or(0),
        at: primary.as_ref().map(|w| w.at).unwrap_or([0, 0]),
        size: primary.as_ref().map(|w| w.size).unwrap_or([960, 640]),
        freed_ram_mb,
        freed_gpu_mb,
        parked_at: now_unix(),
        ghost,
        tray_alive: false,
        tray_pid: 0,
        note: note.to_string(),
    };

    Ok((entry, app_wins, members, cgpath, unit))
}

fn commit_entry(entry: &ShelfEntry) -> bool {
    with_shelf_lock(|dir, entries| {
        entries.retain(|e| e.id != entry.id);
        entries.insert(0, entry.clone());
        if entries.len() > MAX_ENTRIES {
            entries.truncate(MAX_ENTRIES);
        }
        write_entries_to(dir, entries)
    })
    .unwrap_or(false)
}

fn park_one_internal(pid: u64, ghost: bool, force_tray_sigterm: bool) -> Value {
    // If the app is currently frozen, thaw it first so it can handle polite close & save session.
    let _ = crate::thaw_family(pid);
    thread::sleep(Duration::from_millis(120));

    let (entry, app_wins, members, cgpath, unit) = match build_candidate_entry(pid, ghost) {
        Ok(x) => x,
        Err(reason) => {
            return json!({
                "ok": false,
                "status": "error",
                "reason": reason
            });
        }
    };

    if entry.argv.is_empty() {
        return json!({
            "ok": false,
            "status": "error",
            "reason": "no_launch_recipe",
            "app": entry.app
        });
    }

    let member_set: BTreeSet<u64> = members.iter().copied().collect();

    if force_tray_sigterm {
        // Explicit user-confirmed graceful quit for an app already in tray (no windows).
        // Uses SIGTERM only — NEVER SIGKILL.
        for &p in &members {
            if let Ok(fd) = sys::Pidfd::open(p) {
                let _ = fd.signal(sys::SIGTERM);
            }
        }
        let deadline = Instant::now() + Duration::from_millis(QUIT_TIMEOUT_MS);
        while Instant::now() < deadline {
            if family_alive_pids(&members, &unit, cgpath.as_deref()).is_empty() {
                let saved = commit_entry(&entry);
                return json!({
                    "ok": saved,
                    "status": if saved { "parked" } else { "error" },
                    "entry": entry.to_value()
                });
            }
            thread::sleep(Duration::from_millis(120));
        }
        let alive = family_alive_pids(&members, &unit, cgpath.as_deref());
        let (ram_mb, gpu_mb) = measure_family_mem(&alive);
        return json!({
            "ok": false,
            "status": "tray_alive",
            "pid": pid,
            "app": entry.app,
            "rss_mb": ram_mb,
            "gpu_mb": gpu_mb,
            "reason": "still_alive_after_sigterm"
        });
    }

    // Polite close:
    // - Multi-window Chromium/Firefox: send graceful SIGTERM to the single browser
    //   root PID so all windows are recorded in the session instead of only the last one.
    // - All other apps (and single-window browsers): polite Hyprland closewindow.
    let multi_browser =
        (entry.adapter == "chromium" || entry.adapter == "firefox") && app_wins.len() > 1;
    if multi_browser {
        let root_pid = members.iter().copied().min().unwrap_or(pid);
        if let Ok(fd) = sys::Pidfd::open(root_pid) {
            let _ = fd.signal(sys::SIGTERM);
        }
    } else if !app_wins.is_empty() {
        let cmds: Vec<String> = app_wins
            .iter()
            .filter(|w| hypr::valid_address(&w.address))
            .map(|w| format!(r#"dispatch hl.dsp.window.close({{ window = "address:{}" }})"#, w.address))
            .collect();
        if !cmds.is_empty() {
            let _ = hypr::batch(&cmds);
        }
    } else {
        // Already has no windows (tray process)
        return json!({
            "ok": false,
            "status": "tray_alive",
            "pid": pid,
            "app": entry.app.clone(),
            "rss_mb": entry.freed_ram_mb,
            "gpu_mb": entry.freed_gpu_mb,
            "entry": entry.to_value()
        });
    }

    // Wait up to CLOSE_TIMEOUT_MS for Hyprland windows to disappear, then up to
    // EXIT_GRACE_MS for slow-flushing browsers/Electron apps to finish exiting.
    let win_deadline = Instant::now() + Duration::from_millis(CLOSE_TIMEOUT_MS);
    let mut wins_closed_at: Option<Instant> = None;
    loop {
        let alive = family_alive_pids(&members, &unit, cgpath.as_deref());
        if alive.is_empty() {
            let mut done = entry;
            done.tray_alive = false;
            done.tray_pid = 0;
            let saved = commit_entry(&done);
            return json!({
                "ok": saved,
                "status": if saved { "parked" } else { "error" },
                "entry": done.to_value()
            });
        }

        let rem_wins: Vec<RawClient> = query_raw_clients()
            .into_iter()
            .filter(|w| member_set.contains(&w.pid))
            .collect();

        if rem_wins.is_empty() {
            let closed_at = *wins_closed_at.get_or_insert_with(Instant::now);
            if closed_at.elapsed() >= Duration::from_millis(EXIT_GRACE_MS) {
                // Windows closed cleanly, but app stayed alive in background/tray:
                // STILL commit to shelf.json with tray_alive=true so the user NEVER
                // loses recovery in the GUI and can click "Quit & park" or "Wake".
                let (ram_mb, gpu_mb) = measure_family_mem(&alive);
                let mut tray_entry = entry;
                tray_entry.tray_alive = true;
                tray_entry.tray_pid = alive.iter().copied().min().unwrap_or(pid);
                let _ = commit_entry(&tray_entry);
                return json!({
                    "ok": false,
                    "status": "tray_alive",
                    "id": tray_entry.id.clone(),
                    "pid": tray_entry.tray_pid,
                    "app": tray_entry.app.clone(),
                    "rss_mb": ram_mb,
                    "gpu_mb": gpu_mb,
                    "entry": tray_entry.to_value()
                });
            }
        } else if Instant::now() >= win_deadline {
            // At least one window is still open (e.g., unsaved changes prompt).
            // Never save to shelf and never force-kill: focus and abort cleanly.
            let w = &rem_wins[0];
            if hypr::valid_address(&w.address) {
                let _ = hypr::dispatch(&format!(r#"hl.dsp.focus({{ window = "address:{}" }})"#, w.address));
            }
            return json!({
                "ok": false,
                "status": "prompting",
                "pid": pid,
                "app": entry.app,
                "addr": w.address.clone(),
                "title": w.title.clone(),
                "reason": "window_still_open"
            });
        }
        thread::sleep(Duration::from_millis(120));
    }
}

/// Gracefully quit an existing tray_alive shelf entry by ID (SIGTERM only, never
/// SIGKILL). If the background process already exited on its own, promotes the
/// entry to fully parked cleanly instead of failing.
pub fn cmd_park_quit_entry(id: &str) {
    if !valid_id(id) {
        println!("{}", json!({"ok": false, "status": "error", "reason": "bad_id"}));
        return;
    }
    let entry = safefs::state()
        .ok()
        .and_then(|d| read_entries_from(&d).into_iter().find(|e| e.id == id));
    let Some(mut entry) = entry else {
        println!("{}", json!({"ok": false, "status": "error", "reason": "not_found"}));
        return;
    };
    if entry.tray_pid > 1 && pid_is_alive(entry.tray_pid) {
        let cg_info = crate::proc_cgroup(entry.tray_pid);
        let cgpath = cg_info
            .as_ref()
            .and_then(|(cg, u)| crate::scope_safe_to_freeze(cg, u).then(|| cg.clone()));
        let (members, unit) = family_members(entry.tray_pid);
        for &p in &members {
            if let Ok(fd) = sys::Pidfd::open(p) {
                let _ = fd.signal(sys::SIGTERM);
            }
        }
        let deadline = Instant::now() + Duration::from_millis(QUIT_TIMEOUT_MS);
        while Instant::now() < deadline {
            if family_alive_pids(&members, &unit, cgpath.as_deref()).is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(120));
        }
        let alive = family_alive_pids(&members, &unit, cgpath.as_deref());
        if !alive.is_empty() {
            let (ram_mb, gpu_mb) = measure_family_mem(&alive);
            println!(
                "{}",
                json!({
                    "ok": false,
                    "status": "tray_alive",
                    "id": entry.id,
                    "pid": entry.tray_pid,
                    "app": entry.app,
                    "rss_mb": ram_mb,
                    "gpu_mb": gpu_mb,
                    "reason": "still_alive_after_sigterm"
                })
            );
            return;
        }
    }
    entry.tray_alive = false;
    entry.tray_pid = 0;
    let saved = commit_entry(&entry);
    println!(
        "{}",
        json!({
            "ok": saved,
            "status": if saved { "parked" } else { "error" },
            "entry": entry.to_value()
        })
    );
}

pub fn cmd_shelf() {
    let entries = safefs::state()
        .ok()
        .map(|d| read_entries_from(&d))
        .unwrap_or_default();
    let total_ram: u64 = entries.iter().map(|e| e.freed_ram_mb).sum();
    let total_gpu: u64 = entries.iter().map(|e| e.freed_gpu_mb).sum();
    let out = json!({
        "entries": Value::Array(entries.iter().map(ShelfEntry::to_value).collect()),
        "total_ram_mb": total_ram,
        "total_gpu_mb": total_gpu
    });
    println!("{out}");
}

pub fn cmd_park(pid: u64, ghost: bool) {
    let res = park_one_internal(pid, ghost, false);
    println!("{res}");
}

pub fn cmd_park_quit(pid: u64, ghost: bool) {
    let res = park_one_internal(pid, ghost, true);
    println!("{res}");
}

pub fn cmd_park_session(ghost: bool) {
    let all_clients = query_raw_clients();
    let mut seen_scopes: BTreeSet<String> = BTreeSet::new();
    let mut targets: Vec<u64> = Vec::new();
    for c in &all_clients {
        if c.pid <= 1 {
            continue;
        }
        let app = if !c.class.is_empty() { &c.class } else { &c.initial_class };
        if is_self_or_protected(c.pid, &c.class, app) {
            continue;
        }
        let key = crate::proc_cgroup(c.pid)
            .filter(|(cg, u)| crate::scope_safe_to_freeze(cg, u))
            .map(|(_, u)| u)
            .unwrap_or_else(|| format!("pid:{}", c.pid));
        if seen_scopes.insert(key) {
            targets.push(c.pid);
        }
    }

    let mut parked = Vec::new();
    let mut prompting = Vec::new();
    let mut tray_alive = Vec::new();
    let mut freed_ram = 0u64;
    let mut freed_gpu = 0u64;

    for pid in targets {
        let r = park_one_internal(pid, ghost, false);
        match r.get("status").and_then(Value::as_str) {
            Some("parked") => {
                if let Some(ent) = r.get("entry") {
                    freed_ram += ent.get("freed_ram_mb").and_then(Value::as_u64).unwrap_or(0);
                    freed_gpu += ent.get("freed_gpu_mb").and_then(Value::as_u64).unwrap_or(0);
                    parked.push(ent.clone());
                }
            }
            Some("prompting") => prompting.push(r),
            Some("tray_alive") => tray_alive.push(r),
            _ => {}
        }
    }

    let all_clear = prompting.is_empty() && tray_alive.is_empty();
    let out = json!({
        "ok": all_clear,
        "parked": Value::Array(parked),
        "prompting": Value::Array(prompting),
        "tray_alive": Value::Array(tray_alive),
        "freed_ram_mb": freed_ram,
        "freed_gpu_mb": freed_gpu
    });
    println!("{out}");
}

pub fn cmd_wake(id: &str) {
    if !valid_id(id) {
        println!("{}", json!({"ok": false, "reason": "bad_id"}));
        return;
    }
    let entry = safefs::state()
        .ok()
        .and_then(|d| read_entries_from(&d).into_iter().find(|e| e.id == id));
    let Some(entry) = entry else {
        println!("{}", json!({"ok": false, "reason": "not_found"}));
        return;
    };
    if entry.argv.is_empty() {
        println!("{}", json!({"ok": false, "reason": "empty_argv"}));
        return;
    }

    let before_addrs: BTreeSet<String> = query_raw_clients().into_iter().map(|c| c.address).collect();

    let mut cmd = Command::new(&entry.argv[0]);
    if entry.argv.len() > 1 {
        cmd.args(&entry.argv[1..]);
    }
    if !entry.cwd.is_empty() && Path::new(&entry.cwd).is_dir() {
        cmd.current_dir(&entry.cwd);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| sys::new_session());
    }

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            println!(
                "{}",
                json!({"ok": false, "reason": "spawn_failed", "error": e.to_string()})
            );
            return;
        }
    };
    let child_pid = child.id() as u64;

    // Remove from shelf now that launch succeeded.
    let _ = with_shelf_lock(|dir, entries| {
        entries.retain(|e| e.id != id);
        write_entries_to(dir, entries)
    });

    // Best-effort workspace & floating geometry restore once the window maps.
    let target_class = entry.class.to_ascii_lowercase();
    let deadline = Instant::now() + Duration::from_millis(WAKE_PLACE_TIMEOUT_MS);
    let mut placed = false;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(150));
        let now_clients = query_raw_clients();
        let found = now_clients.into_iter().find(|c| {
            !before_addrs.contains(&c.address)
                && (c.pid == child_pid
                    || (!target_class.is_empty()
                        && (c.class.eq_ignore_ascii_case(&target_class)
                            || c.initial_class.eq_ignore_ascii_case(&target_class))))
        });
        if let Some(w) = found {
            let mut cmds = Vec::new();
            if entry.workspace > 0 && w.workspace != entry.workspace {
                cmds.push(format!(
                    r#"dispatch hl.dsp.window.move({{ workspace = "{}", follow = false, window = "address:{}" }})"#,
                    entry.workspace, w.address
                ));
            }
            if entry.floating && !w.floating {
                cmds.push(format!(
                    r#"dispatch hl.dsp.window.float({{ window = "address:{}", action = "toggle" }})"#,
                    w.address
                ));
            }
            if entry.floating && entry.size[0] > 60 && entry.size[1] > 60 {
                cmds.push(format!(
                    r#"dispatch hl.dsp.window.resize({{ window = "address:{}", x = {}, y = {} }})"#,
                    w.address, entry.size[0], entry.size[1]
                ));
                cmds.push(format!(
                    r#"dispatch hl.dsp.window.move({{ x = {}, y = {}, window = "address:{}" }})"#,
                    entry.at[0], entry.at[1], w.address
                ));
            }
            if !cmds.is_empty() {
                let _ = hypr::batch(&cmds);
            }
            placed = true;
            break;
        }
    }

    println!(
        "{}",
        json!({
            "ok": true,
            "id": id,
            "app": entry.app,
            "pid": child_pid,
            "placed": placed
        })
    );
}

pub fn cmd_shelf_ghost(id: &str, on: bool) {
    if !valid_id(id) {
        println!("{}", json!({"ok": false, "reason": "bad_id"}));
        return;
    }
    let updated = with_shelf_lock(|dir, entries| {
        let mut found = false;
        for e in entries.iter_mut() {
            if e.id == id {
                e.ghost = on;
                found = true;
                break;
            }
        }
        found && write_entries_to(dir, entries)
    })
    .unwrap_or(false);
    println!("{}", json!({"ok": updated, "id": id, "ghost": on}));
}

pub fn cmd_shelf_drop(id: &str) {
    if !valid_id(id) {
        println!("{}", json!({"ok": false, "reason": "bad_id"}));
        return;
    }
    let removed = with_shelf_lock(|dir, entries| {
        let before = entries.len();
        entries.retain(|e| e.id != id);
        entries.len() != before && write_entries_to(dir, entries)
    })
    .unwrap_or(false);
    println!("{}", json!({"ok": removed, "id": id}));
}

pub fn cmd_shelf_clear() {
    let cleared = with_shelf_lock(|dir, entries| {
        entries.clear();
        write_entries_to(dir, entries)
    })
    .unwrap_or(false);
    println!("{}", json!({"ok": cleared}));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_argv_strips_secrets() {
        let raw: Vec<String> = vec![
            "my-app",
            "--profile",
            "work",
            "--api-key=supersecret123",
            "--token",
            "ghp_secretvalue",
            "--password=hunter2",
            "--restore-last-session",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let clean = sanitize_argv(&raw);
        assert_eq!(
            clean,
            vec!["my-app", "--profile", "work", "--restore-last-session"]
        );
    }

    #[test]
    fn parse_desktop_exec_handles_quotes_env_and_field_codes() {
        let parsed = parse_desktop_exec(r#"env GTK_THEME=Adwaita /usr/bin/google-chrome-stable --new-window "My Profile" %U"#);
        assert_eq!(
            parsed,
            vec!["/usr/bin/google-chrome-stable", "--new-window", "My Profile"]
        );
    }

    #[test]
    fn desktop_id_from_systemd_scope_unit() {
        assert_eq!(
            desktop_id_from_unit("app-com.google.Chrome-2740.scope").as_deref(),
            Some("com.google.Chrome.desktop")
        );
        assert_eq!(
            desktop_id_from_unit("app-gnome-org.gnome.Nautilus-99.scope").as_deref(),
            Some("org.gnome.Nautilus.desktop")
        );
        assert_eq!(desktop_id_from_unit("session.slice"), None);
    }

    #[test]
    fn classify_app_adapters_and_fidelity() {
        assert_eq!(classify_app("google-chrome", "chrome", "").0, "chromium");
        assert_eq!(classify_app("google-chrome", "chrome", "").1, "high");
        assert_eq!(classify_app("com.mitchellh.ghostty", "ghostty", "").0, "terminal");
        assert_eq!(classify_app("com.mitchellh.ghostty", "ghostty", "").1, "partial");
        assert_eq!(classify_app("obsidian", "obsidian", "").0, "editor");
        assert_eq!(classify_app("obsidian", "obsidian", "").1, "high");
        assert_eq!(classify_app("unknown-bin", "unknown", "").1, "low");
    }

    #[test]
    fn shelf_persistence_roundtrip_and_ghost_toggle() {
        let dir = safefs::state().expect("test state dir");
        let entry = ShelfEntry {
            id: "sh_chrome_12345".to_string(),
            app: "chrome".to_string(),
            title: "Docs".to_string(),
            class: "google-chrome".to_string(),
            desktop_id: "google-chrome.desktop".to_string(),
            argv: vec!["google-chrome-stable".to_string(), "--restore-last-session".to_string()],
            cwd: "/tmp".to_string(),
            adapter: "chromium".to_string(),
            fidelity: "high".to_string(),
            workspace: 2,
            workspace_name: "2".to_string(),
            monitor: "eDP-1".to_string(),
            floating: false,
            fullscreen: 0,
            at: [10, 44],
            size: [1400, 900],
            freed_ram_mb: 1420,
            freed_gpu_mb: 280,
            parked_at: 1797500000,
            ghost: false,
            tray_alive: false,
            tray_pid: 0,
            note: "Restores browser windows & tabs".to_string(),
        };
        assert!(write_entries_to(&dir, &[entry.clone()]));
        let loaded = read_entries_from(&dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0], entry);

        // Toggle ghost
        let mut e2 = loaded[0].clone();
        e2.ghost = true;
        assert!(write_entries_to(&dir, &[e2]));
        let loaded2 = read_entries_from(&dir);
        assert!(loaded2[0].ghost);

        // Clear
        assert!(write_entries_to(&dir, &[]));
        assert!(read_entries_from(&dir).is_empty());
    }
}
