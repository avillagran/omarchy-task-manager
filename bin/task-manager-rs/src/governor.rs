//! Memory governor: keep the desktop fluid BEFORE memory runs out.
//!
//! The freeze watchdog acts at real scarcity, when the system is already
//! thrashing. On a 16 GB Asahi box that point arrives many times a day, and
//! the biggest windowed app (the user's browser) is always the one frozen,
//! while the real growth comes from windowless batch work (agent builds,
//! linkers, test runners). macOS avoids this by squeezing background work
//! early; the governor does the same with cgroup v2 knobs we own (the whole
//! user@UID.service subtree is delegated to the user, no root needed):
//!
//! * batch (windowless scopes: agents, builds) -> memory.high, tightened a
//!   few % per tick while pressure is elevated, plus memory.reclaim with
//!   swappiness=180 so their cold anonymous pages reach zram even though
//!   Omarchy sets vm.swappiness=1;
//! * services (windowless .service units) -> squeezed only when critical,
//!   gently reclaimed when elevated;
//! * helpers (windowless scopes of a windowed app: a browser's renderers) ->
//!   never squeezed (the browser would livelock), reclaimed early, and even
//!   while their app has the focus when memory is critical;
//! * idle windowed apps -> memory.reclaim chunks after an idle period that
//!   scales with the machine's RAM (MemProfile);
//! * the session (compositor, shell), the focused window's own scope and
//!   anything frozen by us are never touched.
//!
//! Every limit we set is recorded in governor.json with the value it
//! replaced, and restored when pressure clears, on daemon start, and by
//! `task-manager governor-release`, and when the shell that runs the
//! watchdog goes away (watch --lifeline).

use crate::json::{Map, Value};
use crate::{
    cg_reclaim, cg_write, clients, comm, focus_state, marker_units, mem_info, monitors, pref_num,
    pref_str, read_trim, runtime, swap_free_mb, user_root, vm_swappiness, FocusState, CGROOT,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::time::{Duration, Instant};

pub const MIB: u64 = 1024 * 1024;
/// A limited leaf stalling this much on its own memory (memory.pressure
/// some avg10) is at its working set: loosen instead of squeezing into a
/// livelock.
const SELF_PSI_HOLD: f64 = 25.0;
/// Reclaim from a leaf that is refaulting this much would only churn.
pub const SELF_PSI_NO_RECLAIM: f64 = 10.0;
/// Tighter refault cutoff during elevated pressure: stop before thrashing.
pub const SELF_PSI_NO_RECLAIM_ELEVATED: f64 = 3.0;
/// Per-leaf proactive reclaim chunk cap per tick (elevated / critical).
const RECLAIM_CHUNK_ELEVATED: u64 = 64 * MIB;
const RECLAIM_CHUNK_CRITICAL: u64 = 128 * MIB;
/// How long a leaf's peak usage keeps protecting it (floor = peak / 2).
const PEAK_WINDOW: Duration = Duration::from_secs(120);
/// Emergency sweep: one memory.reclaim write, and the wall-clock deadline.
const SWEEP_CHUNK: u64 = 256 * MIB;
const SWEEP_DEADLINE: Duration = Duration::from_millis(1500);
/// memory.reclaim swappiness (Linux 6.8+): how hard anonymous pages are
/// preferred over file cache. vm.swappiness is 1 on Omarchy (>= 12 GB),
/// which leaves Chrome/Electron/Rust heaps resident without these.
pub const SWAPPINESS_ELEVATED: u32 = 180;
pub const SWAPPINESS_CRITICAL: u32 = 200;
/// Interpreters, shells and launchers: sharing one of these names with a
/// window says nothing about being that app (a build's `bash`/`python3`
/// next to some windowed script), so the comm-family rule skips them.
pub const GENERIC_COMMS: &[&str] = &[
    "bash", "sh", "dash", "zsh", "fish", "env", "nice", "timeout", "make", "python", "python3",
    "node", "bun", "deno", "perl", "ruby", "java", "uwsm",
];

/// Processes that make a leaf untouchable wherever it lives.
pub const PROTECT_COMMS: &[&str] = &[
    "Hyprland",
    "quickshell",
    "qs",
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "hyprlock",
    "hypridle",
    "uwsm",
    "dbus-broker",
    "dbus-daemon",
    "hermes",
    "task-manager",
    "hyprland-dialog",
];

/// Compilers, linkers, bundlers and coding agents: a windowless leaf running
/// one is batch work even when it shares a name with some window.
const BUILD_COMMS: &[&str] = &[
    "rustc", "cargo", "cc1", "cc1plus", "clang", "clang++", "ld", "lld", "mold", "cmake",
    "ninja", "javac", "gradle", "tsc", "esbuild", "webpack", "vite", "claude", "codex", "gemini",
];

// ---------- RAM-adaptive profile ----------

/// Thresholds and budgets scaled to the machine's RAM: 8 GB has no slack
/// for a 120 s idle wait, 64 GB should not reclaim at 25% free.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MemProfile {
    pub total_mb: u64,
    /// Watchdog default (used-RAM %), when the user saved no watchMaxRam.
    pub default_max_ram_pct: u32,
    pub elevated_enter: f64,
    pub elevated_exit: f64,
    pub critical_enter: f64,
    pub critical_exit: f64,
    /// Batch/service leaves smaller than this are not worth limiting.
    pub min_leaf_mb: u64,
    /// memory.high never goes below this: a squeezed build must still progress.
    pub floor_mb: u64,
    /// Unfocused this long, a windowed app counts as idle (per level).
    pub idle_elevated_s: u64,
    pub idle_critical_s: u64,
    /// Per-tick proactive reclaim budget (per level).
    pub budget_elevated_mb: u64,
    pub budget_critical_mb: u64,
    /// Most of an idle app pushed out per idle period (% of its usage).
    pub idle_cap_pct_elevated: u64,
    pub idle_cap_pct_critical: u64,
    /// memory.high of a scope we froze (its pages drain to zram).
    pub freeze_floor_mb: u64,
    /// Byte budget of one emergency sweep.
    pub sweep_budget_mb: u64,
}

impl MemProfile {
    pub fn for_total_mb(total_mb: u64) -> MemProfile {
        let q = total_mb / 4;
        if total_mb <= 8192 {
            MemProfile {
                total_mb,
                default_max_ram_pct: 88,
                elevated_enter: 28.0,
                elevated_exit: 34.0,
                critical_enter: 16.0,
                critical_exit: 20.0,
                min_leaf_mb: 96,
                floor_mb: 128,
                idle_elevated_s: 45,
                idle_critical_s: 15,
                budget_elevated_mb: 256,
                budget_critical_mb: 512,
                idle_cap_pct_elevated: 50,
                idle_cap_pct_critical: 80,
                freeze_floor_mb: 32,
                sweep_budget_mb: q.max(512),
            }
        } else if total_mb <= 20480 {
            MemProfile {
                total_mb,
                default_max_ram_pct: 90,
                elevated_enter: 25.0,
                elevated_exit: 30.0,
                critical_enter: 14.0,
                critical_exit: 18.0,
                min_leaf_mb: 128,
                floor_mb: 192,
                idle_elevated_s: 60,
                idle_critical_s: 20,
                budget_elevated_mb: 384,
                budget_critical_mb: 768,
                idle_cap_pct_elevated: 50,
                idle_cap_pct_critical: 80,
                freeze_floor_mb: 48,
                sweep_budget_mb: q.max(1024),
            }
        } else if total_mb <= 40960 {
            MemProfile {
                total_mb,
                default_max_ram_pct: 92,
                elevated_enter: 20.0,
                elevated_exit: 25.0,
                critical_enter: 11.0,
                critical_exit: 15.0,
                min_leaf_mb: 256,
                floor_mb: 256,
                idle_elevated_s: 90,
                idle_critical_s: 30,
                budget_elevated_mb: 512,
                budget_critical_mb: 1024,
                idle_cap_pct_elevated: 45,
                idle_cap_pct_critical: 75,
                freeze_floor_mb: 64,
                sweep_budget_mb: q.max(2048),
            }
        } else {
            MemProfile {
                total_mb,
                default_max_ram_pct: 94,
                elevated_enter: 15.0,
                elevated_exit: 20.0,
                critical_enter: 8.0,
                critical_exit: 11.0,
                min_leaf_mb: 384,
                floor_mb: 256,
                idle_elevated_s: 120,
                idle_critical_s: 45,
                budget_elevated_mb: 768,
                budget_critical_mb: 1536,
                idle_cap_pct_elevated: 40,
                idle_cap_pct_critical: 70,
                freeze_floor_mb: 96,
                sweep_budget_mb: q.min(12288),
            }
        }
    }

    /// This machine's profile (MemTotal read once per process).
    pub fn current() -> MemProfile {
        static TOTAL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        MemProfile::for_total_mb(*TOTAL.get_or_init(|| mem_info().0))
    }

    /// Adapt this RAM profile for the user's governorProfile preference and
    /// live kernel swappiness / free swap.
    /// - "auto": on <= 16 GB class machines with vm.swappiness <= 10 and free
    ///   zram/swap, start gentle background reclaim slightly earlier so cold
    ///   app.slice pages compress before cache thrashing.
    /// - "proactive": early zram compression for cold background apps.
    /// - "conservative": minimal intervention (preserves local-AI working sets).
    pub fn tuned(mut self, profile: &str, swappiness: Option<u32>, free_swap_mb: u64) -> MemProfile {
        match profile {
            "proactive" => {
                self.elevated_enter = (self.elevated_enter + 8.0).min(38.0);
                self.elevated_exit = (self.elevated_exit + 8.0).min(44.0);
                self.idle_elevated_s = (self.idle_elevated_s / 2).max(15);
                self.idle_critical_s = (self.idle_critical_s / 2).max(10);
                self.budget_elevated_mb = self.budget_elevated_mb * 3 / 2;
                self.budget_critical_mb = self.budget_critical_mb * 3 / 2;
            }
            "conservative" => {
                self.elevated_enter = (self.elevated_enter - 6.0).max(self.critical_enter + 3.0);
                self.elevated_exit = (self.elevated_exit - 6.0).max(self.elevated_enter + 4.0);
                self.idle_elevated_s = (self.idle_elevated_s * 2).min(240);
                self.idle_critical_s = (self.idle_critical_s * 2).min(90);
                self.budget_elevated_mb = (self.budget_elevated_mb / 2).max(128);
                self.budget_critical_mb = (self.budget_critical_mb / 2).max(256);
            }
            _ => {
                if self.total_mb <= 20480
                    && swappiness.is_some_and(|s| s <= 10)
                    && free_swap_mb >= 1024
                {
                    self.elevated_enter = (self.elevated_enter + 4.0).min(36.0);
                    self.elevated_exit = (self.elevated_exit + 4.0).min(42.0);
                    self.idle_elevated_s = (self.idle_elevated_s * 2 / 3).max(20);
                }
            }
        }
        self
    }

    pub fn min_leaf_bytes(&self) -> u64 {
        self.min_leaf_mb * MIB
    }
    pub fn floor_bytes(&self) -> u64 {
        self.floor_mb * MIB
    }
    pub fn freeze_floor_bytes(&self) -> u64 {
        self.freeze_floor_mb * MIB
    }
    pub fn sweep_budget_bytes(&self) -> u64 {
        self.sweep_budget_mb * MIB
    }

    pub fn budget(&self, level: Level) -> u64 {
        match level {
            Level::Calm => 0,
            Level::Elevated => self.budget_elevated_mb * MIB,
            Level::Critical => self.budget_critical_mb * MIB,
        }
    }

    /// Most reclaimed from one idle app per idle period:
    /// clamp(cur * pct / 100, min_leaf, sweep budget).
    pub fn idle_cap(&self, cur: u64, level: Level) -> u64 {
        let pct = if level == Level::Critical {
            self.idle_cap_pct_critical
        } else {
            self.idle_cap_pct_elevated
        };
        let lo = self.min_leaf_bytes();
        let hi = self.sweep_budget_bytes().max(lo);
        (cur / 100 * pct).clamp(lo, hi)
    }

    pub fn summary(&self) -> String {
        format!(
            "profile: {} MB RAM, watchdog default {}% used, elevated <{}% (exit {}%), critical <{}% (exit {}%), \
             leaf>={} MB, floor {} MB, idle {}s/{}s, budget {}/{} MB, idle cap {}%/{}%, freeze floor {} MB, sweep {} MB",
            self.total_mb,
            self.default_max_ram_pct,
            self.elevated_enter,
            self.elevated_exit,
            self.critical_enter,
            self.critical_exit,
            self.min_leaf_mb,
            self.floor_mb,
            self.idle_elevated_s,
            self.idle_critical_s,
            self.budget_elevated_mb,
            self.budget_critical_mb,
            self.idle_cap_pct_elevated,
            self.idle_cap_pct_critical,
            self.freeze_floor_mb,
            self.sweep_budget_mb
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Calm,
    Elevated,
    Critical,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Calm => "calm",
            Level::Elevated => "elevated",
            Level::Critical => "critical",
        }
    }
}

/// System pressure level with hysteresis (no flapping around a threshold),
/// on the profile's thresholds. Sustained stalls count only with RAM getting
/// tight (within 8 points of the elevated threshold).
pub fn level(p: &MemProfile, avail_pct: f64, psi_some: f64, prev: Level) -> Level {
    let critical = match prev {
        Level::Critical => avail_pct < p.critical_exit,
        _ => avail_pct < p.critical_enter,
    };
    if critical {
        return Level::Critical;
    }
    let elevated = match prev {
        Level::Calm => avail_pct < p.elevated_enter || (avail_pct < p.elevated_enter + 8.0 && psi_some >= 20.0),
        _ => avail_pct < p.elevated_exit || psi_some >= 10.0,
    };
    if elevated {
        Level::Elevated
    } else {
        Level::Calm
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    /// Session, audio, our own daemon, user-excluded tools: never touched.
    Protected,
    /// Holds the focused window's process itself.
    Foreground,
    /// Holds windows, not focused.
    Interactive,
    /// Windowless scope (agents, builds, transient scopes).
    Batch,
    /// Windowless scope of a windowed app (a browser's renderers).
    Helper,
    /// Windowless service unit.
    Service,
}

fn worker_unit(unit: &str) -> bool {
    unit.contains("-acp-") || unit.contains("-agent") || unit.contains("worker")
}

/// `focus_pid`: the leaf holds the focused window's pid. `win_pid`: it holds
/// some window's pid. `win_comm`: it shares a (non-generic) comm with a
/// window living elsewhere (the browser-renderer split).
pub fn classify(path: &str, comms: &[String], focus_pid: bool, win_pid: bool, win_comm: bool) -> Class {
    if path.contains("/session.slice/")
        || path.ends_with("/init.scope")
        || path.contains("omarchy-task-manager")
        || comms.iter().any(|c| PROTECT_COMMS.contains(&c.as_str()))
    {
        return Class::Protected;
    }
    if focus_pid {
        return Class::Foreground;
    }
    if win_pid {
        return Class::Interactive;
    }
    let unit = path.rsplit('/').next().unwrap_or(path);
    if unit.ends_with(".service") {
        // Omarchy's prewarmed browser service holds the browser's live
        // renderer tabs: treat it as that browser's Helper (never memory.high
        // squeezed, never reclaimed while focused).
        if win_comm && unit.contains("browser-prewarm") {
            return Class::Helper;
        }
        return Class::Service;
    }
    if !win_comm || worker_unit(unit) || comms.iter().any(|c| BUILD_COMMS.contains(&c.as_str())) {
        Class::Batch
    } else {
        Class::Helper
    }
}

/// What the governor may do to a leaf of `class` at `level`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Policy {
    /// memory.high may be tightened.
    pub squeeze: bool,
    pub reclaim: Option<ReclaimPolicy>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReclaimPolicy {
    pub swappiness: u32,
    /// Seconds without focus (of the leaf or its app) before reclaiming.
    pub min_idle_s: u64,
    /// Half-size chunks (the app is in use).
    pub gentle: bool,
    /// Bounded per idle period (windowed apps and their helpers).
    pub per_idle_cap: bool,
    /// Sort key: lower goes first.
    pub prio: u8,
}

/// `app_focused`: the leaf or its app (same comm) holds the focus.
pub fn policy(class: Class, level: Level, app_focused: bool, p: &MemProfile) -> Policy {
    let none = Policy { squeeze: false, reclaim: None };
    if level == Level::Calm {
        return none;
    }
    let crit = level == Level::Critical;
    let swp = if crit { SWAPPINESS_CRITICAL } else { SWAPPINESS_ELEVATED };
    let r = |swappiness, min_idle_s, gentle, per_idle_cap, prio| {
        Some(ReclaimPolicy { swappiness, min_idle_s, gentle, per_idle_cap, prio })
    };
    match class {
        Class::Protected | Class::Foreground => none,
        Class::Batch => Policy { squeeze: true, reclaim: r(SWAPPINESS_ELEVATED, 0, false, false, 0) },
        Class::Service => {
            let reclaim = match (app_focused, crit) {
                (true, true) => r(swp, 0, true, true, 1),
                (true, false) => None,
                (false, _) => r(SWAPPINESS_ELEVATED, if crit { 0 } else { p.idle_elevated_s / 2 }, true, true, 1),
            };
            Policy { squeeze: crit && !app_focused, reclaim }
        }
        Class::Helper => {
            let reclaim = match (app_focused, crit) {
                // Background tabs of the browser in use: only when critical.
                (true, true) => r(swp, 0, true, true, 0),
                (true, false) => None,
                (false, true) => r(swp, 0, false, true, 0),
                (false, false) => r(swp, p.idle_elevated_s / 2, false, true, 0),
            };
            Policy { squeeze: false, reclaim }
        }
        Class::Interactive => {
            let idle = if crit { p.idle_critical_s } else { p.idle_elevated_s };
            Policy { squeeze: false, reclaim: r(swp, idle, false, true, 2) }
        }
    }
}

/// Leaves the emergency sweep may reclaim from (the focused window's own
/// leaf is excluded by pid before this).
pub fn sweep_eligible(class: Class, aggressive: bool) -> bool {
    match class {
        Class::Protected | Class::Foreground => false,
        Class::Batch | Class::Service | Class::Interactive => true,
        Class::Helper => aggressive,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum HighAction {
    Keep,
    Set(u64),
    Release,
}

/// Next memory.high for a leaf. `high` None = currently unlimited ("max").
/// `squeeze` = this class is eligible at the current level.
/// `peak` = the leaf's recent peak (see Governor::recent_peak): a build's
/// working set is its peak concurrency, not the dip between two jobs, so the
/// limit never goes below half of it.
pub fn next_high(
    cur: u64,
    high: Option<u64>,
    level: Level,
    squeeze: bool,
    self_psi: f64,
    peak: u64,
    p: &MemProfile,
) -> HighAction {
    if !squeeze {
        // Loosen gradually: dropping a tight limit at once lets the leaf
        // balloon straight back and re-create the pressure we just cleared.
        let Some(h) = high else {
            return HighAction::Keep;
        };
        let next = h + (h / 4).max(64 * MIB);
        return if next >= cur + 512 * MIB {
            HighAction::Release
        } else {
            HighAction::Set(next)
        };
    }
    if high.is_none() && cur < p.min_leaf_bytes() {
        return HighAction::Keep;
    }
    if self_psi >= SELF_PSI_HOLD {
        return match high {
            Some(h) => HighAction::Set(h + h / 16),
            None => HighAction::Keep,
        };
    }
    // Tighten only while the leaf presses on its limit; one that dropped
    // well below it (jobs ended) already gave memory back.
    if let Some(h) = high {
        if cur < h / 10 * 9 {
            return HighAction::Keep;
        }
    }
    let factor = if level == Level::Critical { 0.92 } else { 0.97 };
    let base = high.unwrap_or(cur);
    let floor = p.floor_bytes().max(peak.max(cur) / 2);
    let target = ((base as f64 * factor) as u64).max(floor);
    match high {
        Some(h) if target >= h => HighAction::Keep,
        None if target >= cur => HighAction::Keep,
        _ => HighAction::Set(target),
    }
}

/// Proactive reclaim chunk for one leaf this tick (0 = skip).
pub fn reclaim_chunk(cur: u64, self_psi: f64, budget_left: u64, level: Level, gentle: bool, p: &MemProfile) -> u64 {
    let psi_cap = if level == Level::Critical { SELF_PSI_NO_RECLAIM } else { SELF_PSI_NO_RECLAIM_ELEVATED };
    if cur < p.min_leaf_bytes() || self_psi >= psi_cap {
        return 0;
    }
    let mut max = if level == Level::Critical { RECLAIM_CHUNK_CRITICAL } else { RECLAIM_CHUNK_ELEVATED };
    if gentle {
        max /= 2;
    }
    (cur / 20).min(max).min(budget_left)
}

// ---------- cgroup I/O ----------

/// Leaf cgroups (paths relative to CGROOT) under the delegated user subtree.
fn leaves() -> Vec<String> {
    fn walk(rel: &str, out: &mut Vec<String>, depth: u32) {
        if out.len() >= 4096 {
            return;
        }
        let Ok(rd) = fs::read_dir(format!("{CGROOT}{rel}")) else {
            return;
        };
        let mut has_child = false;
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) && depth < 8 {
                has_child = true;
                walk(&format!("{rel}/{}", e.file_name().to_string_lossy()), out, depth + 1);
            }
        }
        if !has_child {
            out.push(rel.to_string());
        }
    }
    let mut out = Vec::new();
    walk(&user_root(), &mut out, 0);
    out
}

fn read_u64(rel: &str, file: &str) -> u64 {
    read_trim(&format!("{CGROOT}{rel}/{file}"))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn read_high(rel: &str) -> Option<u64> {
    read_trim(&format!("{CGROOT}{rel}/memory.high")).and_then(|s| s.parse().ok())
}

fn self_psi(rel: &str) -> f64 {
    read_trim(&format!("{CGROOT}{rel}/memory.pressure"))
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("some"))
                .and_then(|l| l.split_whitespace().find_map(|t| t.strip_prefix("avg10=")))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0.0)
}

fn procs(rel: &str) -> Vec<u64> {
    read_trim(&format!("{CGROOT}{rel}/cgroup.procs"))
        .map(|s| s.lines().filter_map(|l| l.parse().ok()).collect())
        .unwrap_or_default()
}

fn frozen(rel: &str) -> bool {
    read_trim(&format!("{CGROOT}{rel}/cgroup.events"))
        .map(|s| s.lines().any(|l| l == "frozen 1"))
        .unwrap_or(false)
        || read_trim(&format!("{CGROOT}{rel}/cgroup.freeze")).as_deref() == Some("1")
}

fn write_high(rel: &str, value: &str) -> bool {
    cg_write(rel, "memory.high", value)
}

fn unit_of(rel: &str) -> String {
    rel.rsplit('/').next().unwrap_or(rel).to_string()
}

/// Human label for a leaf: its biggest process's comm, plus the unit.
fn label(rel: &str, pids: &[u64]) -> String {
    let biggest = pids
        .iter()
        .max_by_key(|p| crate::rss_kb(**p))
        .map(|p| comm(*p))
        .unwrap_or_default();
    if biggest.is_empty() {
        unit_of(rel)
    } else {
        biggest
    }
}

/// What the compositor says right now: window pids, their non-generic
/// comms, the focused pid and its comm.
struct Desktop {
    blind: bool,
    windowed: BTreeSet<u64>,
    windowed_comms: BTreeSet<String>,
    focus_state: FocusState,
    focus: Option<u64>,
    focus_comm: Option<String>,
}

fn desktop() -> Desktop {
    let mons = monitors();
    let windowed: BTreeSet<u64> = clients(&mons).iter().map(|w| w.pid).collect();
    // No compositor answer (restarting, hung, stale signature) = we cannot
    // tell windows from background: everything would look like batch.
    let blind = mons.is_empty() || windowed.is_empty();
    // A browser splits across scopes (window pid moved to its own scope,
    // renderers left in the launcher's): sharing a comm with a window marks
    // a windowless leaf as that app's helper.
    let windowed_comms: BTreeSet<String> = windowed
        .iter()
        .map(|p| comm(*p))
        .filter(|c| !GENERIC_COMMS.contains(&c.as_str()))
        .collect();
    let focus_state = focus_state();
    let focus = focus_state.pid();
    let focus_comm = focus.map(comm).filter(|c| !GENERIC_COMMS.contains(&c.as_str()));
    Desktop { blind, windowed, windowed_comms, focus_state, focus, focus_comm }
}

impl Desktop {
    /// (class, focus pid here, app focused) of a leaf.
    fn facts(&self, rel: &str, pids: &[u64], comms: &[String]) -> (Class, bool, bool) {
        let focus_pid = self.focus.map(|f| pids.contains(&f)).unwrap_or(false);
        let app_focused = focus_pid || self.focus_comm.as_ref().map(|c| comms.contains(c)).unwrap_or(false);
        let win_pid = pids.iter().any(|p| self.windowed.contains(p));
        let win_comm = comms.iter().any(|c| self.windowed_comms.contains(c));
        (classify(rel, comms, focus_pid, win_pid, win_comm), focus_pid, app_focused)
    }
}

// ---------- persisted state ----------

const STATE: &str = "governor.json";

fn read_state() -> Value {
    runtime()
        .and_then(|d| d.read_string(STATE))
        .and_then(|t| crate::json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn write_state(v: &Value) {
    if let Some(d) = runtime() {
        let _ = d.write_atomic(STATE, v.to_string().as_bytes());
    }
}

/// cgroup -> (memory.high it had before us, value we last wrote).
type Owned = BTreeMap<String, (String, u64)>;

fn load_saved() -> Owned {
    let v = read_state();
    let mut out = BTreeMap::new();
    if let Some(m) = v.get("saved").and_then(|s| s.as_object()) {
        for (k, val) in m.iter().take(4096) {
            if !crate::cg_path_ok(k) {
                continue;
            }
            // Restored values are only "max" or a byte count.
            let orig = val
                .get("orig")
                .and_then(|o| o.as_str())
                .filter(|o| *o == "max" || (!o.is_empty() && o.len() <= 20 && o.bytes().all(|c| c.is_ascii_digit())))
                .unwrap_or("max");
            let wrote = val.get("wrote").and_then(|w| w.as_u64()).unwrap_or(0);
            out.insert(k.clone(), (orig.to_string(), wrote));
        }
    }
    out
}

fn saved_json(saved: &Owned) -> Value {
    let m: Map = saved
        .iter()
        .map(|(k, (o, w))| (k.clone(), json!({"orig": o, "wrote": w})))
        .collect();
    Value::Object(m)
}

/// Restore every limit we set (daemon start/stop, governor-release). Only
/// values still equal to what we wrote: anything else was changed since by
/// someone else (thaw, the user) and is theirs now.
pub fn release_all() -> usize {
    let saved = load_saved();
    let skip: BTreeSet<String> = marker_units().into_iter().collect();
    let mut n = 0;
    for (rel, (orig, wrote)) in &saved {
        // A unit frozen by us owns its memory.high (freeze squeeze); thaw
        // restores it, so leave it alone here.
        if skip.contains(&unit_of(rel)) || read_high(rel) != Some(*wrote) {
            continue;
        }
        if write_high(rel, orig) {
            n += 1;
        }
    }
    write_state(&json!({
        "level": "calm",
        "enabled": true,
        "saved": json!({}),
        "limited": Vec::<Value>::new(),
        "reclaimed_mb": 0
    }));
    n
}

// ---------- the controller ----------

struct Cand {
    rel: String,
    cur: u64,
    psi: f64,
    idle: Duration,
    pol: ReclaimPolicy,
}

pub struct Governor {
    level: Level,
    profile: MemProfile,
    saved: Owned,
    last_focus: BTreeMap<String, Instant>,
    /// Bytes reclaimed from a leaf since it (or its app) was last focused.
    idle_reclaimed: BTreeMap<String, u64>,
    /// (peak memory.current, when it was set): decays after PEAK_WINDOW.
    recent_peak: BTreeMap<String, (u64, Instant)>,
    started: Instant,
    reclaimed_total: u64,
}

impl Governor {
    pub fn new() -> Self {
        let n = release_all();
        if n > 0 {
            eprintln!("governor: restored {n} memory.high limit(s) left by a previous run");
        }
        let profile = MemProfile::current();
        eprintln!("governor: {}", profile.summary());
        Governor {
            level: Level::Calm,
            profile,
            saved: BTreeMap::new(),
            last_focus: BTreeMap::new(),
            idle_reclaimed: BTreeMap::new(),
            recent_peak: BTreeMap::new(),
            started: Instant::now(),
            reclaimed_total: 0,
        }
    }

    pub fn level(&self) -> Level {
        self.level
    }

    fn peak(&mut self, rel: &str, cur: u64, now: Instant) -> u64 {
        let e = self.recent_peak.entry(rel.to_string()).or_insert((cur, now));
        if cur >= e.0 || now.duration_since(e.1) > PEAK_WINDOW {
            *e = (cur, now);
        }
        e.0
    }

    fn mode() -> String {
        if pref_num("governor", 1.0) <= 0.0 {
            return "off".to_string();
        }
        let p = pref_str("governorProfile", "auto");
        if matches!(p.as_str(), "auto" | "proactive" | "conservative" | "off") {
            p
        } else {
            "auto".to_string()
        }
    }

    /// One control step (call every ~2s).
    pub fn tick(&mut self, avail_pct: f64, psi_some: f64) {
        let mode = Self::mode();
        if mode == "off" {
            self.level = Level::Calm;
            if !self.saved.is_empty() {
                release_all();
                self.saved.clear();
                eprintln!("governor: disabled by pref, limits released");
            }
            self.write_status(&[], false);
            return;
        }
        let swp = u32::try_from(vm_swappiness()).ok();
        let p = self.profile.tuned(&mode, swp, swap_free_mb());
        // TM_GOV_LEVEL pins the level (testing), like the other TM_* knobs.
        let lvl = match std::env::var("TM_GOV_LEVEL").as_deref() {
            Ok("calm") => Level::Calm,
            Ok("elevated") => Level::Elevated,
            Ok("critical") => Level::Critical,
            _ => level(&p, avail_pct, psi_some, self.level),
        };
        if lvl != self.level {
            eprintln!(
                "governor: {} -> {} ({avail_pct:.1}% avail, psi_some {psi_some:.1})",
                self.level.as_str(),
                lvl.as_str()
            );
            self.level = lvl;
        }

        let desk = desktop();
        let ours_frozen: BTreeSet<String> = marker_units().into_iter().collect();
        let now = Instant::now();

        let mut limited: Vec<(String, String, u64, u64)> = Vec::new(); // (unit, label, cur, high)
        let mut budget = p.budget(lvl);
        let mut cands: Vec<Cand> = Vec::new();
        let mut live: BTreeSet<String> = BTreeSet::new();

        for rel in leaves() {
            let pids = procs(&rel);
            if pids.is_empty() {
                continue;
            }
            live.insert(rel.clone());
            let comms: Vec<String> = pids.iter().map(|p| comm(*p)).collect();
            let (class, _, app_focused) = desk.facts(&rel, &pids, &comms);
            if app_focused {
                self.last_focus.insert(rel.clone(), now);
                if !(class == Class::Helper && lvl == Level::Critical) {
                    self.idle_reclaimed.remove(&rel);
                }
            }
            if frozen(&rel) || ours_frozen.contains(&unit_of(&rel)) {
                continue;
            }
            let cur = read_u64(&rel, "memory.current");
            let high = read_high(&rel);
            let psi = self_psi(&rel);

            // Only drive limits we own; a user-set memory.high is theirs.
            // Ours = still holding exactly the value we wrote (a thaw or the
            // user may have rewritten it since).
            let ours = match self.saved.get(&rel) {
                Some((_, w)) => high == Some(*w),
                None => false,
            };
            if !ours && self.saved.remove(&rel).is_some() {
                self.persist();
            }
            if high.is_some() && !ours {
                continue;
            }
            let pol = policy(class, lvl, app_focused, &p);
            // Blind: only releases are safe.
            if let (Some(r), false) = (pol.reclaim, desk.blind) {
                let since = self.last_focus.get(&rel).copied().unwrap_or(self.started);
                let idle = now.duration_since(since);
                if idle.as_secs() >= r.min_idle_s {
                    cands.push(Cand { rel: rel.clone(), cur, psi, idle, pol: r });
                }
            }
            let squeeze = !desk.blind && pol.squeeze;
            if !squeeze && !ours {
                continue;
            }
            // Leaving an eligible class (e.g. the user focused it): free it
            // at once, the user is waiting on it. Helpers are never squeezed
            // (a throttled renderer livelocks the browser).
            let action = if ours
                && matches!(class, Class::Foreground | Class::Interactive | Class::Helper | Class::Protected)
            {
                HighAction::Release
            } else {
                let peak = self.peak(&rel, cur, now);
                next_high(cur, high, lvl, squeeze, psi, peak, &p)
            };
            match action {
                HighAction::Keep => {
                    if let Some(h) = high {
                        limited.push((unit_of(&rel), label(&rel, &pids), cur, h));
                    }
                }
                HighAction::Set(v) => {
                    // The kernel stores memory.high in whole pages; a value
                    // aligned to 64 KiB reads back exactly on 4K/16K/64K
                    // pages, which is how ownership is recognised.
                    let v = v & !(64 * 1024 - 1);
                    // Record ownership BEFORE the write: a daemon killed in
                    // between must still find (and restore) this limit.
                    let orig = self
                        .saved
                        .get(&rel)
                        .map(|(o, _)| o.clone())
                        .unwrap_or_else(|| "max".to_string());
                    self.saved.insert(rel.clone(), (orig, v));
                    self.persist();
                    if !ours {
                        eprintln!(
                            "governor: limiting {} ({}, {} MB) at {} MB [{}]",
                            label(&rel, &pids),
                            unit_of(&rel),
                            cur / MIB,
                            v / MIB,
                            lvl.as_str()
                        );
                    }
                    if write_high(&rel, &v.to_string()) {
                        limited.push((unit_of(&rel), label(&rel, &pids), cur, v));
                    }
                }
                HighAction::Release => {
                    let orig = self
                        .saved
                        .get(&rel)
                        .map(|(o, _)| o.clone())
                        .unwrap_or_else(|| "max".into());
                    write_high(&rel, &orig);
                    self.saved.remove(&rel);
                    self.persist();
                    eprintln!("governor: released {} ({})", label(&rel, &pids), unit_of(&rel));
                }
            }
        }
        // Leaves that vanished (scope ended) take their limit with them.
        self.saved.retain(|k, _| live.contains(k));
        self.last_focus.retain(|k, _| live.contains(k));
        self.idle_reclaimed.retain(|k, _| live.contains(k));
        self.recent_peak.retain(|k, _| live.contains(k));

        // Proactive reclaim: batch work and helpers first, then idle apps;
        // longest idle, then biggest.
        cands.sort_by_key(|c| (c.pol.prio, std::cmp::Reverse(c.idle.as_secs() / 60), std::cmp::Reverse(c.cur)));
        for c in cands {
            if budget == 0 {
                break;
            }
            let done = self.idle_reclaimed.get(&c.rel).copied().unwrap_or(0);
            let left = if c.pol.per_idle_cap {
                p.idle_cap(c.cur, lvl).saturating_sub(done).min(budget)
            } else {
                budget
            };
            let chunk = reclaim_chunk(c.cur, c.psi, left, lvl, c.pol.gentle, &p);
            if chunk == 0 {
                continue;
            }
            // EAGAIN (could not reclaim it all) is normal; count what moved.
            let freed = cg_reclaim(&c.rel, chunk, c.pol.swappiness);
            self.reclaimed_total += freed;
            if c.pol.per_idle_cap {
                *self.idle_reclaimed.entry(c.rel.clone()).or_insert(0) += chunk;
            }
            budget = budget.saturating_sub(chunk);
        }
        self.write_status(&limited, true);
    }

    /// Ownership only (status untouched): called right before each write.
    fn persist(&self) {
        let mut v = read_state();
        v["saved"] = saved_json(&self.saved);
        write_state(&v);
    }

    fn write_status(&self, limited: &[(String, String, u64, u64)], enabled: bool) {
        let saved = saved_json(&self.saved);
        let lim: Vec<Value> = limited
            .iter()
            .map(|(u, n, c, h)| {
                json!({"unit": crate::cap_str(u), "name": crate::cap_str(n), "cur_mb": c / MIB, "high_mb": h / MIB})
            })
            .collect();
        let v = json!({
            "level": self.level.as_str(),
            "enabled": enabled,
            "saved": saved,
            "limited": lim,
            "reclaimed_mb": self.reclaimed_total / MIB,
        });
        write_state(&v);
    }
}

// ---------- emergency sweep ----------

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct ReclaimResult {
    /// Bytes asked of the kernel (what the budget is charged with).
    pub requested_mb: u64,
    pub reclaimed_mb: u64,
    pub avail_before_mb: u64,
    pub avail_after_mb: u64,
    pub scopes: usize,
}

impl ReclaimResult {
    pub fn to_json(&self) -> Value {
        json!({
            "requested_mb": self.requested_mb,
            "reclaimed_mb": self.reclaimed_mb,
            "avail_before_mb": self.avail_before_mb,
            "avail_after_mb": self.avail_after_mb,
            "scopes": self.scopes
        })
    }
}

/// Reclaim-before-freeze: push the cold pages of every unfocused leaf to
/// zram/swap now (largest first, bounded chunks, 1.5 s deadline from the
/// very start, the profile's byte budget charged with what is ASKED of the
/// kernel). `aggressive` also takes the windowless helpers of the focused
/// app (a browser's background tabs). Never the session, a protected
/// process, or the focused window's own leaf; nothing at all when the
/// compositor did not answer (an empty workspace is fine: no focus to keep).
pub fn reclaim_sweep(aggressive: bool) -> ReclaimResult {
    let deadline = Instant::now() + SWEEP_DEADLINE;
    let p = MemProfile::current();
    let before = mem_info().1;
    let mut res = ReclaimResult { avail_before_mb: before, avail_after_mb: before, ..Default::default() };
    let desk = desktop();
    let focus = match sweep_focus(desk.focus_state) {
        Some(f) => f,
        None => return res,
    };
    let mut cands: Vec<(String, u64)> = Vec::new();
    for rel in leaves() {
        if Instant::now() >= deadline {
            break;
        }
        let pids = procs(&rel);
        if pids.is_empty() || focus.is_some_and(|f| pids.contains(&f)) {
            continue;
        }
        let comms: Vec<String> = pids.iter().map(|p| comm(*p)).collect();
        let (class, _, _) = desk.facts(&rel, &pids, &comms);
        let cur = read_u64(&rel, "memory.current");
        if cur >= p.min_leaf_bytes() && sweep_eligible(class, aggressive) {
            cands.push((rel, cur));
        }
    }
    cands.sort_by_key(|c| std::cmp::Reverse(c.1));
    let (requested, total, touched) = sweep_passes(&mut cands, p.sweep_budget_bytes(), p.min_leaf_bytes(), deadline, |rel, chunk| {
        cg_reclaim(rel, chunk, SWAPPINESS_CRITICAL)
    });
    res.requested_mb = requested / MIB;
    res.reclaimed_mb = total / MIB;
    res.scopes = touched;
    res.avail_after_mb = mem_info().1;
    res
}

/// What the sweep may touch given the focus: Some(Some(pid)) = everything
/// but that pid's leaf; Some(None) = empty workspace, nothing to exclude;
/// None = compositor unknown, touch nothing.
fn sweep_focus(f: FocusState) -> Option<Option<u64>> {
    match f {
        FocusState::Window(p) => Some(Some(p)),
        FocusState::Empty => Some(None),
        FocusState::Unknown => None,
    }
}

/// Up to four passes over the candidates. The budget is charged with each
/// REQUESTED chunk (not with what the kernel credits back), the freed bytes
/// credited per chunk are capped at the chunk, and the deadline is checked
/// before every write. Returns (requested, reclaimed, leaves touched).
fn sweep_passes(
    cands: &mut [(String, u64)],
    budget: u64,
    min_leaf: u64,
    deadline: Instant,
    mut reclaim: impl FnMut(&str, u64) -> u64,
) -> (u64, u64, usize) {
    let mut budget = budget;
    let (mut requested, mut total) = (0u64, 0u64);
    let mut touched: BTreeSet<String> = BTreeSet::new();
    'passes: for _ in 0..4 {
        let mut progress = false;
        for (rel, cur) in cands.iter_mut() {
            if Instant::now() >= deadline || budget == 0 {
                break 'passes;
            }
            if *cur < min_leaf {
                continue;
            }
            let chunk = SWEEP_CHUNK.min(*cur / 2).min(budget);
            if chunk == 0 {
                continue;
            }
            budget = budget.saturating_sub(chunk);
            requested += chunk;
            let freed = reclaim(rel, chunk).min(chunk);
            if freed == 0 {
                *cur = 0; // nothing left to give: skip it next pass
                continue;
            }
            progress = true;
            touched.insert(rel.clone());
            *cur = cur.saturating_sub(freed);
            total += freed;
        }
        if !progress {
            break;
        }
    }
    (requested, total, touched.len())
}

/// `task-manager governor-explain`: how every leaf >= 64 MB is classified
/// right now, and why (read-only; for debugging "why was X (not) limited").
pub fn cmd_explain() {
    let mode = Governor::mode();
    let swp = u32::try_from(vm_swappiness()).ok();
    let p = MemProfile::current().tuned(&mode, swp, swap_free_mb());
    println!("mode: {mode}  {}", p.summary());
    println!(
        "reclaim swappiness: {}",
        if crate::swappiness_supported() { "supported (or untested)" } else { "unsupported by this kernel" }
    );
    let desk = desktop();
    println!(
        "windowed comms: {:?}  focused: {:?} {:?}{}",
        desk.windowed_comms,
        desk.focus,
        desk.focus_comm,
        if desk.blind { "  [BLIND: no compositor answer]" } else { "" }
    );
    for rel in leaves() {
        let pids = procs(&rel);
        let cur = read_u64(&rel, "memory.current");
        if pids.is_empty() || cur < 64 * MIB {
            continue;
        }
        let comms: Vec<String> = pids.iter().map(|p| comm(*p)).collect();
        let (class, focus_pid, app_focused) = desk.facts(&rel, &pids, &comms);
        let mut why = Vec::new();
        if focus_pid {
            why.push("focused pid".to_string());
        } else if app_focused {
            why.push(format!("app focused ({:?})", desk.focus_comm.as_deref().unwrap_or("")));
        }
        if pids.iter().any(|p| desk.windowed.contains(p)) {
            why.push("window pid".to_string());
        }
        if let Some(c) = comms.iter().find(|c| desk.windowed_comms.contains(*c)) {
            why.push(format!("window comm {c:?}"));
        }
        if let Some(c) = comms.iter().find(|c| PROTECT_COMMS.contains(&c.as_str())) {
            why.push(format!("protected comm {c:?}"));
        }
        if let Some(c) = comms.iter().find(|c| BUILD_COMMS.contains(&c.as_str())) {
            why.push(format!("build comm {c:?}"));
        }
        if worker_unit(&unit_of(&rel)) {
            why.push("worker unit".to_string());
        }
        let high = read_trim(&format!("{CGROOT}{rel}/memory.high")).unwrap_or_default();
        println!(
            "{:>6} MB  {:<11} high={:<10} {}  [{}]",
            cur / MIB,
            format!("{class:?}"),
            high,
            unit_of(&rel),
            why.join(", ")
        );
    }
}

/// Governor status JSON for `state` (written by the watch daemon).
pub fn status_json() -> String {
    let v = read_state();
    // Only the fields the UI renders, re-validated.
    let lim: Vec<Value> = v["limited"]
        .as_array()
        .map(|a| {
            a.iter()
                .take(64)
                .map(|e| {
                    json!({
                        "unit": crate::cap_str(e["unit"].as_str().unwrap_or("")),
                        "name": crate::cap_str(e["name"].as_str().unwrap_or("")),
                        "cur_mb": e["cur_mb"].as_u64().unwrap_or(0),
                        "high_mb": e["high_mb"].as_u64().unwrap_or(0)
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let level = v["level"]
        .as_str()
        .filter(|l| matches!(*l, "calm" | "elevated" | "critical"))
        .unwrap_or("calm");
    json!({
        "level": level,
        "enabled": v["enabled"].as_bool().unwrap_or(true),
        "limited": lim,
        "reclaimed_mb": v["reclaimed_mb"].as_u64().unwrap_or(0)
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p16() -> MemProfile {
        MemProfile::for_total_mb(16 * 1024)
    }

    #[test]
    fn profiles_scale_with_ram() {
        let p8 = MemProfile::for_total_mb(7800);
        assert_eq!((p8.default_max_ram_pct, p8.min_leaf_mb, p8.floor_mb, p8.freeze_floor_mb), (88, 96, 128, 32));
        assert_eq!((p8.elevated_enter, p8.elevated_exit, p8.critical_enter, p8.critical_exit), (28.0, 34.0, 16.0, 20.0));
        assert_eq!((p8.idle_elevated_s, p8.idle_critical_s, p8.budget_elevated_mb, p8.budget_critical_mb), (45, 15, 256, 512));
        assert_eq!(p8.sweep_budget_mb, 1950);
        assert_eq!(MemProfile::for_total_mb(1024).sweep_budget_mb, 512);
        let p = MemProfile::for_total_mb(15_800); // 16 GB M2
        assert_eq!((p.default_max_ram_pct, p.min_leaf_mb, p.floor_mb, p.freeze_floor_mb), (90, 128, 192, 48));
        assert_eq!((p.elevated_enter, p.elevated_exit, p.critical_enter, p.critical_exit), (25.0, 30.0, 14.0, 18.0));
        assert_eq!((p.idle_elevated_s, p.idle_critical_s, p.budget_elevated_mb, p.budget_critical_mb), (60, 20, 384, 768));
        assert_eq!((p.idle_cap_pct_elevated, p.idle_cap_pct_critical, p.sweep_budget_mb), (50, 80, 3950));
        let p32 = MemProfile::for_total_mb(32 * 1024);
        assert_eq!((p32.default_max_ram_pct, p32.min_leaf_mb, p32.freeze_floor_mb, p32.sweep_budget_mb), (92, 256, 64, 8192));
        assert_eq!((p32.idle_cap_pct_elevated, p32.idle_cap_pct_critical, p32.critical_enter), (45, 75, 11.0));
        let p64 = MemProfile::for_total_mb(64 * 1024);
        assert_eq!((p64.default_max_ram_pct, p64.min_leaf_mb, p64.floor_mb, p64.freeze_floor_mb), (94, 384, 256, 96));
        assert_eq!((p64.idle_elevated_s, p64.idle_critical_s, p64.budget_critical_mb, p64.sweep_budget_mb), (120, 45, 1536, 12288));
        assert_eq!(MemProfile::for_total_mb(41_000).sweep_budget_mb, 10250);
        // Tier edges.
        assert_eq!(MemProfile::for_total_mb(8192).default_max_ram_pct, 88);
        assert_eq!(MemProfile::for_total_mb(8193).default_max_ram_pct, 90);
        assert_eq!(MemProfile::for_total_mb(20480).default_max_ram_pct, 90);
        assert_eq!(MemProfile::for_total_mb(20481).default_max_ram_pct, 92);
        assert_eq!(MemProfile::for_total_mb(40960).default_max_ram_pct, 92);
        assert_eq!(MemProfile::for_total_mb(40961).default_max_ram_pct, 94);
    }

    #[test]
    fn idle_cap_is_proportional_and_clamped() {
        let p = p16();
        assert_eq!(p.idle_cap(1000 * MIB, Level::Elevated), 500 * MIB);
        assert_eq!(p.idle_cap(1000 * MIB, Level::Critical), 800 * MIB);
        assert_eq!(p.idle_cap(10 * MIB, Level::Critical), p.min_leaf_bytes());
        assert_eq!(p.idle_cap(64 * 1024 * MIB, Level::Critical), p.sweep_budget_bytes());
    }

    #[test]
    fn level_hysteresis() {
        let p = p16();
        assert_eq!(level(&p, 40.0, 0.0, Level::Calm), Level::Calm);
        assert_eq!(level(&p, 24.0, 0.0, Level::Calm), Level::Elevated);
        // Stalls only count with the RAM getting tight.
        assert_eq!(level(&p, 30.0, 25.0, Level::Calm), Level::Elevated);
        assert_eq!(level(&p, 50.0, 80.0, Level::Calm), Level::Calm);
        // Elevated holds until 30% available.
        assert_eq!(level(&p, 27.0, 0.0, Level::Elevated), Level::Elevated);
        assert_eq!(level(&p, 31.0, 0.0, Level::Elevated), Level::Calm);
        assert_eq!(level(&p, 13.0, 0.0, Level::Elevated), Level::Critical);
        assert_eq!(level(&p, 17.0, 0.0, Level::Critical), Level::Critical);
        assert_eq!(level(&p, 19.0, 0.0, Level::Critical), Level::Elevated);
        // 64 GB: 20% free is still calm.
        let big = MemProfile::for_total_mb(64 * 1024);
        assert_eq!(level(&big, 20.0, 0.0, Level::Calm), Level::Calm);
        assert_eq!(level(&big, 7.0, 0.0, Level::Calm), Level::Critical);
    }

    #[test]
    fn classification() {
        let none: Vec<String> = vec![];
        let s = |v: &[&str]| v.iter().map(|c| c.to_string()).collect::<Vec<String>>();
        let ses = "/user.slice/user-1001.slice/user@1001.service/session.slice/wayland-wm@hyprland.desktop.service";
        assert_eq!(classify(ses, &none, true, true, true), Class::Protected);
        assert_eq!(classify("/u/app.slice/hermes-gateway.service", &s(&["hermes"]), false, false, false), Class::Protected);
        // The ANR dialog is never squeezed or reclaimed.
        assert_eq!(classify("/u/app.slice/app-hyprland-dialog-1.scope", &s(&["hyprland-dialog"]), false, true, false), Class::Protected);
        let chrome = "/u/app.slice/app-com.google.Chrome-1.scope";
        assert_eq!(classify(chrome, &none, true, true, true), Class::Foreground);
        assert_eq!(classify(chrome, &none, false, true, true), Class::Interactive);
        // Sharing the focused app's comm in another scope is NOT foreground.
        let renderers = "/u/app.slice/app-Hyprland-gtk-launch-4242.scope";
        assert_eq!(classify(renderers, &s(&["chrome"]), false, false, true), Class::Helper);
        let agent = "/u/app.slice/app-t3code.slice/app-t3code-agents.slice/t3code-claude-1.scope";
        assert_eq!(classify(agent, &none, false, false, false), Class::Batch);
        // Worker-looking scopes and compilers are batch even when they share
        // a windowed comm.
        assert_eq!(classify("/u/app.slice/t3code-acp-17.scope", &s(&["t3code"]), false, false, true), Class::Batch);
        assert_eq!(classify("/u/app.slice/app-x-1.scope", &s(&["code", "rustc"]), false, false, true), Class::Batch);
        assert_eq!(classify("/u/app.slice/app-x-1.scope", &s(&["code", "cc1plus"]), false, false, true), Class::Batch);
        assert_eq!(classify("/u/app.slice/t3code.service", &none, false, false, false), Class::Service);
        assert_eq!(classify("/u/app.slice/t3code.service", &s(&["t3code"]), false, false, true), Class::Service);
        assert_eq!(
            classify("/u/app.slice/omarchy-browser-prewarm.service", &s(&["chrome"]), false, false, true),
            Class::Helper
        );
        assert_eq!(classify("/u/app.slice/omarchy-task-manager.service", &none, false, false, false), Class::Protected);
    }

    #[test]
    fn policies() {
        let p = p16();
        let calm = policy(Class::Batch, Level::Calm, false, &p);
        assert_eq!(calm, Policy { squeeze: false, reclaim: None });
        let b = policy(Class::Batch, Level::Elevated, false, &p);
        assert!(b.squeeze);
        assert_eq!(b.reclaim.map(|r| (r.swappiness, r.min_idle_s)), Some((180, 0)));
        assert!(!policy(Class::Service, Level::Elevated, false, &p).squeeze);
        assert!(policy(Class::Service, Level::Critical, false, &p).squeeze);
        assert!(policy(Class::Service, Level::Elevated, false, &p).reclaim.is_some());
        // Helpers: never squeezed; reclaimed early when unfocused...
        let h = policy(Class::Helper, Level::Elevated, false, &p);
        assert!(!h.squeeze);
        assert_eq!(h.reclaim.map(|r| (r.swappiness, r.min_idle_s)), Some((180, 30)));
        let h = policy(Class::Helper, Level::Critical, false, &p);
        assert_eq!(h.reclaim.map(|r| (r.swappiness, r.min_idle_s)), Some((200, 0)));
        // ...and while their app is in use only when critical, gently.
        assert_eq!(policy(Class::Helper, Level::Elevated, true, &p).reclaim, None);
        let h = policy(Class::Helper, Level::Critical, true, &p);
        assert!(!h.squeeze && h.reclaim.is_some_and(|r| r.gentle && r.min_idle_s == 0));
        let i = policy(Class::Interactive, Level::Elevated, false, &p);
        assert!(!i.squeeze);
        assert_eq!(i.reclaim.map(|r| (r.swappiness, r.min_idle_s)), Some((180, 60)));
        let i = policy(Class::Interactive, Level::Critical, false, &p);
        assert_eq!(i.reclaim.map(|r| (r.swappiness, r.min_idle_s)), Some((200, 20)));
        for c in [Class::Foreground, Class::Protected] {
            assert_eq!(policy(c, Level::Critical, false, &p), Policy { squeeze: false, reclaim: None });
        }
    }

    #[test]
    fn sweep_eligibility() {
        assert!(!sweep_eligible(Class::Protected, true));
        assert!(!sweep_eligible(Class::Foreground, true));
        assert!(sweep_eligible(Class::Batch, false));
        assert!(sweep_eligible(Class::Interactive, false));
        assert!(!sweep_eligible(Class::Helper, false));
        assert!(sweep_eligible(Class::Helper, true));
    }

    #[test]
    fn squeeze_steps_down_and_respects_floor() {
        let p = p16();
        let g = 1024 * MIB;
        match next_high(4 * g, None, Level::Elevated, true, 0.0, 0, &p) {
            HighAction::Set(v) => assert!(v < 4 * g && v > 3 * g),
            a => panic!("{a:?}"),
        }
        // Critical squeezes harder than elevated.
        let HighAction::Set(e) = next_high(4 * g, None, Level::Elevated, true, 0.0, 0, &p) else { panic!() };
        let HighAction::Set(c) = next_high(4 * g, None, Level::Critical, true, 0.0, 0, &p) else { panic!() };
        assert!(c < e);
        // Never below the floor; at the floor it holds.
        assert_eq!(next_high(250 * MIB, Some(p.floor_bytes()), Level::Critical, true, 0.0, 0, &p), HighAction::Keep);
        // Small leaves are not worth a limit.
        assert_eq!(next_high(100 * MIB, None, Level::Critical, true, 0.0, 0, &p), HighAction::Keep);
        // On 8 GB the floor and minimum leaf are lower.
        let p8 = MemProfile::for_total_mb(8192);
        let HighAction::Set(v) = next_high(200 * MIB, Some(200 * MIB), Level::Critical, true, 0.0, 0, &p8) else { panic!() };
        assert!(v >= p8.floor_bytes() && v < 200 * MIB);
    }

    #[test]
    fn squeeze_follows_the_limit_not_the_dips() {
        let p = p16();
        let g = 1024 * MIB;
        // Jobs ended: usage far below the limit -> hold, don't chase it down.
        assert_eq!(next_high(g / 2, Some(2 * g), Level::Critical, true, 0.0, 0, &p), HighAction::Keep);
        // Pressing on the limit -> tighten from the limit.
        let HighAction::Set(v) = next_high(2 * g, Some(2 * g), Level::Elevated, true, 0.0, 0, &p) else { panic!() };
        assert!(v < 2 * g && v > g);
        // Never below half the recent peak.
        assert_eq!(next_high(g, Some(g), Level::Critical, true, 0.0, 2 * g, &p), HighAction::Keep);
        // Half the peak above current usage: nothing to take yet.
        assert_eq!(next_high(3 * g, None, Level::Critical, true, 0.0, 8 * g, &p), HighAction::Keep);
        // Limit sits on the floor (peak / 2): it holds there.
        assert_eq!(next_high(4 * g, Some(4 * g), Level::Critical, true, 0.0, 8 * g, &p), HighAction::Keep);
    }

    #[test]
    fn squeeze_loosens_when_leaf_stalls() {
        let p = p16();
        let h = 1024 * MIB;
        assert_eq!(next_high(h, Some(h), Level::Critical, true, 55.0, 0, &p), HighAction::Set(h + h / 16));
        assert_eq!(next_high(h, None, Level::Critical, true, 55.0, 0, &p), HighAction::Keep);
    }

    #[test]
    fn release_is_gradual() {
        let p = p16();
        let h = 1024 * MIB;
        assert_eq!(next_high(h, Some(h), Level::Calm, false, 0.0, 0, &p), HighAction::Set(h + h / 4));
        assert_eq!(next_high(h, Some(h + 400 * MIB), Level::Calm, false, 0.0, 0, &p), HighAction::Release);
        assert_eq!(next_high(h, None, Level::Calm, false, 0.0, 0, &p), HighAction::Keep);
    }

    #[test]
    fn sweep_charges_requested_bytes_and_caps_credit() {
        let far = Instant::now() + Duration::from_secs(60);
        // The kernel "credits" 300 MiB for a 256 MiB request (exits racing).
        let mut c = vec![("a".to_string(), 4096 * MIB)];
        let (req, got, n) = sweep_passes(&mut c, 600 * MIB, 128 * MIB, far, |_, _| 300 * MIB);
        assert_eq!(req, 600 * MIB, "budget charged with what was asked");
        assert_eq!(got, 256 * MIB + 256 * MIB + 88 * MIB, "credit capped at each chunk");
        assert_eq!(n, 1);
        // Nothing freed: the budget is still spent on the request.
        let mut c = vec![("a".to_string(), 4096 * MIB), ("b".to_string(), 4096 * MIB)];
        let (req, got, _) = sweep_passes(&mut c, 300 * MIB, 128 * MIB, far, |_, _| 0);
        assert_eq!((req, got), (300 * MIB, 0));
        // Past the deadline: no write at all.
        let mut c = vec![("a".to_string(), 4096 * MIB)];
        let mut calls = 0;
        let (req, _, _) = sweep_passes(&mut c, 600 * MIB, 128 * MIB, Instant::now(), |_, _| {
            calls += 1;
            0
        });
        assert_eq!((req, calls), (0, 0));
        assert_eq!(crate::credited_drop(1000, 100, 256), 256);
        assert_eq!(crate::credited_drop(1000, 900, 256), 100);
        assert_eq!(crate::credited_drop(100, 900, 256), 0);
    }

    #[test]
    fn sweep_focus_states() {
        assert_eq!(sweep_focus(FocusState::Window(42)), Some(Some(42)));
        assert_eq!(sweep_focus(FocusState::Empty), Some(None), "empty workspace: sweep normally");
        assert_eq!(sweep_focus(FocusState::Unknown), None, "IPC failed: touch nothing");
    }

    #[test]
    fn reclaim_chunks() {
        let p = p16();
        let e = Level::Elevated;
        assert_eq!(reclaim_chunk(100 * MIB, 0.0, 1024 * MIB, e, false, &p), 0);
        assert_eq!(reclaim_chunk(2048 * MIB, 0.0, 1024 * MIB, e, false, &p), RECLAIM_CHUNK_ELEVATED);
        assert_eq!(reclaim_chunk(4096 * MIB, 0.0, 1024 * MIB, Level::Critical, false, &p), RECLAIM_CHUNK_CRITICAL);
        assert_eq!(reclaim_chunk(4096 * MIB, 0.0, 1024 * MIB, Level::Critical, true, &p), RECLAIM_CHUNK_CRITICAL / 2);
        assert_eq!(reclaim_chunk(400 * MIB, 0.0, 1024 * MIB, e, false, &p), 20 * MIB);
        assert_eq!(reclaim_chunk(2048 * MIB, 0.0, 10 * MIB, e, false, &p), 10 * MIB);
        assert_eq!(reclaim_chunk(2048 * MIB, 30.0, 1024 * MIB, e, false, &p), 0);
        // Refault guard: Elevated cuts off at 3.0 PSI while Critical allows up to 10.0.
        assert_eq!(reclaim_chunk(2048 * MIB, 4.0, 1024 * MIB, e, false, &p), 0);
        assert!(reclaim_chunk(2048 * MIB, 4.0, 1024 * MIB, Level::Critical, false, &p) > 0);
        // Focused services are never reclaimed in Elevated, and unfocused services are idle-capped.
        let svc_foc = policy(Class::Service, Level::Elevated, true, &p);
        assert!(!svc_foc.squeeze && svc_foc.reclaim.is_none());
        let svc_idle = policy(Class::Service, Level::Elevated, false, &p);
        assert!(!svc_idle.squeeze && svc_idle.reclaim.is_some_and(|r| r.per_idle_cap && r.min_idle_s > 0));
    }

    #[test]
    fn governor_profile_tuning_adapts_to_pref_and_low_swappiness() {
        let base16 = MemProfile::for_total_mb(16384);
        // Auto on <=16 GB with vm.swappiness=1 and free zram nudges reclaim earlier.
        let auto_low_swp = base16.tuned("auto", Some(1), 4096);
        assert!(auto_low_swp.elevated_enter > base16.elevated_enter);
        assert!(auto_low_swp.idle_elevated_s < base16.idle_elevated_s);
        // Auto with high swappiness (e.g. 100) or >=32 GB leaves the base profile untouched.
        assert_eq!(base16.tuned("auto", Some(100), 4096), base16);
        let base32 = MemProfile::for_total_mb(32768);
        assert_eq!(base32.tuned("auto", Some(1), 4096), base32);
        // Proactive vs Conservative ordering.
        let pro = base16.tuned("proactive", Some(1), 4096);
        let con = base16.tuned("conservative", Some(1), 4096);
        assert!(pro.elevated_enter > auto_low_swp.elevated_enter);
        assert!(pro.budget_elevated_mb > base16.budget_elevated_mb);
        assert!(con.elevated_enter < base16.elevated_enter);
        assert!(con.elevated_enter >= base16.critical_enter + 3.0);
        assert!(con.budget_elevated_mb < base16.budget_elevated_mb);
    }
}
