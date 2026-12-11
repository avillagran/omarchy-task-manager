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
//!   few % per tick while pressure is elevated, plus an anonymous-only
//!   memory.reclaim (`swappiness=max`) so their cold anonymous pages reach
//!   zram even though Omarchy sets vm.swappiness=1;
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
//! CPU follows the same idea with cpu.weight (see `qos_policy` and
//! `plan_cpu_weights`): while memory or the CPUs are contended, the focused
//! app outweighs batch work; under memory pressure, idle apps with no window
//! on screen are napped as well.
//!
//! Every limit we set is recorded in governor.json with the value it
//! replaced, and restored when pressure clears, on daemon start, and by
//! `task-manager governor-release`, and when the shell that runs the
//! watchdog goes away (watch --lifeline).

use crate::json::{Map, Value};
use crate::{
    cg_reclaim, cg_reclaim_file_only, cg_write, clients, comm, comp_stats, disk_swap_used_mb,
    file_cache_mb, focus_state, marker_units, mem_info, mem_rules, monitors, pref_num, pref_str,
    proc_cgroup, read_trim, runtime, swap_free_mb, user_root, vm_swappiness, zram_mm_bytes,
    FocusState, CGROOT, EXCLUDE_COMMS, SWAPPINESS_ANON_ONLY,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MIB: u64 = 1024 * 1024;
/// A limited leaf stalling this much on its own memory (memory.pressure
/// some avg10) is at its working set: loosen instead of squeezing into a
/// livelock.
const SELF_PSI_HOLD: f64 = 25.0;
/// Reclaim from a leaf that is refaulting this much would only churn.
pub const SELF_PSI_NO_RECLAIM: f64 = 10.0;
/// Tighter refault cutoff during elevated pressure: stop before thrashing.
pub const SELF_PSI_NO_RECLAIM_ELEVATED: f64 = 3.0;
/// Per-leaf proactive reclaim chunk cap per tick (calm refault guard / elevated / critical).
const RECLAIM_CHUNK_CALM: u64 = 32 * MIB;
const RECLAIM_CHUNK_ELEVATED: u64 = 64 * MIB;
const RECLAIM_CHUNK_CRITICAL: u64 = 128 * MIB;
/// Per-tick calm budget while the kernel is re-reading file cache it evicted.
const BUDGET_CALM_FILECACHE: u64 = 128 * MIB;
/// File refault rate (MiB/s, smoothed) that turns the calm guard on and off,
/// per governorProfile. A refault is a file page read back from disk soon
/// after being evicted: the kernel is discarding cache that is still in use.
pub const REFAULT_ON_AUTO: f64 = 4.0;
pub const REFAULT_OFF_AUTO: f64 = 1.0;
pub const REFAULT_ON_PROACTIVE: f64 = 2.0;
pub const REFAULT_OFF_PROACTIVE: f64 = 0.5;
/// Weight of the newest sample in the smoothed refault rate (2 s ticks).
const REFAULT_SMOOTHING: f64 = 0.4;
/// CPU pressure (`some avg10` of /proc/pressure/cpu, % of time a runnable
/// task waited for a CPU) that turns CPU QoS on and off without any memory
/// pressure, per governorProfile.
pub const CPU_BUSY_ON_AUTO: f64 = 20.0;
pub const CPU_BUSY_OFF_AUTO: f64 = 10.0;
pub const CPU_BUSY_ON_PROACTIVE: f64 = 10.0;
pub const CPU_BUSY_OFF_PROACTIVE: f64 = 5.0;
/// Ticks without any QoS target before a cpu controller we enabled is
/// switched back off (15 ticks = 30 s: a compositor hiccup must not flap it).
const QOS_IDLE_TICKS: u32 = 15;
/// Linux cgroup v2 App Nap / QoS cpu.weight targets (default = 100).
pub const CPU_WEIGHT_FOREGROUND: u64 = 300;
pub const CPU_WEIGHT_NAPPED: u64 = 20;
pub const CPU_WEIGHT_BATCH_ELEVATED: u64 = 25;
pub const CPU_WEIGHT_BATCH_CRITICAL: u64 = 10;
/// How long a leaf's peak usage keeps protecting it (floor = peak / 2).
const PEAK_WINDOW: Duration = Duration::from_secs(120);
/// Emergency sweep: one memory.reclaim write, and the wall-clock deadline.
const SWEEP_CHUNK: u64 = 256 * MIB;
const SWEEP_DEADLINE: Duration = Duration::from_millis(1500);
/// memory.reclaim swappiness. vm.swappiness is 1 on Omarchy, which leaves
/// Chrome/Electron/Rust heaps resident while file cache is evicted.
/// Proactive reclaim (calm guard, elevated, batch) is anonymous-only: it
/// exists to compress cold heaps, and dropping file cache neither raises
/// MemAvailable nor spares the app a disk read when the user returns.
/// Critical reclaim and the emergency sweep use 200: anonymous first, then
/// the leaf's file pages, so what must go comes from idle apps.
pub const SWAPPINESS_ELEVATED: u32 = SWAPPINESS_ANON_ONLY;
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

/// Browsers and Electron/Chromium apps: highest cold-anon yield (idle tabs,
/// V8 heaps, cached DOMs) and prime beneficiaries of cold-tab reclaim and
/// rootless UserNS timer coalescing.
pub const BROWSER_ELECTRON_COMMS: &[&str] = &[
    "chrome",
    "chromium",
    "brave",
    "vivaldi-bin",
    "vivaldi",
    "msedge",
    "firefox",
    "firefox-bin",
    "zen-bin",
    "zen",
    "librewolf",
    "opera",
    "thorium",
    "helium",
    "Web Content",
    "Isolated Web Co",
    "WebExtensions",
    "electron",
    "discord",
    "Discord",
    "vesktop",
    "slack",
    "signal-desktop",
    "code",
    "cursor",
    "windsurf",
    "obsidian",
    "spotify",
    "t3code",
    "element-desktop",
    "notion",
    "teams",
    "claude-desktop",
];

/// Rootless UserNS timer coalescing targets (nanoseconds).
pub const TIMERSLACK_ELEVATED_NS: u64 = 50_000_000; // 50 ms
pub const TIMERSLACK_NAPPED_NS: u64 = 100_000_000; // 100 ms
const RECLAIM_ALLOWANCE_MIN: u64 = 8 * MIB;
const RECLAIM_ALLOWANCE_STEP: u64 = 16 * MIB;
const INCOMPRESSIBLE_COOLDOWN: Duration = Duration::from_secs(300);
const REFAULT_BACKOFF_COOLDOWN: Duration = Duration::from_secs(20);
const EVENT_RING_MAX: usize = 12;

/// Lockless per-scope counters parsed from `<cgroup>/memory.stat`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScopeStat {
    pub anon: u64,
    pub inactive_anon: u64,
    pub active_anon: u64,
    pub file: u64,
    pub inactive_file: u64,
    pub refault_anon: u64,
    pub restore_anon: u64,
    pub pgscan_proactive: u64,
    pub pgsteal_proactive: u64,
}

pub fn parse_memory_stat(text: &str) -> ScopeStat {
    let mut s = ScopeStat::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once(' ') else {
            continue;
        };
        let Ok(n) = v.trim().parse::<u64>() else {
            continue;
        };
        match k {
            "anon" => s.anon = n,
            "inactive_anon" => s.inactive_anon = n,
            "active_anon" => s.active_anon = n,
            "file" => s.file = n,
            "inactive_file" => s.inactive_file = n,
            "workingset_refault_anon" => s.refault_anon = n,
            "workingset_restore_anon" => s.restore_anon = n,
            "pgscan_proactive" => s.pgscan_proactive = n,
            "pgsteal_proactive" => s.pgsteal_proactive = n,
            _ => {}
        }
    }
    s
}

fn read_scope_stat(rel: &str) -> ScopeStat {
    read_trim(&format!("{CGROOT}{rel}/memory.stat"))
        .map(|s| parse_memory_stat(&s))
        .unwrap_or_default()
}

pub fn is_browser_or_electron(comms: &[String], unit: &str) -> bool {
    let ul = unit.to_ascii_lowercase();
    if ul.contains("browser-prewarm")
        || ul.contains("chrome")
        || ul.contains("chromium")
        || ul.contains("firefox")
        || ul.contains("electron")
        || ul.contains("discord")
        || ul.contains("slack")
        || ul.contains("obsidian")
        || ul.contains("t3code")
        || ul.contains("signal")
        || ul.contains("spotify")
    {
        return true;
    }
    comms.iter().any(|c| {
        BROWSER_ELECTRON_COMMS.iter().any(|b| c.eq_ignore_ascii_case(b))
            || c.starts_with("Chrome_")
            || c.starts_with("Web Content")
            || c.starts_with("Isolated Web")
    })
}

/// Resolve a leaf's user memory rule (`"pin"` beats `"eager"` if a scope holds both).
pub fn leaf_rule<'a>(comms: &[String], rules: &'a BTreeMap<String, String>) -> Option<&'a str> {
    if rules.is_empty() {
        return None;
    }
    let mut found: Option<&'a str> = None;
    for c in comms {
        if let Some(r) = rules.get(c) {
            if r == "pin" {
                return Some("pin");
            }
            if r == "eager" {
                found = Some("eager");
            }
        }
    }
    found
}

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
            // 8 GB unified-memory laptops (e.g. MacBook Neo): keep calm
            // thresholds conservative so the machine never gets stuck in
            // permanent Elevated zram/App-Nap thrashing.
            MemProfile {
                total_mb,
                default_max_ram_pct: 91,
                elevated_enter: 20.0,
                elevated_exit: 26.0,
                critical_enter: 11.0,
                critical_exit: 15.0,
                min_leaf_mb: 96,
                floor_mb: 128,
                idle_elevated_s: 90,
                idle_critical_s: 25,
                budget_elevated_mb: 128,
                budget_critical_mb: 256,
                idle_cap_pct_elevated: 40,
                idle_cap_pct_critical: 75,
                freeze_floor_mb: 32,
                sweep_budget_mb: q.max(384),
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
                // Only nudge 16 GB-class machines earlier; 8 GB machines stay
                // at their calmer thresholds to avoid permanent Elevated churn.
                if self.total_mb > 8192
                    && self.total_mb <= 20480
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
#[cfg(test)]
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

/// Extended desktop + memory facts for v0.5 `policy_v2`.
#[derive(Clone, Copy, Debug)]
pub struct PolicyCtx<'a> {
    pub class: Class,
    pub level: Level,
    pub app_focused: bool,
    pub app_visible: bool,
    pub browser_electron: bool,
    pub rule: Option<&'a str>,
    pub inactive_anon: u64,
}

/// v0.5 Browser/Electron-first policy:
/// * `"pin"` (HOT) rule: never squeezed or reclaimed at any level.
/// * Visible unfocused apps (e.g. second monitor or tiled side-by-side) are
///   protected from Elevated reclaim unless explicitly marked `"eager"`.
/// * Focused Browser/Electron scopes with large cold `inactive_anon`
///   (>= 256 MiB on <= 8 GB, >= 384 MiB on > 8 GB) gently compress cold tabs
///   using `swappiness=max` (further gated by zero refaults & `γ = 0.35`).
/// * Hidden Browser/Electron scopes reclaim twice as fast as generic apps.
/// * `"eager"` rule halves idle delay (<= 15 s Elevated, 0 s Critical) and
///   permits gentle reclaim even while visible on another monitor.
pub fn policy_v2(ctx: &PolicyCtx<'_>, p: &MemProfile) -> Policy {
    let none = Policy { squeeze: false, reclaim: None };
    if ctx.rule == Some("pin") || ctx.class == Class::Protected || ctx.level == Level::Calm {
        return none;
    }
    let crit = ctx.level == Level::Critical;
    let eager = ctx.rule == Some("eager");
    let swp = if crit { SWAPPINESS_CRITICAL } else { SWAPPINESS_ELEVATED };
    let focused_cold_min = if p.total_mb <= 8192 { 256 * MIB } else { 384 * MIB };
    let r = |swappiness, min_idle_s, gentle, per_idle_cap, prio| {
        Some(ReclaimPolicy { swappiness, min_idle_s, gentle, per_idle_cap, prio })
    };
    match ctx.class {
        Class::Protected => none,
        Class::Foreground => {
            if ctx.browser_electron && ctx.inactive_anon >= focused_cold_min {
                Policy { squeeze: false, reclaim: r(SWAPPINESS_ELEVATED, 0, true, true, 1) }
            } else {
                none
            }
        }
        Class::Batch => Policy { squeeze: true, reclaim: r(SWAPPINESS_ELEVATED, 0, false, false, 0) },
        Class::Service => {
            let reclaim = match (ctx.app_focused, crit, eager) {
                (true, true, _) => r(swp, 0, true, true, 1),
                (true, false, _) => None,
                (false, true, _) => r(SWAPPINESS_ELEVATED, 0, true, true, 1),
                (false, false, true) => r(SWAPPINESS_ELEVATED, (p.idle_elevated_s / 4).min(15), true, true, 1),
                (false, false, false) => r(SWAPPINESS_ELEVATED, p.idle_elevated_s / 2, true, true, 1),
            };
            Policy { squeeze: crit && !ctx.app_focused, reclaim }
        }
        Class::Helper => {
            let reclaim = if ctx.app_focused {
                if crit || (ctx.browser_electron && ctx.inactive_anon >= focused_cold_min) {
                    r(SWAPPINESS_ELEVATED, 0, true, true, 1)
                } else {
                    None
                }
            } else if ctx.app_visible && !crit && !eager {
                None
            } else if crit {
                r(swp, 0, ctx.app_visible && !eager, true, 0)
            } else {
                let idle = if eager {
                    (p.idle_elevated_s / 4).min(15)
                } else if ctx.browser_electron {
                    (p.idle_elevated_s / 3).min(20)
                } else {
                    p.idle_elevated_s / 2
                };
                r(swp, idle, ctx.app_visible, true, 0)
            };
            Policy { squeeze: false, reclaim }
        }
        Class::Interactive => {
            if ctx.app_focused {
                return none;
            }
            // Bug W3 fix: a visible unfocused window (second monitor / tiled
            // side-by-side) is spared at Elevated unless marked eager.
            if ctx.app_visible && !crit && !eager {
                return none;
            }
            let mut idle = if crit {
                if ctx.browser_electron {
                    (p.idle_critical_s / 2).min(10)
                } else {
                    p.idle_critical_s
                }
            } else if ctx.browser_electron {
                (p.idle_elevated_s / 2).min(30)
            } else {
                p.idle_elevated_s
            };
            if eager {
                idle = if crit { 0 } else { (idle / 2).min(15) };
            }
            let gentle = ctx.app_visible && !eager;
            Policy { squeeze: false, reclaim: r(swp, idle, gentle, true, 2) }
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

/// Windup-free `memory.high` variant: adds a cold-page floor
/// `cur - (inactive_anon / 2 + inactive_file)` so `memory.high` never winds up
/// below a scope's active working set when `memory.stat` is available.
pub fn next_high_v2(
    cur: u64,
    high: Option<u64>,
    level: Level,
    squeeze: bool,
    self_psi: f64,
    peak: u64,
    stat: &ScopeStat,
    p: &MemProfile,
) -> HighAction {
    let act = next_high(cur, high, level, squeeze, self_psi, peak, p);
    if !squeeze || self_psi >= SELF_PSI_HOLD {
        return act;
    }
    let HighAction::Set(target) = act else {
        return act;
    };
    if stat.anon == 0 && stat.file == 0 {
        return HighAction::Set(target);
    }
    let cold = (stat.inactive_anon / 2).saturating_add(stat.inactive_file);
    let ws_floor = cur.saturating_sub(cold);
    let clamped = target.max(ws_floor);
    match high {
        Some(h) if clamped >= h => HighAction::Keep,
        None if clamped >= cur => HighAction::Keep,
        _ => HighAction::Set(clamped),
    }
}

/// Per-scope closed-loop AIMD reclaim controller + working-set & compressibility guard.
#[derive(Clone, Debug)]
pub struct ScopeLoopState {
    pub prev_refault_anon: u64,
    pub prev_restore_anon: u64,
    pub prev_pgscan: u64,
    pub prev_pgsteal: u64,
    pub last_sample: Option<Instant>,
    pub refault_ewma_fast: f64,
    pub refault_ewma_slow: f64,
    pub allowance_bytes: u64,
    pub backoff_until: Option<Instant>,
    pub incomp_until: Option<Instant>,
    pub working_set_bytes: u64,
}

impl Default for ScopeLoopState {
    fn default() -> Self {
        Self {
            prev_refault_anon: 0,
            prev_restore_anon: 0,
            prev_pgscan: 0,
            prev_pgsteal: 0,
            last_sample: None,
            refault_ewma_fast: 0.0,
            refault_ewma_slow: 0.0,
            allowance_bytes: RECLAIM_CHUNK_ELEVATED,
            backoff_until: None,
            incomp_until: None,
            working_set_bytes: 0,
        }
    }
}

impl ScopeLoopState {
    /// Update two-speed EWMA refault telemetry from `memory.stat`.
    pub fn observe(&mut self, stat: &ScopeStat, now: Instant) {
        if let Some(prev_at) = self.last_sample {
            let dt = now.duration_since(prev_at).as_secs_f64().max(0.25);
            let d_refault = stat.refault_anon.saturating_sub(self.prev_refault_anon);
            let d_restore = stat.restore_anon.saturating_sub(self.prev_restore_anon);
            let rate = (d_refault.saturating_add(d_restore)) as f64 / dt;
            self.refault_ewma_fast = self.refault_ewma_fast * 0.6 + rate * 0.4;
            self.refault_ewma_slow = self.refault_ewma_slow * 0.94 + rate * 0.06;
            if self.refault_ewma_fast >= 4.0 || d_refault > 64 || d_restore > 64 {
                self.allowance_bytes = (self.allowance_bytes / 2).max(RECLAIM_ALLOWANCE_MIN);
                self.backoff_until = Some(now + REFAULT_BACKOFF_COOLDOWN);
            }
        }
        self.prev_refault_anon = stat.refault_anon;
        self.prev_restore_anon = stat.restore_anon;
        self.prev_pgscan = stat.pgscan_proactive;
        self.prev_pgsteal = stat.pgsteal_proactive;
        self.last_sample = Some(now);
    }

    pub fn in_backoff(&self, now: Instant) -> bool {
        self.backoff_until.is_some_and(|t| now < t)
    }

    pub fn in_incomp_cooldown(&self, now: Instant) -> bool {
        self.incomp_until.is_some_and(|t| now < t)
    }

    /// Record outcome of one proactive reclaim write and adjust AIMD allowance
    /// + zram compressibility cooldown.
    pub fn on_reclaim_result(
        &mut self,
        before_stat: &ScopeStat,
        after_stat: &ScopeStat,
        zram_before: Option<(u64, u64)>,
        zram_after: Option<(u64, u64)>,
        swapped: u64,
        now: Instant,
    ) {
        let d_scan = after_stat.pgscan_proactive.saturating_sub(before_stat.pgscan_proactive);
        let d_steal = after_stat.pgsteal_proactive.saturating_sub(before_stat.pgsteal_proactive);
        let d_refault = after_stat.refault_anon.saturating_sub(before_stat.refault_anon);
        let eff = if d_scan >= 64 { d_steal as f64 / d_scan as f64 } else { 1.0 };

        if d_refault > 32 || eff < 0.20 || swapped == 0 {
            self.allowance_bytes = (self.allowance_bytes / 2).max(RECLAIM_ALLOWANCE_MIN);
            if d_refault > 32 {
                self.backoff_until = Some(now + REFAULT_BACKOFF_COOLDOWN);
            }
        } else if eff >= 0.25 && self.refault_ewma_fast < 1.0 {
            self.allowance_bytes = (self.allowance_bytes + RECLAIM_ALLOWANCE_STEP).min(RECLAIM_CHUNK_CRITICAL);
        }

        if let (Some((o0, u0)), Some((o1, u1))) = (zram_before, zram_after) {
            let d_orig = o1.saturating_sub(o0);
            let d_used = u1.saturating_sub(u0);
            if d_orig >= 8 * MIB && d_used > 0 && (d_orig as f64 / d_used as f64) < 1.15 {
                self.incomp_until = Some(now + INCOMPRESSIBLE_COOLDOWN);
                self.allowance_bytes = RECLAIM_ALLOWANCE_MIN;
            }
        }
    }

    /// Bounded safe reclaim chunk for this scope, respecting cold `inactive_anon`,
    /// working-set floor, and AIMD allowance.
    pub fn bound_chunk(
        &self,
        base_chunk: u64,
        stat: &ScopeStat,
        lvl: Level,
        focused_browser: bool,
        budget_left: u64,
    ) -> u64 {
        if base_chunk == 0 || budget_left == 0 {
            return 0;
        }
        if focused_browser && (self.refault_ewma_fast >= 0.5 || self.refault_ewma_slow >= 1.0) {
            return 0;
        }
        // When memory.stat is unavailable (unit tests / older kernels), trust base_chunk.
        if stat.anon == 0 && stat.inactive_anon == 0 {
            return base_chunk.min(self.allowance_bytes).min(budget_left);
        }
        let gamma = if focused_browser {
            0.35
        } else if lvl == Level::Critical {
            0.80
        } else {
            0.50
        };
        let cold_cap = (stat.inactive_anon as f64 * gamma) as u64;
        if cold_cap < 4 * MIB {
            return 0;
        }
        let ws_cap = if lvl == Level::Critical || self.working_set_bytes == 0 {
            u64::MAX
        } else {
            stat.anon.saturating_sub(self.working_set_bytes)
        };
        base_chunk
            .min(self.allowance_bytes)
            .min(cold_cap)
            .min(ws_cap)
            .min(budget_left)
    }
}

/// Holt double-exponential smoothing tracker for rapid allocation spikes +
/// 5-minute PSI stall ring (`stall_ms_5m`) computed from lag-free `total=` counters.
#[derive(Clone, Debug, Default)]
pub struct HoltTracker {
    pub level_mb: f64,
    pub trend_mb_s: f64,
    pub samples: u32,
    pub last_sample: Option<Instant>,
    pub prev_psi_us: Option<(u64, u64)>,
    pub inst_psi_some_pct: f64,
    pub ring: VecDeque<(Instant, u64, u64)>,
    pub total_mb: u64,
}

impl HoltTracker {
    pub fn sample(
        &mut self,
        now: Instant,
        total_mb: u64,
        avail_mb: u64,
        psi_some_us: u64,
        psi_full_us: u64,
    ) {
        self.total_mb = total_mb;
        let x = avail_mb as f64;
        if let Some(prev_at) = self.last_sample {
            let dt = now.duration_since(prev_at).as_secs_f64();
            if dt >= 0.1 {
                let prev_l = self.level_mb;
                if self.samples <= 1 {
                    self.level_mb = x;
                    self.trend_mb_s = (x - prev_l) / dt;
                } else {
                    let alpha = 0.5;
                    let beta = 0.35;
                    let new_l = alpha * x + (1.0 - alpha) * (prev_l + self.trend_mb_s * dt);
                    let slope = (new_l - prev_l) / dt;
                    self.trend_mb_s = beta * slope + (1.0 - beta) * self.trend_mb_s;
                    self.level_mb = new_l;
                }
                self.samples = self.samples.saturating_add(1);

                if let Some((ps0, pf0)) = self.prev_psi_us {
                    let ds = psi_some_us.saturating_sub(ps0);
                    let df = psi_full_us.saturating_sub(pf0);
                    self.inst_psi_some_pct = (ds as f64 / (dt * 1_000_000.0) * 100.0).clamp(0.0, 100.0);
                    self.ring.push_back((now, ds, df));
                }
            }
        } else {
            self.level_mb = x;
            self.trend_mb_s = 0.0;
            self.samples = 1;
        }
        self.last_sample = Some(now);
        self.prev_psi_us = Some((psi_some_us, psi_full_us));
        let cutoff = Duration::from_secs(300);
        while let Some(&(t, _, _)) = self.ring.front() {
            if now.duration_since(t) > cutoff {
                self.ring.pop_front();
            } else {
                break;
            }
        }
    }

    /// Estimated seconds until `avail_mb` hits `critical_enter`, or `None` when not draining.
    pub fn tte_critical_s(&self, p: &MemProfile) -> Option<f64> {
        if self.total_mb == 0 || self.trend_mb_s >= -32.0 {
            return None;
        }
        let crit_mb = self.total_mb as f64 * (p.critical_enter / 100.0);
        if self.level_mb <= crit_mb {
            return Some(0.0);
        }
        Some((self.level_mb - crit_mb) / (-self.trend_mb_s))
    }

    /// Early predictive escalation when memory is draining > 256 MiB/s and
    /// would hit critical within 4 seconds.
    pub fn predictive_level(&self, p: &MemProfile) -> Option<Level> {
        if self.trend_mb_s > -256.0 {
            return None;
        }
        let tte = self.tte_critical_s(p)?;
        if tte < 2.0 {
            Some(Level::Critical)
        } else if tte < 4.0 {
            Some(Level::Elevated)
        } else {
            None
        }
    }

    /// `(some_ms, full_ms)` total memory stall over the last 5 minutes.
    pub fn stall_ms_5m(&self) -> (u64, u64) {
        let mut some_us = 0u64;
        let mut full_us = 0u64;
        for &(_, ds, df) in &self.ring {
            some_us = some_us.saturating_add(ds);
            full_us = full_us.saturating_add(df);
        }
        (some_us / 1000, full_us / 1000)
    }
}

/// Structured live Explain event persisted in `governor.json` (max 12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GovEvent {
    pub ts: u64,
    pub kind: String,
    pub app: String,
    pub mb: u64,
    pub reason: String,
}

impl GovEvent {
    pub fn to_json(&self) -> Value {
        json!({
            "ts": self.ts,
            "kind": crate::cap_str(&self.kind),
            "app": crate::cap_str(&self.app),
            "mb": self.mb,
            "reason": crate::cap_str(&self.reason),
        })
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn push_event(ring: &mut VecDeque<GovEvent>, kind: &str, app: &str, mb: u64, reason: &str) {
    let ts = unix_secs();
    if kind == "compress" || kind == "filecache" {
        if let Some(last) = ring.back_mut() {
            if last.kind == kind && last.app == app && ts.saturating_sub(last.ts) <= 60 {
                last.mb = last.mb.saturating_add(mb);
                last.ts = ts;
                if !reason.is_empty() {
                    last.reason = reason.to_string();
                }
                return;
            }
        }
    }
    ring.push_back(GovEvent {
        ts,
        kind: kind.to_string(),
        app: app.to_string(),
        mb,
        reason: reason.to_string(),
    });
    while ring.len() > EVENT_RING_MAX {
        ring.pop_front();
    }
}

/// Proactive reclaim chunk for one leaf this tick (0 = skip).
pub fn reclaim_chunk(cur: u64, self_psi: f64, budget_left: u64, level: Level, gentle: bool, p: &MemProfile) -> u64 {
    let psi_cap = if level == Level::Critical { SELF_PSI_NO_RECLAIM } else { SELF_PSI_NO_RECLAIM_ELEVATED };
    if cur < p.min_leaf_bytes() || self_psi >= psi_cap {
        return 0;
    }
    let mut max = match level {
        Level::Calm => RECLAIM_CHUNK_CALM,
        Level::Elevated if p.total_mb <= 8192 => RECLAIM_CHUNK_CALM,
        Level::Elevated => RECLAIM_CHUNK_ELEVATED,
        Level::Critical => RECLAIM_CHUNK_CRITICAL,
    };
    if gentle {
        max /= 2;
    }
    (cur / 20).min(max).min(budget_left)
}

// ---------- refault guard and CPU QoS (App Nap) ----------

/// (on, off) file-refault thresholds in MiB/s for this governorProfile; None
/// when the calm guard never runs (conservative, off).
pub fn refault_thresholds(mode: &str) -> Option<(f64, f64)> {
    match mode {
        "proactive" => Some((REFAULT_ON_PROACTIVE, REFAULT_OFF_PROACTIVE)),
        "auto" => Some((REFAULT_ON_AUTO, REFAULT_OFF_AUTO)),
        _ => None,
    }
}

/// File refault rate in MiB/s between two readings of
/// `workingset_refault_file`; 0 when the counter went backwards or no time
/// passed.
pub fn refault_rate_mb_s(prev_pages: u64, cur_pages: u64, dt_s: f64, page_bytes: u64) -> f64 {
    if dt_s <= 0.0 || cur_pages < prev_pages {
        return 0.0;
    }
    (cur_pages - prev_pages) as f64 * page_bytes as f64 / MIB as f64 / dt_s
}

/// Smoothed refault rate after one more sample.
pub fn refault_smooth(prev: f64, sample: f64) -> f64 {
    prev + (sample - prev) * REFAULT_SMOOTHING
}

/// Calm-mode guard: true while the kernel keeps re-reading file cache it
/// just evicted and there is room in swap/zram to compress cold heaps into
/// instead. Low vm.swappiness is what makes the kernel drop cache first, so
/// the guard only runs under it. Hysteresis on the profile's thresholds.
///
/// It used to trigger on "file cache below 18% of RAM", a floor taken from
/// macOS three minutes after boot. In steady state the same Mac keeps 13-14%
/// with no trouble, and a low cache with free RAM is not erosion at all; the
/// refault rate measures the damage itself.
pub fn refault_guard(prev: bool, rate_mb_s: f64, mode: &str, swappiness: Option<u32>, free_swap_mb: u64) -> bool {
    let Some((on, off)) = refault_thresholds(mode) else {
        return false;
    };
    if free_swap_mb < 1024 || !swappiness.is_some_and(|s| s <= 10) {
        return false;
    }
    rate_mb_s >= if prev { off } else { on }
}

/// Calm-mode reclaim policy while the refault guard is on: gently compress
/// cold anonymous pages of idle batch/helper/app scopes so the kernel stops
/// evicting file cache that is still in use.
pub fn calm_filecache_reclaim(class: Class, app_focused: bool, p: &MemProfile) -> Option<ReclaimPolicy> {
    if app_focused {
        return None;
    }
    let r = |min_idle_s, gentle, per_idle_cap, prio| {
        Some(ReclaimPolicy {
            swappiness: SWAPPINESS_ELEVATED,
            min_idle_s,
            gentle,
            per_idle_cap,
            prio,
        })
    };
    match class {
        Class::Batch => r(30, true, true, 0),
        Class::Helper => r(p.idle_elevated_s, true, true, 1),
        Class::Interactive => r(p.idle_elevated_s * 2, true, true, 2),
        Class::Service => r(p.idle_elevated_s * 2, true, true, 2),
        Class::Protected | Class::Foreground => None,
    }
}

/// Real fast zram headroom available for proactive background reclaim (MiB).
/// Never credits disk swapfiles/partitions so proactive reclaim never spills
/// pages onto SSD. On <= 8 GB machines, reserves 25% (min 256 MiB) of zram
/// so compressed pools do not starve physical RAM.
pub fn proactive_swap_free_mb(total_ram_mb: u64, zram_total_mb: u64, zram_free_mb: u64) -> u64 {
    if zram_total_mb == 0 {
        return 0;
    }
    if total_ram_mb <= 8192 {
        let reserve = (zram_total_mb / 4).max(256);
        zram_free_mb.saturating_sub(reserve)
    } else {
        zram_free_mb
    }
}

/// Efficiency-core `cpu.uclamp.max` percentage and P-core count from per-CPU
/// `cpu_capacity` readings (ARM64/Apple Silicon heterogeneous P+E topologies).
/// Returns None when all CPUs are homogeneous.
pub fn cpu_topology_from_caps(caps: &[u64]) -> Option<(u32, usize)> {
    let min = caps.iter().copied().filter(|&c| c > 0).min()?;
    let max = caps.iter().copied().max()?;
    if min >= max {
        return None;
    }
    let pct = ((min * 100) / max).clamp(25, 65) as u32;
    let p_cores = caps.iter().filter(|&&c| c * 100 >= max * 85).count();
    Some((pct, p_cores))
}

/// Count CPUs in a Linux cpulist string such as `"0-7"` or `"0-1,4-5"`.
pub fn parse_cpulist_count(s: &str) -> usize {
    let mut n = 0usize;
    for part in s.trim().split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                if hi >= lo {
                    n += hi - lo + 1;
                }
            }
        } else if p.parse::<usize>().is_ok() {
            n += 1;
        }
    }
    n
}

/// Efficiency-core `cpu.uclamp.max` percentage from per-CPU `cpu_capacity`
/// readings (ARM64/Apple Silicon heterogeneous P+E topologies). Returns None
/// when all CPUs are homogeneous.
#[cfg(test)]
pub fn ecore_uclamp_from_caps(caps: &[u64]) -> Option<u32> {
    cpu_topology_from_caps(caps).map(|(pct, _)| pct)
}

/// Minimum `sched_util_min` (0..1024) for threads in `session.slice`
/// (compositor & shell) on heterogeneous P+E CPUs. Sitting just above the
/// efficiency-core capacity steers Linux EAS to place Hyprland / Quickshell on
/// performance cores without pinning them or preventing idle sleep.
/// Applied per-thread via `sched_setattr(2)` because cgroup v2 `cpu.uclamp.min`
/// is capped by parent `user.slice` (`0.00`). Returns None on homogeneous CPUs.
pub fn session_uclamp_min_from_ecore(ecore_pct: Option<u32>) -> Option<u32> {
    ecore_pct.map(|e| e.saturating_add(5).clamp(35, 75))
}

pub fn session_uclamp_min_units(ecore_pct: Option<u32>) -> Option<u32> {
    session_uclamp_min_from_ecore(ecore_pct).map(|pct| ((pct * 1024 + 50) / 100).min(1024))
}

/// Resolve the `session.slice` P-core boost target from the user preference
/// (`auto` | `on` | `off`) and hybrid CPU topology `(ecore_pct, p_cores)`.
/// In `auto`, skips chips with <= 2 P-cores (e.g. MacBook Neo / A18 Pro 2P+4E)
/// where pushing all session threads onto the 2 P-cores causes contention and
/// fanless thermal throttling.
pub fn session_uclamp_target(mode: &str, topo: Option<(u32, usize)>) -> Option<u32> {
    let (ecore_pct, p_cores) = topo?;
    match mode {
        "off" => None,
        "on" => session_uclamp_min_units(Some(ecore_pct)),
        _ => {
            if p_cores >= 4 {
                session_uclamp_min_units(Some(ecore_pct))
            } else {
                None
            }
        }
    }
}

/// Owned per-thread session `uclamp_min` overrides: `"pid:tid:start"` -> `(orig, wrote)`.
type OwnedTids = BTreeMap<String, (u32, u32)>;

fn parse_stat_starttime(stat: &str) -> Option<u64> {
    let after = stat.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse::<u64>().ok()
}

fn thread_start_time(pid: u32, tid: u32) -> Option<u64> {
    read_trim(&format!("/proc/{pid}/task/{tid}/stat")).and_then(|s| parse_stat_starttime(&s))
}

fn parse_tid_key(k: &str) -> Option<(u32, u32, u64)> {
    let mut it = k.split(':');
    let pid = it.next()?.parse::<u32>().ok()?;
    let tid = it.next()?.parse::<u32>().ok()?;
    let start = it.next()?.parse::<u64>().ok()?;
    if it.next().is_some() || pid == 0 || tid == 0 {
        return None;
    }
    Some((pid, tid, start))
}

/// Collect `(pid, tid, starttime)` thread identities belonging to `session.slice`.
fn session_slice_threads() -> Vec<(u32, u32, u64)> {
    let root = format!("{CGROOT}{}/session.slice", user_root());
    let mut stack = vec![(std::path::PathBuf::from(root), 0usize)];
    let mut pids = Vec::new();
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if visited >= 256 {
            break;
        }
        visited += 1;
        if let Ok(txt) = std::fs::read_to_string(dir.join("cgroup.procs")) {
            for line in txt.lines() {
                if let Ok(pid) = line.trim().parse::<u32>() {
                    if pid > 0 {
                        pids.push(pid);
                    }
                }
            }
        }
        if depth < 3 {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for ent in rd.flatten() {
                    if ent.file_type().is_ok_and(|t| t.is_dir()) {
                        stack.push((ent.path(), depth + 1));
                    }
                }
            }
        }
    }
    let mut tids = Vec::new();
    for pid in pids {
        if tids.len() >= 2048 {
            break;
        }
        let task_dir = format!("/proc/{pid}/task");
        if let Ok(rd) = std::fs::read_dir(&task_dir) {
            for ent in rd.flatten() {
                if tids.len() >= 2048 {
                    break;
                }
                if let Some(tid) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) {
                    if let Some(st) = thread_start_time(pid, tid) {
                        tids.push((pid, tid, st));
                    }
                }
            }
        }
    }
    tids
}

fn load_saved_session_tids(v: &Value) -> OwnedTids {
    let mut out = BTreeMap::new();
    let Some(obj) = v.get("saved_session_uclamp_tids").and_then(|x| x.as_object()) else {
        return out;
    };
    for (k, entry) in obj.iter().take(2048) {
        if parse_tid_key(k).is_none() {
            continue;
        }
        let Some(wrote) = entry
            .get("wrote")
            .and_then(|x| x.as_u64())
            .and_then(|x| u32::try_from(x).ok())
            .filter(|&x| x > 0 && x <= 1024)
        else {
            continue;
        };
        let orig = entry
            .get("orig")
            .and_then(|x| x.as_u64())
            .and_then(|x| u32::try_from(x).ok())
            .filter(|&x| x <= 1024)
            .unwrap_or(0);
        out.insert(k.clone(), (orig, wrote));
    }
    out
}

fn saved_tids_json(saved: &OwnedTids) -> Value {
    let m: Map = saved
        .iter()
        .map(|(k, (o, w))| (k.clone(), json!({"orig": *o as u64, "wrote": *w as u64})))
        .collect();
    Value::Object(m)
}

/// Restore ONLY the exact `(pid, tid, starttime)` thread identities recorded in
/// `saved` whose current clamp still matches what we wrote. Pre-existing threads
/// with matching clamps we never wrote, and recycled TIDs, are never touched.
/// Entries whose restoration fails are returned in `remaining` for retry.
fn release_session_tids_with<FStart, FGet, FSet>(
    saved: &OwnedTids,
    mut start_of: FStart,
    mut get_uclamp: FGet,
    mut set_uclamp: FSet,
) -> (usize, OwnedTids)
where
    FStart: FnMut(u32, u32) -> Option<u64>,
    FGet: FnMut(u32) -> Option<u32>,
    FSet: FnMut(u32, u32) -> bool,
{
    let mut n = 0;
    let mut rem = BTreeMap::new();
    for (k, &(orig, wrote)) in saved {
        let Some((pid, tid, start)) = parse_tid_key(k) else {
            continue;
        };
        if start_of(pid, tid) != Some(start) {
            continue; // thread exited or TID was recycled
        }
        if get_uclamp(tid) != Some(wrote) {
            continue; // changed externally since we wrote it
        }
        if set_uclamp(tid, orig) {
            n += 1;
        } else {
            rem.insert(k.clone(), (orig, wrote));
        }
    }
    (n, rem)
}

fn release_session_task_uclamp(saved: &OwnedTids) -> (usize, OwnedTids) {
    release_session_tids_with(
        saved,
        thread_start_time,
        crate::sys::get_task_uclamp_min,
        crate::sys::set_task_uclamp_min,
    )
}

/// Cached hybrid CPU topology `(ecore_uclamp_pct, p_cores)` (None on homogeneous CPUs).
pub fn cpu_topology() -> Option<(u32, usize)> {
    static TOPO: std::sync::OnceLock<Option<(u32, usize)>> = std::sync::OnceLock::new();
    *TOPO.get_or_init(|| {
        let mut caps = Vec::new();
        for cpu in 0..256 {
            let path = format!("/sys/devices/system/cpu/cpu{cpu}/cpu_capacity");
            let Some(v) = read_trim(&path).and_then(|s| s.parse::<u64>().ok()) else {
                if cpu > 0 && caps.is_empty() {
                    break;
                }
                continue;
            };
            caps.push(v);
        }
        if let Some(t) = cpu_topology_from_caps(&caps) {
            return Some(t);
        }
        // Intel hybrid (12th+ gen P+E cores expose cpu_atom + cpu_core).
        let has_atom = read_trim("/sys/devices/cpu_atom/cpus").is_some_and(|s| !s.is_empty());
        let core_list = read_trim("/sys/devices/cpu_core/cpus").unwrap_or_default();
        if has_atom && !core_list.is_empty() {
            Some((45, parse_cpulist_count(&core_list)))
        } else {
            None
        }
    })
}

/// Cached efficiency-core uclamp cap for this machine (None on homogeneous CPUs).
pub fn ecore_uclamp_pct() -> Option<u32> {
    cpu_topology().map(|(pct, _)| pct)
}

/// CPU QoS gate without memory pressure: hysteresis on CPU pressure
/// (`some avg10`). Conservative and off never open it.
pub fn cpu_busy_next(prev: bool, cpu_psi_some: f64, mode: &str) -> bool {
    let (on, off) = match mode {
        "proactive" => (CPU_BUSY_ON_PROACTIVE, CPU_BUSY_OFF_PROACTIVE),
        "auto" => (CPU_BUSY_ON_AUTO, CPU_BUSY_OFF_AUTO),
        _ => return false,
    };
    cpu_psi_some >= if prev { off } else { on }
}

/// A window is on screen when it is pinned or its workspace is the active
/// (or open special) workspace of some monitor. `active` holds
/// (active workspace id, special workspace id or 0) per monitor.
pub fn window_shown(ws: i64, pinned: bool, active: &[(i64, i64)]) -> bool {
    pinned || active.iter().any(|&(a, special)| a == ws || (special != 0 && special == ws))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QosTarget {
    pub cpu_weight: Option<u64>,
    pub uclamp_max_pct: Option<u32>,
}

impl QosTarget {
    pub const NONE: QosTarget = QosTarget { cpu_weight: None, uclamp_max_pct: None };
}

/// What the desktop says about a leaf, for `qos_policy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QosFacts {
    /// The leaf or its app (same comm) holds the focus.
    pub app_focused: bool,
    /// The leaf's app has a window on screen (see `window_shown`).
    pub app_visible: bool,
    /// Terminals and the audio stack: never napped.
    pub exempt_from_nap: bool,
    /// Seconds since the leaf (or its app) last had the focus.
    pub idle_s: u64,
}

/// CPU QoS for one leaf cgroup, in the spirit of macOS App Nap.
/// - The focused app is boosted (never clamped) while memory is under
///   pressure OR the CPUs are contended (`cpu_busy`): a parallel build with
///   plenty of free RAM is the common case.
/// - Batch work yields CPU in the same two cases. Under CPU contention alone
///   it yields by weight only: a weight costs a build nothing while nobody
///   else wants the CPU, whereas the clamp would slow it down regardless.
/// - Interactive/Helper apps are napped under memory pressure (or, in
///   `proactive`, after a long idle) and only with no window on screen: on a
///   tiling desktop an unfocused window is often still in use (a video next
///   to the editor), and macOS only naps occluded apps too.
/// - Services are never demoted: an input method or a desktop portal is a
///   `.service` as well, and nothing tells those from a batch daemon.
pub fn qos_policy(
    class: Class,
    level: Level,
    cpu_busy: bool,
    f: QosFacts,
    p: &MemProfile,
    mode: &str,
    ecore_uclamp: Option<u32>,
) -> QosTarget {
    if mode == "off" {
        return QosTarget::NONE;
    }
    let pressured = level != Level::Calm;
    let low = |w| QosTarget { cpu_weight: Some(w), uclamp_max_pct: ecore_uclamp };
    match class {
        Class::Foreground => {
            if pressured || cpu_busy {
                QosTarget { cpu_weight: Some(CPU_WEIGHT_FOREGROUND), uclamp_max_pct: None }
            } else {
                QosTarget::NONE
            }
        }
        Class::Batch => match level {
            Level::Critical => low(CPU_WEIGHT_BATCH_CRITICAL),
            Level::Elevated => low(CPU_WEIGHT_BATCH_ELEVATED),
            Level::Calm if cpu_busy => {
                QosTarget { cpu_weight: Some(CPU_WEIGHT_BATCH_ELEVATED), uclamp_max_pct: None }
            }
            Level::Calm => QosTarget::NONE,
        },
        Class::Interactive | Class::Helper => {
            if f.app_focused || f.exempt_from_nap || f.app_visible {
                return QosTarget::NONE;
            }
            let min_idle = match level {
                Level::Critical => p.idle_critical_s,
                Level::Elevated => p.idle_elevated_s,
                Level::Calm if mode == "proactive" => p.idle_elevated_s.saturating_mul(2),
                Level::Calm => return QosTarget::NONE,
            };
            if f.idle_s >= min_idle {
                low(CPU_WEIGHT_NAPPED)
            } else {
                QosTarget::NONE
            }
        }
        Class::Service | Class::Protected => QosTarget::NONE,
    }
}

fn parent_of(rel: &str) -> &str {
    rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("")
}

/// Where each CPU target goes. A weight only ranks a cgroup among its
/// siblings, so a leaf nested in a slice (Omarchy puts launcher apps in
/// app-graphical.slice, T3 Code its agents three slices deep) must be
/// weighted where its group meets the other apps:
/// * a slice whose leaves all want the same target gets it once, at the
///   highest such slice below `app_slice`;
/// * a boosted leaf (the focused app) also boosts every mixed slice above
///   it, so its group outweighs the other top-level apps.
///
/// `targets` holds every live leaf (NONE = leave alone); leaves outside
/// `app_slice` are weighted in place.
pub fn plan_cpu_weights(targets: &BTreeMap<String, QosTarget>, app_slice: &str) -> BTreeMap<String, QosTarget> {
    let prefix = format!("{app_slice}/");
    let uniform = |node: &str, t: QosTarget| {
        let under = format!("{node}/");
        targets.iter().filter(|(k, _)| k.starts_with(&under)).all(|(_, x)| *x == t)
    };
    let mut plan = BTreeMap::new();
    for (leaf, t) in targets {
        let Some(w) = t.cpu_weight else {
            continue;
        };
        if !leaf.starts_with(&prefix) {
            plan.insert(leaf.clone(), *t);
            continue;
        }
        let mut node = leaf.as_str();
        loop {
            let parent = parent_of(node);
            if parent == app_slice || !parent.starts_with(&prefix) || !uniform(parent, *t) {
                break;
            }
            node = parent;
        }
        plan.insert(node.to_string(), *t);
        if w > 100 {
            let mut anc = parent_of(node);
            while anc != app_slice && anc.starts_with(&prefix) {
                plan.entry(anc.to_string()).or_insert(*t);
                anc = parent_of(anc);
            }
        }
    }
    plan
}

fn uclamp_eq(live: Option<&str>, wrote: &str) -> bool {
    let Some(live) = live else {
        return false;
    };
    if live == wrote {
        return true;
    }
    match (live.parse::<f64>(), wrote.parse::<f64>()) {
        (Ok(a), Ok(b)) => (a - b).abs() <= 0.15,
        _ => false,
    }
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

/// `some avg10` of a pressure file (PSI format).
fn psi_some_avg10(text: &str) -> Option<f64> {
    text.lines()
        .find(|l| l.starts_with("some"))
        .and_then(|l| l.split_whitespace().find_map(|t| t.strip_prefix("avg10=")))
        .and_then(|v| v.parse().ok())
}

fn self_psi(rel: &str) -> f64 {
    read_trim(&format!("{CGROOT}{rel}/memory.pressure"))
        .and_then(|s| psi_some_avg10(&s))
        .unwrap_or(0.0)
}

/// System CPU pressure (0 when PSI is unavailable).
fn cpu_psi_some() -> f64 {
    read_trim("/proc/pressure/cpu").and_then(|s| psi_some_avg10(&s)).unwrap_or(0.0)
}

/// Cumulative `workingset_refault_file` of /proc/vmstat, in pages.
fn parse_refault_file(vmstat: &str) -> Option<u64> {
    vmstat
        .lines()
        .find_map(|l| l.strip_prefix("workingset_refault_file "))
        .and_then(|v| v.trim().parse().ok())
}

fn refault_file_pages() -> Option<u64> {
    read_trim("/proc/vmstat").and_then(|s| parse_refault_file(&s))
}

fn has_controller(rel: &str, file: &str, name: &str) -> bool {
    read_trim(&format!("{CGROOT}{rel}/{file}")).is_some_and(|s| s.split_whitespace().any(|c| c == name))
}

/// True when a `sched_ext` BPF scheduler (e.g. `scx_lavd`, `scx_bpfland`) is active:
/// yield CPU QoS writes so we never fight the external scheduler.
pub fn sched_ext_active() -> bool {
    read_trim("/sys/kernel/sched_ext/state").as_deref() == Some("enabled")
}

/// True when no child of `rel` carries a CPU setting (weight, quota, clamp, idle)
/// other than the defaults: switching the controller off would drop it.
fn children_cpu_default(rel: &str) -> bool {
    let Ok(rd) = fs::read_dir(format!("{CGROOT}{rel}")) else {
        return false;
    };
    for e in rd.flatten() {
        if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let child = format!("{rel}/{}", e.file_name().to_string_lossy());
        if read_cpu_weight(&child).is_some_and(|w| w != 100)
            || read_cpu_idle(&child).is_some_and(|i| i != 0)
            || read_uclamp_max(&child).is_some_and(|u| u != "max")
            || read_trim(&format!("{CGROOT}{child}/cpu.max")).is_some_and(|m| !m.starts_with("max"))
        {
            return false;
        }
    }
    true
}

/// Switch off a cpu controller we enabled, unless it is already off or a
/// child now carries a CPU setting that is not ours to drop.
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

fn read_cpu_weight(rel: &str) -> Option<u64> {
    read_trim(&format!("{CGROOT}{rel}/cpu.weight")).and_then(|s| s.parse().ok())
}

fn write_cpu_weight(rel: &str, value: &str) -> bool {
    cg_write(rel, "cpu.weight", value)
}

fn read_cpu_idle(rel: &str) -> Option<u64> {
    read_trim(&format!("{CGROOT}{rel}/cpu.idle")).and_then(|s| s.parse().ok())
}

fn write_cpu_idle(rel: &str, value: &str) -> bool {
    cg_write(rel, "cpu.idle", value)
}

/// Owned per-thread `timerslack_ns` overrides (rootless on user-namespace
/// Chromium/Electron renderers): `"pid:tid:start"` -> `(orig_ns, wrote_ns)`.
type OwnedSlack = BTreeMap<String, (u64, u64)>;

fn read_timerslack_ns(pid: u32, tid: u32) -> Option<u64> {
    read_trim(&format!("/proc/{pid}/task/{tid}/timerslack_ns")).and_then(|s| s.parse().ok())
}

fn write_timerslack_ns(pid: u32, tid: u32, ns: u64) -> bool {
    crate::safefs::write_kernel_io(&format!("/proc/{pid}/task/{tid}/timerslack_ns"), &ns.to_string()).is_ok()
}

fn load_saved_timerslack_tids(v: &Value) -> OwnedSlack {
    let mut out = BTreeMap::new();
    let Some(obj) = v.get("saved_timerslack_tids").and_then(|x| x.as_object()) else {
        return out;
    };
    for (k, entry) in obj.iter().take(1024) {
        if parse_tid_key(k).is_none() {
            continue;
        }
        let Some(wrote) = entry.get("wrote").and_then(|x| x.as_u64()).filter(|&x| x >= 1_000_000 && x <= 1_000_000_000) else {
            continue;
        };
        let orig = entry.get("orig").and_then(|x| x.as_u64()).filter(|&x| x > 0 && x <= 1_000_000_000).unwrap_or(50_000);
        out.insert(k.clone(), (orig, wrote));
    }
    out
}

fn saved_slack_json(saved: &OwnedSlack) -> Value {
    let m: Map = saved
        .iter()
        .map(|(k, (o, w))| (k.clone(), json!({"orig": *o, "wrote": *w})))
        .collect();
    Value::Object(m)
}

fn release_timerslack_tids_with<FStart, FGet, FSet>(
    saved: &OwnedSlack,
    mut start_of: FStart,
    mut get_slack: FGet,
    mut set_slack: FSet,
) -> (usize, OwnedSlack)
where
    FStart: FnMut(u32, u32) -> Option<u64>,
    FGet: FnMut(u32, u32) -> Option<u64>,
    FSet: FnMut(u32, u32, u64) -> bool,
{
    let mut n = 0;
    let mut rem = BTreeMap::new();
    for (k, &(orig, wrote)) in saved {
        let Some((pid, tid, start)) = parse_tid_key(k) else {
            continue;
        };
        if start_of(pid, tid) != Some(start) {
            continue;
        }
        if get_slack(pid, tid) != Some(wrote) {
            continue;
        }
        if set_slack(pid, tid, orig) {
            n += 1;
        } else {
            rem.insert(k.clone(), (orig, wrote));
        }
    }
    (n, rem)
}

fn release_timerslack_tids(saved: &OwnedSlack) -> (usize, OwnedSlack) {
    release_timerslack_tids_with(saved, thread_start_time, read_timerslack_ns, write_timerslack_ns)
}

fn read_uclamp_max(rel: &str) -> Option<String> {
    read_trim(&format!("{CGROOT}{rel}/cpu.uclamp.max")).filter(|s| !s.is_empty())
}

fn write_uclamp_max(rel: &str, value: &str) -> bool {
    cg_write(rel, "cpu.uclamp.max", value)
}

fn read_uclamp_min(rel: &str) -> Option<String> {
    read_trim(&format!("{CGROOT}{rel}/cpu.uclamp.min")).filter(|s| !s.is_empty())
}

fn write_uclamp_min(rel: &str, value: &str) -> bool {
    cg_write(rel, "cpu.uclamp.min", value)
}

fn read_mem_low(rel: &str) -> Option<u64> {
    read_trim(&format!("{CGROOT}{rel}/memory.low")).and_then(|s| s.parse().ok())
}

fn write_mem_low(rel: &str, value: &str) -> bool {
    cg_write(rel, "memory.low", value)
}

/// False only when the cgroup is known to be gone (an unreadable one may
/// still hold a setting of ours).
fn still_there(rel: &str) -> bool {
    crate::cg_exists(rel) != Some(false)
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
/// comms, the focused pid and its comm, and MRU focusHistoryID ranks.
struct Desktop {
    blind: bool,
    windowed: BTreeSet<u64>,
    windowed_comms: BTreeSet<String>,
    /// Pids (and their non-generic comms) with a window on screen.
    visible: BTreeSet<u64>,
    visible_comms: BTreeSet<String>,
    /// Minimum `focusHistoryID` per windowed pid (0 = focused, higher = older).
    focus_rank: BTreeMap<u64, i64>,
    focus_rank_comm: BTreeMap<String, i64>,
    focus_state: FocusState,
    focus: Option<u64>,
    focus_comm: Option<String>,
}

fn desktop() -> Desktop {
    let mons = monitors();
    let wins = clients(&mons);
    let windowed: BTreeSet<u64> = wins.iter().map(|w| w.pid).collect();
    let mut focus_rank: BTreeMap<u64, i64> = BTreeMap::new();
    let mut focus_rank_comm: BTreeMap<String, i64> = BTreeMap::new();
    for w in &wins {
        focus_rank
            .entry(w.pid)
            .and_modify(|r| *r = (*r).min(w.focus_history_id))
            .or_insert(w.focus_history_id);
        let c = comm(w.pid);
        if !GENERIC_COMMS.contains(&c.as_str()) {
            focus_rank_comm
                .entry(c)
                .and_modify(|r| *r = (*r).min(w.focus_history_id))
                .or_insert(w.focus_history_id);
        }
    }
    let active: Vec<(i64, i64)> = mons.iter().map(|m| (m.ws, m.special_ws)).collect();
    let visible: BTreeSet<u64> = wins
        .iter()
        .filter(|w| window_shown(w.ws, w.pinned, &active))
        .map(|w| w.pid)
        .collect();
    let visible_comms: BTreeSet<String> = visible
        .iter()
        .map(|p| comm(*p))
        .filter(|c| !GENERIC_COMMS.contains(&c.as_str()))
        .collect();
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
    Desktop {
        blind,
        windowed,
        windowed_comms,
        visible,
        visible_comms,
        focus_rank,
        focus_rank_comm,
        focus_state,
        focus,
        focus_comm,
    }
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

    /// The leaf, or its app (same comm), has a window on screen.
    fn app_visible(&self, pids: &[u64], comms: &[String]) -> bool {
        pids.iter().any(|p| self.visible.contains(p)) || comms.iter().any(|c| self.visible_comms.contains(c))
    }

    /// Best MRU focus rank for this leaf (0 = focused, 1 = previous window, higher = older).
    fn mru_rank(&self, pids: &[u64], comms: &[String]) -> i64 {
        let mut best = i64::MAX;
        for p in pids {
            if let Some(&r) = self.focus_rank.get(p) {
                best = best.min(r);
            }
        }
        for c in comms {
            if let Some(&r) = self.focus_rank_comm.get(c) {
                best = best.min(r);
            }
        }
        best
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

fn write_state(v: &Value) -> bool {
    runtime().is_some_and(|d| d.write_atomic(STATE, v.to_string().as_bytes()).is_ok())
}

/// cgroup -> (memory.high it had before us, value we last wrote).
type Owned = BTreeMap<String, (String, u64)>;
/// cgroup -> (string orig, string wrote) for string-valued knobs like cpu.uclamp.max.
type OwnedStr = BTreeMap<String, (String, String)>;

fn load_saved_u64(v: &Value, key: &str, default_orig: &str) -> Owned {
    let mut out = BTreeMap::new();
    if let Some(m) = v.get(key).and_then(|s| s.as_object()) {
        for (k, val) in m.iter().take(4096) {
            if !crate::cg_path_ok(k) {
                continue;
            }
            let orig = val
                .get("orig")
                .and_then(|o| o.as_str())
                .filter(|o| *o == "max" || (!o.is_empty() && o.len() <= 20 && o.bytes().all(|c| c.is_ascii_digit())))
                .unwrap_or(default_orig);
            let wrote = val.get("wrote").and_then(|w| w.as_u64()).unwrap_or(0);
            out.insert(k.clone(), (orig.to_string(), wrote));
        }
    }
    out
}

fn valid_uclamp_val(s: &str) -> bool {
    s == "max"
        || (!s.is_empty()
            && s.len() <= 16
            && s.bytes().all(|c| c.is_ascii_digit() || c == b'.')
            && s.parse::<f64>().is_ok_and(|n| (0.0..=100.0).contains(&n)))
}

fn load_saved_str(v: &Value, key: &str, default_orig: &str) -> OwnedStr {
    let mut out = BTreeMap::new();
    if let Some(m) = v.get(key).and_then(|s| s.as_object()) {
        for (k, val) in m.iter().take(4096) {
            if !crate::cg_path_ok(k) {
                continue;
            }
            let orig = val
                .get("orig")
                .and_then(|o| o.as_str())
                .filter(|o| valid_uclamp_val(o))
                .unwrap_or(default_orig);
            let Some(wrote) = val.get("wrote").and_then(|w| w.as_str()).filter(|w| valid_uclamp_val(w)) else {
                continue;
            };
            out.insert(k.clone(), (orig.to_string(), wrote.to_string()));
        }
    }
    out
}

/// Slices whose cpu controller we switched on.
fn load_saved_ctrl(v: &Value) -> BTreeSet<String> {
    v.get("saved_ctrl")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .take(256)
                .filter_map(|e| e.as_str())
                .filter(|k| crate::cg_path_ok(k))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn ctrl_json(ctrl: &BTreeSet<String>) -> Value {
    Value::from(ctrl.iter().map(|k| Value::from(k.as_str())).collect::<Vec<Value>>())
}

fn saved_json(saved: &Owned) -> Value {
    let m: Map = saved
        .iter()
        .map(|(k, (o, w))| (k.clone(), json!({"orig": o, "wrote": w})))
        .collect();
    Value::Object(m)
}

fn saved_str_json(saved: &OwnedStr) -> Value {
    let m: Map = saved
        .iter()
        .map(|(k, (o, w))| (k.clone(), json!({"orig": o, "wrote": w})))
        .collect();
    Value::Object(m)
}

/// Restore every limit/QoS knob we set (daemon start/stop, governor-release).
/// Only values still equal to what we wrote: anything else was changed since
/// by someone else (thaw, the user) and is theirs now. Ownership of any entry
/// whose restoration fails is retained in governor.json for later retry.
pub fn release_all() -> usize {
    let v = read_state();
    let saved = load_saved_u64(&v, "saved", "max");
    let saved_cpu = load_saved_u64(&v, "saved_cpu", "100");
    let saved_cpu_idle = load_saved_u64(&v, "saved_cpu_idle", "0");
    let saved_uclamp = load_saved_str(&v, "saved_uclamp", "max");
    let saved_uclamp_min = load_saved_str(&v, "saved_uclamp_min", "0.00");
    let saved_session_tids = load_saved_session_tids(&v);
    let saved_timerslack_tids = load_saved_timerslack_tids(&v);
    // memory.low written by an earlier version (the focused-app protection,
    // since removed): still restored so an upgrade leaves nothing behind.
    let saved_low = load_saved_u64(&v, "saved_low", "0");
    let saved_ctrl = load_saved_ctrl(&v);
    let skip: BTreeSet<String> = marker_units().into_iter().collect();
    let mut rem_saved: Owned = BTreeMap::new();
    let mut rem_cpu: Owned = BTreeMap::new();
    let mut rem_cpu_idle: Owned = BTreeMap::new();
    let mut rem_uclamp: OwnedStr = BTreeMap::new();
    let mut rem_uclamp_min: OwnedStr = BTreeMap::new();
    let mut rem_session_tids: OwnedTids = BTreeMap::new();
    let mut rem_timerslack_tids: OwnedSlack = BTreeMap::new();
    let mut rem_low: Owned = BTreeMap::new();
    let mut rem_ctrl: BTreeSet<String> = BTreeSet::new();
    let mut n = 0;
    for (rel, (orig, wrote)) in &saved {
        // A unit frozen by us owns its memory.high (freeze squeeze); thaw
        // restores it, so leave it alone here.
        if skip.contains(&unit_of(rel)) || read_high(rel) != Some(*wrote) {
            continue;
        }
        if write_high(rel, orig) {
            n += 1;
        } else {
            rem_saved.insert(rel.clone(), (orig.clone(), *wrote));
        }
    }
    for (rel, (orig, wrote)) in &saved_cpu {
        if read_cpu_weight(rel) != Some(*wrote) {
            continue;
        }
        if write_cpu_weight(rel, orig) {
            n += 1;
        } else {
            rem_cpu.insert(rel.clone(), (orig.clone(), *wrote));
        }
    }
    for (rel, (orig, wrote)) in &saved_cpu_idle {
        if read_cpu_idle(rel) != Some(*wrote) {
            continue;
        }
        if write_cpu_idle(rel, orig) {
            n += 1;
        } else {
            rem_cpu_idle.insert(rel.clone(), (orig.clone(), *wrote));
        }
    }
    for (rel, (orig, wrote)) in &saved_uclamp {
        let live = read_uclamp_max(rel);
        if !uclamp_eq(live.as_deref(), wrote) {
            continue;
        }
        if write_uclamp_max(rel, orig) {
            n += 1;
        } else {
            rem_uclamp.insert(rel.clone(), (orig.clone(), wrote.clone()));
        }
    }
    for (rel, (orig, wrote)) in &saved_uclamp_min {
        let live = read_uclamp_min(rel);
        if !uclamp_eq(live.as_deref(), wrote) {
            continue;
        }
        if write_uclamp_min(rel, orig) {
            n += 1;
        } else {
            rem_uclamp_min.insert(rel.clone(), (orig.clone(), wrote.clone()));
        }
    }
    if !saved_session_tids.is_empty() {
        let (restored, rem) = release_session_task_uclamp(&saved_session_tids);
        n += restored;
        rem_session_tids = rem;
    }
    if !saved_timerslack_tids.is_empty() {
        let (restored, rem) = release_timerslack_tids(&saved_timerslack_tids);
        n += restored;
        rem_timerslack_tids = rem;
    }
    for (rel, (orig, wrote)) in &saved_low {
        if read_mem_low(rel) != Some(*wrote) {
            continue;
        }
        if write_mem_low(rel, orig) {
            n += 1;
        } else {
            rem_low.insert(rel.clone(), (orig.clone(), *wrote));
        }
    }
    // Last: the weights above live in files the controller provides.
    for rel in &saved_ctrl {
        if !has_controller(rel, "cgroup.subtree_control", "cpu") || !children_cpu_default(rel) {
            continue;
        }
        if cg_write(rel, "cgroup.subtree_control", "-cpu") {
            n += 1;
        } else {
            rem_ctrl.insert(rel.clone());
        }
    }
    let mut out = json!({
        "level": "calm",
        "enabled": true,
        "saved": saved_json(&rem_saved),
        "saved_cpu": saved_json(&rem_cpu),
        "saved_cpu_idle": saved_json(&rem_cpu_idle),
        "saved_uclamp": saved_str_json(&rem_uclamp),
        "saved_uclamp_min": saved_str_json(&rem_uclamp_min),
        "saved_session_uclamp_tids": saved_tids_json(&rem_session_tids),
        "saved_timerslack_tids": saved_slack_json(&rem_timerslack_tids),
        "saved_ctrl": ctrl_json(&rem_ctrl),
        "limited": Vec::<Value>::new(),
        "napped": Vec::<Value>::new(),
        "events": Vec::<Value>::new(),
        "stall_ms_5m": json!({"some": 0, "full": 0}),
        "nudge": Value::Null,
        "filecache_guard": false,
        "refault_mb_s": 0.0,
        "cpu_busy": false,
        "reclaimed_mb": 0
    });
    if !rem_low.is_empty() {
        out["saved_low"] = saved_json(&rem_low);
    }
    let _ = write_state(&out);
    n
}

// ---------- the controller ----------

struct Cand {
    rel: String,
    name: String,
    cur: u64,
    psi: f64,
    idle: Duration,
    rank: i64,
    stat: ScopeStat,
    focused_browser: bool,
    eager: bool,
    pol: ReclaimPolicy,
}

pub struct Governor {
    level: Level,
    profile: MemProfile,
    saved: Owned,
    saved_cpu: Owned,
    saved_cpu_idle: Owned,
    saved_uclamp: OwnedStr,
    saved_uclamp_min: OwnedStr,
    saved_session_tids: OwnedTids,
    saved_timerslack_tids: OwnedSlack,
    /// Slices whose cpu controller we switched on to weight their children.
    saved_ctrl: BTreeSet<String>,
    last_focus: BTreeMap<String, Instant>,
    /// Bytes reclaimed from a leaf since it (or its app) was last focused.
    idle_reclaimed: BTreeMap<String, u64>,
    /// (peak memory.current, when it was set): decays after PEAK_WINDOW.
    recent_peak: BTreeMap<String, (u64, Instant)>,
    /// Per-scope AIMD closed-loop state (two-speed EWMA, working set, incompressibility).
    scope_loop: BTreeMap<String, ScopeLoopState>,
    /// Holt predictive runway + 5-minute PSI stall ring.
    holt: HoltTracker,
    /// 12-entry merged Explain event ring for the HUD & tooltip.
    events: VecDeque<GovEvent>,
    /// Optional 1-verb Smart Nudge (`zram_full` | `runway`).
    nudge: Value,
    started: Instant,
    /// Bytes that went to swap/zram through our reclaim requests.
    reclaimed_total: u64,
    /// CPU QoS gate without memory pressure (hysteresis on CPU pressure).
    cpu_busy: bool,
    /// Last `workingset_refault_file` reading, and the smoothed rate (MiB/s).
    refault_prev: Option<(u64, Instant)>,
    refault_rate: f64,
    /// Calm refault guard (hysteresis).
    fc_guard: bool,
    /// Consecutive ticks without any QoS target.
    qos_idle_ticks: u32,
    /// Slices whose cpu controller could not be switched on (not retried).
    ctrl_failed: BTreeSet<String>,
    /// Session thread identities (`"pid:tid:start"`) where `sched_setattr` failed
    /// (e.g. `EPERM` on setuid helpers or `EINVAL` when `want > uclamp_max`).
    session_tid_failed: BTreeSet<String>,
    /// Thread identities (`"pid:tid:start"`) where `timerslack_ns` write failed
    /// (e.g. `EPERM` on non-user-namespace threads — never retried).
    timerslack_failed: BTreeSet<String>,
}

impl Governor {
    pub fn new() -> Self {
        let n = release_all();
        if n > 0 {
            eprintln!("governor: restored {n} cgroup limit(s) left by a previous run");
        }
        let rem = read_state();
        let profile = MemProfile::current();
        eprintln!("governor: {}", profile.summary());
        Governor {
            level: Level::Calm,
            profile,
            saved: load_saved_u64(&rem, "saved", "max"),
            saved_cpu: load_saved_u64(&rem, "saved_cpu", "100"),
            saved_cpu_idle: load_saved_u64(&rem, "saved_cpu_idle", "0"),
            saved_uclamp: load_saved_str(&rem, "saved_uclamp", "max"),
            saved_uclamp_min: load_saved_str(&rem, "saved_uclamp_min", "0.00"),
            saved_session_tids: load_saved_session_tids(&rem),
            saved_timerslack_tids: load_saved_timerslack_tids(&rem),
            saved_ctrl: load_saved_ctrl(&rem),
            last_focus: BTreeMap::new(),
            idle_reclaimed: BTreeMap::new(),
            recent_peak: BTreeMap::new(),
            scope_loop: BTreeMap::new(),
            holt: HoltTracker::default(),
            events: VecDeque::with_capacity(EVENT_RING_MAX),
            nudge: Value::Null,
            started: Instant::now(),
            reclaimed_total: 0,
            cpu_busy: false,
            refault_prev: None,
            refault_rate: 0.0,
            fc_guard: false,
            qos_idle_ticks: 0,
            ctrl_failed: BTreeSet::new(),
            session_tid_failed: BTreeSet::new(),
            timerslack_failed: BTreeSet::new(),
        }
    }

    pub fn level(&self) -> Level {
        self.level
    }

    /// Fast 500 ms telemetry update for Holt predictive runway and lag-free PSI stall proof.
    pub fn sample_fast(&mut self, total_mb: u64, avail_mb: u64, psi_some_us: u64, psi_full_us: u64) {
        self.holt
            .sample(Instant::now(), total_mb, avail_mb, psi_some_us, psi_full_us);
    }

    /// Sub-millisecond focus wakeup called immediately on Hyprland `activewindow` events.
    /// Restores any owned throttle/nap/idle/timerslack knobs on the newly focused scope
    /// without waiting for the 2 s control tick.
    pub fn on_focus(&mut self, pid: u64) {
        let Some((rel, _)) = proc_cgroup(pid) else {
            return;
        };
        if !crate::cg_path_ok(&rel) {
            return;
        }
        let now = Instant::now();
        self.last_focus.insert(rel.clone(), now);
        self.idle_reclaimed.remove(&rel);
        let stat = read_scope_stat(&rel);
        if stat.active_anon > 0 {
            self.scope_loop.entry(rel.clone()).or_default().working_set_bytes = stat.active_anon;
        }

        let mut woke = false;
        // 1. Release memory.high if we owned it.
        if let Some((orig, wrote)) = self.saved.get(&rel).cloned() {
            if read_high(&rel) == Some(wrote) && write_high(&rel, &orig) {
                self.saved.remove(&rel);
                woke = true;
            }
        }
        // 2. Restore cpu.idle=0 and cpu.uclamp.max=max on the scope & its parent slice.
        let app_slice = format!("{}/app.slice", user_root());
        let mut nodes = vec![rel.clone()];
        let mut anc = parent_of(&rel);
        while !anc.is_empty() && anc != app_slice && anc.starts_with(&format!("{app_slice}/")) {
            nodes.push(anc.to_string());
            anc = parent_of(anc);
        }
        for node in &nodes {
            if self.saved_cpu_idle.contains_key(node) && self.apply_cpu_idle(node, false) {
                woke = true;
            }
            if self.saved_uclamp.contains_key(node) {
                self.apply_uclamp_max(node, None);
                woke = true;
            }
            if let Some(wrote) = self.saved_cpu.get(node).map(|(_, w)| *w) {
                if wrote < 100 {
                    self.apply_cpu_weight(node, None);
                    woke = true;
                }
            }
        }
        // 3. Immediately boost focused scope if pressured or CPU contended (unless sched_ext).
        if !sched_ext_active() && (self.level != Level::Calm || self.cpu_busy) && pref_num("govAppNap", 1.0) > 0.0 {
            for node in &nodes {
                if read_cpu_weight(node).is_some() {
                    let _ = self.apply_cpu_weight(node, Some(CPU_WEIGHT_FOREGROUND));
                }
            }
        }
        // 4. Restore any coalesced timerslack_ns on threads belonging to this scope.
        let pids: BTreeSet<u32> = procs(&rel)
            .into_iter()
            .filter_map(|p| u32::try_from(p).ok())
            .collect();
        if !pids.is_empty() && !self.saved_timerslack_tids.is_empty() {
            let mut to_restore: OwnedSlack = BTreeMap::new();
            for (k, &v) in &self.saved_timerslack_tids {
                if parse_tid_key(k).is_some_and(|(p, _, _)| pids.contains(&p)) {
                    to_restore.insert(k.clone(), v);
                }
            }
            if !to_restore.is_empty() {
                let (restored, rem) = release_timerslack_tids(&to_restore);
                for k in to_restore.keys() {
                    if !rem.contains_key(k) {
                        self.saved_timerslack_tids.remove(k);
                    }
                }
                if restored > 0 {
                    woke = true;
                }
            }
        }
        if woke {
            let _ = self.persist();
            let app = comm(pid);
            let label_str = if app.is_empty() { unit_of(&rel) } else { app };
            push_event(&mut self.events, "unnap", &label_str, 0, "focused");
        }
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
            self.cpu_busy = false;
            self.fc_guard = false;
            self.nudge = Value::Null;
            self.session_tid_failed.clear();
            self.timerslack_failed.clear();
            if !self.saved.is_empty()
                || !self.saved_cpu.is_empty()
                || !self.saved_cpu_idle.is_empty()
                || !self.saved_uclamp.is_empty()
                || !self.saved_uclamp_min.is_empty()
                || !self.saved_session_tids.is_empty()
                || !self.saved_timerslack_tids.is_empty()
                || !self.saved_ctrl.is_empty()
            {
                let _ = self.persist();
                release_all();
                let rem = read_state();
                self.saved = load_saved_u64(&rem, "saved", "max");
                self.saved_cpu = load_saved_u64(&rem, "saved_cpu", "100");
                self.saved_cpu_idle = load_saved_u64(&rem, "saved_cpu_idle", "0");
                self.saved_uclamp = load_saved_str(&rem, "saved_uclamp", "max");
                self.saved_uclamp_min = load_saved_str(&rem, "saved_uclamp_min", "0.00");
                self.saved_session_tids = load_saved_session_tids(&rem);
                self.saved_timerslack_tids = load_saved_timerslack_tids(&rem);
                self.saved_ctrl = load_saved_ctrl(&rem);
                if self.saved.is_empty()
                    && self.saved_cpu.is_empty()
                    && self.saved_cpu_idle.is_empty()
                    && self.saved_uclamp.is_empty()
                    && self.saved_uclamp_min.is_empty()
                    && self.saved_session_tids.is_empty()
                    && self.saved_timerslack_tids.is_empty()
                    && self.saved_ctrl.is_empty()
                {
                    eprintln!("governor: disabled by pref, limits released");
                }
            }
            self.write_status(&[], &[], false);
            return;
        }
        let swp = u32::try_from(vm_swappiness()).ok();
        let (zram_tot, zram_free) = crate::zram_stats();
        let proactive_swp = proactive_swap_free_mb(self.profile.total_mb, zram_tot, zram_free);
        let free_swp = swap_free_mb();
        let reclaim_on = pref_num("govReclaim", 1.0) > 0.0;
        let app_nap_on = pref_num("govAppNap", 1.0) > 0.0;
        let session_boost_mode = pref_str("govSessionBoost", "auto");
        let rules = mem_rules();
        let scx_on = sched_ext_active();
        let p = self.profile.tuned(&mode, swp, proactive_swp);
        // Use the higher of 10 s avg10 and instantaneous PSI stall rate so
        // sudden stalls escalate without waiting for the 10 s moving average.
        let eff_psi_some = psi_some.max(self.holt.inst_psi_some_pct);
        // TM_GOV_LEVEL pins the level (testing), like the other TM_* knobs.
        let mut lvl = match std::env::var("TM_GOV_LEVEL").as_deref() {
            Ok("calm") => Level::Calm,
            Ok("elevated") => Level::Elevated,
            Ok("critical") => Level::Critical,
            _ => level(&p, avail_pct, eff_psi_some, self.level),
        };
        if std::env::var("TM_GOV_LEVEL").is_err() {
            if let Some(pred) = self.holt.predictive_level(&p) {
                if (pred == Level::Critical && lvl != Level::Critical)
                    || (pred == Level::Elevated && lvl == Level::Calm)
                {
                    lvl = pred;
                }
            }
        }
        if lvl != self.level {
            eprintln!(
                "governor: {} -> {} ({avail_pct:.1}% avail, psi_some {eff_psi_some:.1})",
                self.level.as_str(),
                lvl.as_str()
            );
            self.level = lvl;
        }

        let now = Instant::now();
        // File refault rate: how much evicted cache the kernel is reading back.
        if let Some(pages) = refault_file_pages() {
            if let Some((prev, at)) = self.refault_prev {
                let dt = now.duration_since(at).as_secs_f64();
                let sample = refault_rate_mb_s(prev, pages, dt, crate::sys::page_size());
                self.refault_rate = refault_smooth(self.refault_rate, sample);
            }
            self.refault_prev = Some((pages, now));
        }
        let fc_guard = reclaim_on
            && lvl == Level::Calm
            && refault_guard(self.fc_guard, self.refault_rate, &mode, swp, proactive_swp);
        if fc_guard != self.fc_guard {
            eprintln!(
                "governor: refault guard {} ({:.1} MiB/s of file cache read back)",
                if fc_guard { "on" } else { "off" },
                self.refault_rate
            );
            self.fc_guard = fc_guard;
        }
        let cpu_psi = cpu_psi_some();
        let cpu_busy = app_nap_on && !scx_on && cpu_busy_next(self.cpu_busy, cpu_psi, &mode);
        if cpu_busy != self.cpu_busy {
            eprintln!(
                "governor: cpu qos {} (cpu pressure {cpu_psi:.0}%)",
                if cpu_busy { "on" } else { "off" }
            );
            self.cpu_busy = cpu_busy;
        }
        let topo = cpu_topology();
        let ecore = topo.map(|(pct, _)| pct);
        let desk = desktop();
        let ours_frozen: BTreeSet<String> = marker_units().into_iter().collect();

        let mut limited: Vec<(String, String, u64, u64)> = Vec::new(); // (unit, label, cur, high)
        let mut budget = if !reclaim_on {
            0
        } else if fc_guard {
            BUDGET_CALM_FILECACHE
        } else {
            p.budget(lvl)
        };
        let mut cands: Vec<Cand> = Vec::new();
        let mut live: BTreeSet<String> = BTreeSet::new();
        // Every live leaf's CPU target (NONE = leave alone), and the
        // demoted ones with their pids (for the status list).
        let mut targets: BTreeMap<String, QosTarget> = BTreeMap::new();
        let mut idle_targets: BTreeSet<String> = BTreeSet::new();
        let mut slack_targets: BTreeMap<u32, u64> = BTreeMap::new(); // pid -> target timerslack_ns
        let mut demoted: Vec<(String, Vec<u64>)> = Vec::new();
        let mut biggest_hog: Option<(u64, String)> = None;

        for rel in leaves() {
            let pids = procs(&rel);
            if pids.is_empty() {
                continue;
            }
            live.insert(rel.clone());
            let comms: Vec<String> = pids.iter().map(|p| comm(*p)).collect();
            let (class, _, app_focused) = desk.facts(&rel, &pids, &comms);
            let app_visible = desk.app_visible(&pids, &comms);
            let rule = leaf_rule(&comms, &rules);
            let browser_electron = is_browser_or_electron(&comms, &unit_of(&rel));
            let stat = read_scope_stat(&rel);
            {
                let ls = self.scope_loop.entry(rel.clone()).or_default();
                ls.observe(&stat, now);
                if app_focused && stat.active_anon > 0 {
                    ls.working_set_bytes = stat.active_anon;
                }
            }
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
            let lbl = label(&rel, &pids);
            if !app_focused && class != Class::Protected && rule != Some("pin") && cur >= p.min_leaf_bytes() {
                if biggest_hog.as_ref().is_none_or(|(b, _)| cur > *b) {
                    biggest_hog = Some((cur, lbl.clone()));
                }
            }
            let since = self.last_focus.get(&rel).copied().unwrap_or(self.started);
            let idle = now.duration_since(since);
            let exempt_nap = rule == Some("pin") || comms.iter().any(|c| EXCLUDE_COMMS.contains(&c.as_str()));

            // CPU QoS target; applied after the loop, where the leaf's
            // group meets the other apps (see plan_cpu_weights).
            let qos = if desk.blind || !app_nap_on || scx_on {
                QosTarget::NONE
            } else {
                let facts = QosFacts {
                    app_focused,
                    app_visible,
                    exempt_from_nap: exempt_nap,
                    idle_s: idle.as_secs(),
                };
                qos_policy(class, lvl, cpu_busy, facts, &p, &mode, ecore)
            };
            targets.insert(rel.clone(), qos);
            if qos.cpu_weight.is_some_and(|w| w < 100) {
                demoted.push((rel.clone(), pids.clone()));
            }

            // SCHED_IDLE (`cpu.idle=1`): batch under Critical, or long-napped
            // hidden apps, when not pinned / visible / sched_ext.
            if !desk.blind && app_nap_on && !scx_on && !exempt_nap && !app_focused && !app_visible {
                let want_idle = (class == Class::Batch && lvl == Level::Critical)
                    || (qos.cpu_weight == Some(CPU_WEIGHT_NAPPED)
                        && idle.as_secs()
                            >= if lvl == Level::Critical {
                                p.idle_critical_s.saturating_mul(2)
                            } else {
                                p.idle_elevated_s.saturating_mul(2)
                            });
                if want_idle {
                    idle_targets.insert(rel.clone());
                }
            }

            // Rootless UserNS timerslack_ns coalescing for hidden background
            // Browser/Electron or napped scopes (works rootlessly on Chromium/
            // Electron sandboxed renderers & Flatpak/bwrap!).
            if !desk.blind && app_nap_on && !exempt_nap && !app_focused && !app_visible {
                let want_slack = if qos.cpu_weight == Some(CPU_WEIGHT_NAPPED) || (browser_electron && lvl == Level::Critical) {
                    Some(TIMERSLACK_NAPPED_NS)
                } else if browser_electron
                    && lvl == Level::Elevated
                    && idle.as_secs() >= (p.idle_elevated_s / 3).min(20)
                {
                    Some(TIMERSLACK_ELEVATED_NS)
                } else {
                    None
                };
                if let Some(ns) = want_slack {
                    for &pid in &pids {
                        if let Ok(p32) = u32::try_from(pid) {
                            slack_targets.insert(p32, ns);
                        }
                    }
                }
            }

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
            let pol = if fc_guard {
                if rule == Some("pin") || (app_visible && !app_focused && rule != Some("eager")) {
                    Policy { squeeze: false, reclaim: None }
                } else {
                    Policy { squeeze: false, reclaim: calm_filecache_reclaim(class, app_focused, &p) }
                }
            } else {
                let ctx = PolicyCtx {
                    class,
                    level: lvl,
                    app_focused,
                    app_visible,
                    browser_electron,
                    rule,
                    inactive_anon: stat.inactive_anon,
                };
                policy_v2(&ctx, &p)
            };
            // Blind: only releases are safe.
            if let (Some(r), false) = (pol.reclaim, desk.blind) {
                if idle.as_secs() >= r.min_idle_s {
                    cands.push(Cand {
                        rel: rel.clone(),
                        name: lbl.clone(),
                        cur,
                        psi,
                        idle,
                        rank: desk.mru_rank(&pids, &comms),
                        stat,
                        focused_browser: app_focused && browser_electron,
                        eager: rule == Some("eager"),
                        pol: r,
                    });
                }
            }
            let squeeze = !desk.blind && pol.squeeze;
            if !squeeze && !ours {
                continue;
            }
            // Leaving an eligible class (e.g. the user focused or pinned it):
            // free it at once, the user is waiting on it. Helpers are never
            // squeezed (a throttled renderer livelocks the browser).
            let action = if ours
                && (rule == Some("pin")
                    || matches!(class, Class::Foreground | Class::Interactive | Class::Helper | Class::Protected))
            {
                HighAction::Release
            } else {
                let peak = self.peak(&rel, cur, now);
                next_high_v2(cur, high, lvl, squeeze, psi, peak, &stat, &p)
            };
            match action {
                HighAction::Keep => {
                    if let Some(h) = high {
                        limited.push((unit_of(&rel), lbl, cur, h));
                    }
                }
                HighAction::Set(v) => {
                    // The kernel stores memory.high in whole pages; a value
                    // aligned to 64 KiB reads back exactly on 4K/16K/64K
                    // pages, which is how ownership is recognised.
                    let v = v & !(64 * 1024 - 1);
                    // Record ownership BEFORE the write and refuse to apply
                    // the limit unless rollback state actually persisted.
                    let prev = self.saved.get(&rel).cloned();
                    let orig = prev
                        .as_ref()
                        .map(|(o, _)| o.clone())
                        .unwrap_or_else(|| "max".to_string());
                    self.saved.insert(rel.clone(), (orig, v));
                    if !self.persist() {
                        if let Some(p) = prev {
                            self.saved.insert(rel.clone(), p);
                        } else {
                            self.saved.remove(&rel);
                        }
                        if let Some(h) = high.filter(|_| ours) {
                            limited.push((unit_of(&rel), lbl, cur, h));
                        }
                        continue;
                    }
                    if !ours {
                        eprintln!(
                            "governor: limiting {} ({}, {} MB) at {} MB [{}]",
                            lbl,
                            unit_of(&rel),
                            cur / MIB,
                            v / MIB,
                            lvl.as_str()
                        );
                        push_event(&mut self.events, "throttle", &lbl, v / MIB, lvl.as_str());
                    }
                    if write_high(&rel, &v.to_string()) {
                        limited.push((unit_of(&rel), lbl, cur, v));
                    } else {
                        if let Some(p) = prev {
                            self.saved.insert(rel.clone(), p);
                        } else {
                            self.saved.remove(&rel);
                        }
                        let _ = self.persist();
                        if let Some(h) = high.filter(|_| ours) {
                            limited.push((unit_of(&rel), lbl, cur, h));
                        }
                    }
                }
                HighAction::Release => {
                    let orig = self
                        .saved
                        .get(&rel)
                        .map(|(o, _)| o.clone())
                        .unwrap_or_else(|| "max".into());
                    if write_high(&rel, &orig) {
                        self.saved.remove(&rel);
                        let _ = self.persist();
                        eprintln!("governor: released {} ({})", lbl, unit_of(&rel));
                    } else if let Some(h) = high {
                        limited.push((unit_of(&rel), lbl, cur, h));
                    }
                }
            }
        }
        // CPU QoS: each weight goes where its group meets the other apps.
        let app_slice = format!("{}/app.slice", user_root());
        let plan = if scx_on { BTreeMap::new() } else { plan_cpu_weights(&targets, &app_slice) };
        let applied = self.apply_qos_plan(&plan, &idle_targets, &app_slice);
        // Rootless UserNS timerslack_ns coalescing on hidden Browser/Electron renderers.
        self.apply_timerslack(&slack_targets);
        // Heterogeneous P+E CPUs: keep session.slice threads (compositor + shell)
        // above E-core capacity via sched_setattr(2) when permitted by pref and
        // topology (auto-skipped on <= 2 P-core SoCs such as MacBook Neo / A18 Pro).
        self.apply_session_task_uclamp(session_uclamp_target(&session_boost_mode, topo));
        // (unit, label, weight, uclamp) of the leaves a demotion covers.
        let mut napped: Vec<(String, String, u64, Option<u32>)> = Vec::new();
        for (rel, pids) in &demoted {
            let Some(w) = targets.get(rel).and_then(|t| t.cpu_weight) else {
                continue;
            };
            let covering = applied
                .iter()
                .find(|(node, (aw, _))| *aw == w && (rel == *node || rel.starts_with(&format!("{node}/"))));
            if let Some((_, (_, uclamp))) = covering {
                napped.push((unit_of(rel), label(rel, pids), w, *uclamp));
            }
        }

        // Cgroups that vanished (scope ended) take their settings with them.
        self.saved.retain(|k, _| live.contains(k));
        self.saved_cpu.retain(|k, _| still_there(k));
        self.saved_cpu_idle.retain(|k, _| still_there(k));
        self.saved_uclamp.retain(|k, _| still_there(k));
        self.saved_uclamp_min.retain(|k, _| still_there(k));
        self.saved_ctrl.retain(|k| still_there(k));
        self.last_focus.retain(|k, _| live.contains(k));
        self.idle_reclaimed.retain(|k, _| live.contains(k));
        self.recent_peak.retain(|k, _| live.contains(k));
        self.scope_loop.retain(|k, _| live.contains(k));

        // Proactive reclaim: batch/helper first, then MRU-oldest / longest-idle /
        // biggest cold `inactive_anon`.
        cands.sort_by_key(|c| {
            (
                c.pol.prio,
                std::cmp::Reverse(c.idle.as_secs() / 60),
                std::cmp::Reverse(c.rank),
                std::cmp::Reverse(c.stat.inactive_anon.max(c.cur / 4)),
            )
        });
        for c in cands {
            if budget == 0 {
                break;
            }
            let in_backoff = self.scope_loop.get(&c.rel).is_some_and(|s| s.in_backoff(now));
            let in_incomp = self.scope_loop.get(&c.rel).is_some_and(|s| s.in_incomp_cooldown(now));
            if in_backoff || (in_incomp && lvl != Level::Critical) {
                continue;
            }
            // Calm/Elevated proactive reclaim only targets fast zram headroom
            // (never spilling to disk swapfile); Critical still allows full swap
            // so the emergency safety net can prevent OOM lockups.
            let avail_swp = if lvl == Level::Critical { free_swp } else { proactive_swp };
            let can_anon = crate::reclaim_possible(c.pol.swappiness, avail_swp);
            if !can_anon {
                // Zram-full fallback: instead of silently doing nothing while zram is full,
                // reclaim cold inactive_file via `swappiness=0` (0 bytes to disk swap!).
                if lvl != Level::Calm && !c.focused_browser && c.stat.inactive_file >= 64 * MIB {
                    let fchunk = (c.stat.inactive_file / 2)
                        .min(RECLAIM_CHUNK_ELEVATED)
                        .min(budget);
                    if fchunk >= 8 * MIB {
                        let r = cg_reclaim_file_only(&c.rel, fchunk);
                        if r.freed >= MIB {
                            push_event(&mut self.events, "filecache", &c.name, r.freed / MIB, "zram full");
                        }
                        budget = budget.saturating_sub(fchunk);
                    }
                }
                continue;
            }
            let done = self.idle_reclaimed.get(&c.rel).copied().unwrap_or(0);
            let cap_base = if c.eager {
                p.idle_cap(c.cur, lvl).saturating_mul(3) / 2
            } else {
                p.idle_cap(c.cur, lvl)
            };
            let left = if c.pol.per_idle_cap {
                cap_base.saturating_sub(done).min(budget)
            } else {
                budget
            };
            let base_chunk = reclaim_chunk(c.cur, c.psi, left, lvl, c.pol.gentle, &p);
            let chunk = self
                .scope_loop
                .get(&c.rel)
                .map(|ls| ls.bound_chunk(base_chunk, &c.stat, lvl, c.focused_browser, left))
                .unwrap_or(base_chunk);
            if chunk == 0 {
                continue;
            }
            let z_before = zram_mm_bytes();
            let res = cg_reclaim(&c.rel, chunk, c.pol.swappiness);
            let z_after = zram_mm_bytes();
            let after_stat = read_scope_stat(&c.rel);
            self.scope_loop.entry(c.rel.clone()).or_default().on_reclaim_result(
                &c.stat,
                &after_stat,
                z_before,
                z_after,
                res.swapped,
                now,
            );
            // EAGAIN (could not reclaim it all) is normal; count what really
            // went to swap/zram, not dropped file cache.
            self.reclaimed_total += res.swapped;
            if res.swapped >= 4 * MIB {
                let reason = if c.focused_browser {
                    "cold tabs".to_string()
                } else if c.idle.as_secs() >= 60 {
                    format!("idle {}m", c.idle.as_secs() / 60)
                } else {
                    lvl.as_str().to_string()
                };
                push_event(&mut self.events, "compress", &c.name, res.swapped / MIB, &reason);
            }
            if c.pol.per_idle_cap {
                *self.idle_reclaimed.entry(c.rel.clone()).or_insert(0) += chunk;
            }
            budget = budget.saturating_sub(chunk);
        }

        // Compute optional 1-verb Smart Nudge (`zram_full` or `runway`).
        let hog_name = biggest_hog.map(|(_, n)| n).unwrap_or_default();
        let disk_swp = disk_swap_used_mb();
        let comp = comp_stats();
        let zram_full = comp.as_ref().is_some_and(|c| c.kind == "zram" && c.cap_mb > 0 && c.free_mb <= 64);
        self.nudge = if zram_full && (disk_swp >= 256 || lvl != Level::Calm) {
            json!({
                "kind": "zram_full",
                "mb": disk_swp,
                "app": crate::cap_str(&hog_name)
            })
        } else if let Some(tte) = self.holt.tte_critical_s(&p).filter(|&t| t < 15.0 && self.holt.trend_mb_s < -64.0) {
            json!({
                "kind": "runway",
                "secs": tte.round().max(1.0) as u64,
                "app": crate::cap_str(&hog_name)
            })
        } else {
            Value::Null
        };

        self.write_status(&limited, &napped, true);
    }

    /// Apply a CPU plan (node -> target): restore what is no longer
    /// targeted, switch the cpu controller on where a node inside
    /// `app_slice` cannot be weighted yet, write the weights, clamps, and `cpu.idle`.
    /// Returns node -> (weight, uclamp) actually in force.
    fn apply_qos_plan(
        &mut self,
        plan: &BTreeMap<String, QosTarget>,
        idle_targets: &BTreeSet<String>,
        app_slice: &str,
    ) -> BTreeMap<String, (u64, Option<u32>)> {
        let stale: Vec<String> = self.saved_cpu.keys().filter(|k| !plan.contains_key(*k)).cloned().collect();
        for rel in stale {
            self.apply_cpu_weight(&rel, None);
        }
        let stale_idle: Vec<String> = self
            .saved_cpu_idle
            .keys()
            .filter(|k| !idle_targets.contains(*k))
            .cloned()
            .collect();
        for rel in stale_idle {
            self.apply_cpu_idle(&rel, false);
        }
        let stale: Vec<String> = self
            .saved_uclamp
            .keys()
            .filter(|k| plan.get(*k).and_then(|t| t.uclamp_max_pct).is_none())
            .cloned()
            .collect();
        for rel in stale {
            self.apply_uclamp_max(&rel, None);
        }
        let prefix = format!("{app_slice}/");
        let mut applied = BTreeMap::new();
        for (node, t) in plan {
            let Some(w) = t.cpu_weight else {
                continue;
            };
            let parent = parent_of(node);
            if read_cpu_weight(node).is_none() && (parent == app_slice || parent.starts_with(&prefix)) {
                self.enable_cpu_controller(parent);
            }
            let Some(weight) = self.apply_cpu_weight(node, Some(w)) else {
                continue;
            };
            let uclamp = self.apply_uclamp_max(node, t.uclamp_max_pct);
            applied.insert(node.clone(), (weight, uclamp));
        }
        for node in idle_targets {
            let parent = parent_of(node);
            if read_cpu_idle(node).is_none() && (parent == app_slice || parent.starts_with(&prefix)) {
                self.enable_cpu_controller(parent);
            }
            let _ = self.apply_cpu_idle(node, true);
        }
        if plan.is_empty()
            && idle_targets.is_empty()
            && self.saved_cpu.is_empty()
            && self.saved_cpu_idle.is_empty()
            && self.saved_uclamp.is_empty()
        {
            self.qos_idle_ticks = self.qos_idle_ticks.saturating_add(1);
            if self.qos_idle_ticks >= QOS_IDLE_TICKS && !self.saved_ctrl.is_empty() {
                let mut rem = BTreeSet::new();
                for rel in std::mem::take(&mut self.saved_ctrl) {
                    if !has_controller(&rel, "cgroup.subtree_control", "cpu")
                        || !children_cpu_default(&rel)
                    {
                        continue;
                    }
                    if cg_write(&rel, "cgroup.subtree_control", "-cpu") {
                        eprintln!("governor: cpu controller off again in {}", unit_of(&rel));
                    } else {
                        rem.insert(rel);
                    }
                }
                self.saved_ctrl = rem;
                let _ = self.persist();
            }
        } else {
            self.qos_idle_ticks = 0;
        }
        applied
    }

    fn apply_cpu_idle(&mut self, rel: &str, want_idle: bool) -> bool {
        let Some(live) = read_cpu_idle(rel) else {
            if self.saved_cpu_idle.remove(rel).is_some() {
                let _ = self.persist();
            }
            return false;
        };
        let ours = match self.saved_cpu_idle.get(rel) {
            Some((_, w)) => live == *w,
            None => false,
        };
        if !ours && self.saved_cpu_idle.remove(rel).is_some() {
            let _ = self.persist();
        }
        if !want_idle {
            if ours {
                if let Some((orig, _)) = self.saved_cpu_idle.get(rel).cloned() {
                    if write_cpu_idle(rel, &orig) {
                        self.saved_cpu_idle.remove(rel);
                        let _ = self.persist();
                        return true;
                    }
                }
            }
            return false;
        }
        if ours && live == 1 {
            return true;
        }
        if !ours && live != 0 {
            return false;
        }
        let prev = self.saved_cpu_idle.get(rel).cloned();
        let orig = prev.as_ref().map(|(o, _)| o.clone()).unwrap_or_else(|| live.to_string());
        self.saved_cpu_idle.insert(rel.to_string(), (orig, 1));
        if !self.persist() {
            if let Some(p) = prev {
                self.saved_cpu_idle.insert(rel.to_string(), p);
            } else {
                self.saved_cpu_idle.remove(rel);
            }
            return false;
        }
        if write_cpu_idle(rel, "1") {
            true
        } else {
            if let Some(p) = prev {
                self.saved_cpu_idle.insert(rel.to_string(), p);
            } else {
                self.saved_cpu_idle.remove(rel);
            }
            let _ = self.persist();
            false
        }
    }

    /// Rootless UserNS `timerslack_ns` coalescing for background Electron/Chromium
    /// renderers and napped scopes. Records exact `"pid:tid:start"` ownership BEFORE
    /// writing, caches `EPERM` failures so non-userns threads are probed once.
    fn apply_timerslack(&mut self, targets: &BTreeMap<u32, u64>) {
        // 1. Restore any previously owned TID whose pid is no longer targeted.
        let mut stale: OwnedSlack = BTreeMap::new();
        for (k, &v) in &self.saved_timerslack_tids {
            if let Some((pid, _, _)) = parse_tid_key(k) {
                if !targets.contains_key(&pid) {
                    stale.insert(k.clone(), v);
                }
            } else {
                stale.insert(k.clone(), v);
            }
        }
        if !stale.is_empty() {
            let (_, rem) = release_timerslack_tids(&stale);
            for k in stale.keys() {
                if !rem.contains_key(k) {
                    self.saved_timerslack_tids.remove(k);
                }
            }
            let _ = self.persist();
        }
        if targets.is_empty() {
            self.timerslack_failed.clear();
            return;
        }
        // Prune dead failed entries lazily when cache grows.
        if self.timerslack_failed.len() > 2048 {
            self.timerslack_failed
                .retain(|k| parse_tid_key(k).is_some_and(|(p, t, s)| thread_start_time(p, t) == Some(s)));
        }
        let mut pending: Vec<(String, u32, u32, u64, u64, Option<(u64, u64)>)> = Vec::new();
        for (&pid, &want_ns) in targets {
            if self.saved_timerslack_tids.len() + pending.len() >= 512 {
                break;
            }
            let Ok(rd) = fs::read_dir(format!("/proc/{pid}/task")) else {
                continue;
            };
            let mut per_pid = 0usize;
            for ent in rd.flatten() {
                if per_pid >= 32 || self.saved_timerslack_tids.len() + pending.len() >= 512 {
                    break;
                }
                let Some(tid) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                let Some(start) = thread_start_time(pid, tid) else {
                    continue;
                };
                per_pid += 1;
                let key = format!("{pid}:{tid}:{start}");
                if self.timerslack_failed.contains(&key) {
                    continue;
                }
                let Some(cur) = read_timerslack_ns(pid, tid) else {
                    self.timerslack_failed.insert(key);
                    continue;
                };
                let prev = self.saved_timerslack_tids.get(&key).copied();
                let ours = prev.is_some_and(|(_, w)| cur == w);
                if !ours && prev.is_some() {
                    self.saved_timerslack_tids.remove(&key);
                }
                if (ours && cur == want_ns) || (!ours && cur >= want_ns) {
                    continue;
                }
                let rollback = if ours { prev } else { None };
                let orig = rollback.map(|(o, _)| o).unwrap_or(cur);
                pending.push((key, pid, tid, orig, want_ns, rollback));
            }
        }
        if pending.is_empty() {
            return;
        }
        for (key, _, _, orig, want_ns, _) in &pending {
            self.saved_timerslack_tids.insert(key.clone(), (*orig, *want_ns));
        }
        if !self.persist() {
            for (key, _, _, _, _, prev) in pending {
                if let Some(p) = prev {
                    self.saved_timerslack_tids.insert(key, p);
                } else {
                    self.saved_timerslack_tids.remove(&key);
                }
            }
            return;
        }
        let mut any_failed = false;
        for (key, pid, tid, _, want_ns, prev) in pending {
            if !write_timerslack_ns(pid, tid, want_ns) {
                any_failed = true;
                self.timerslack_failed.insert(key.clone());
                if let Some(p) = prev {
                    self.saved_timerslack_tids.insert(key, p);
                } else {
                    self.saved_timerslack_tids.remove(&key);
                }
            }
        }
        if any_failed {
            let _ = self.persist();
        }
    }

    /// Make `rel`'s children weightable: switch the cpu controller on in its
    /// subtree when the slice has it available but nothing asked for it
    /// (Omarchy's app-graphical.slice, where launcher apps live). Recorded
    /// before the write, so it is switched back off on release.
    fn enable_cpu_controller(&mut self, rel: &str) -> bool {
        if !crate::cg_path_ok(rel) || self.ctrl_failed.contains(rel) {
            return false;
        }
        if has_controller(rel, "cgroup.subtree_control", "cpu") {
            return true;
        }
        if !has_controller(rel, "cgroup.controllers", "cpu") {
            return false;
        }
        self.saved_ctrl.insert(rel.to_string());
        if !self.persist() {
            self.saved_ctrl.remove(rel);
            return false;
        }
        if cg_write(rel, "cgroup.subtree_control", "+cpu") {
            eprintln!("governor: cpu controller on in {} (its apps can now be weighted)", unit_of(rel));
            true
        } else {
            self.saved_ctrl.remove(rel);
            self.ctrl_failed.insert(rel.to_string());
            let _ = self.persist();
            false
        }
    }

    fn apply_cpu_weight(&mut self, rel: &str, target: Option<u64>) -> Option<u64> {
        let Some(live) = read_cpu_weight(rel) else {
            // No cpu controller here (any more): nothing of ours is left.
            if self.saved_cpu.remove(rel).is_some() {
                let _ = self.persist();
            }
            return None;
        };
        let ours = match self.saved_cpu.get(rel) {
            Some((_, w)) => live == *w,
            None => false,
        };
        if !ours && self.saved_cpu.remove(rel).is_some() {
            let _ = self.persist();
        }
        match target {
            None => {
                if ours {
                    if let Some((orig, _)) = self.saved_cpu.get(rel).cloned() {
                        if write_cpu_weight(rel, &orig) {
                            self.saved_cpu.remove(rel);
                            let _ = self.persist();
                        }
                    }
                }
                None
            }
            Some(w) => {
                if ours && live == w {
                    return Some(w);
                }
                // Respect user/systemd non-default weight we did not set.
                if !ours && live != 100 {
                    return None;
                }
                let prev = self.saved_cpu.get(rel).cloned();
                let orig = prev
                    .as_ref()
                    .map(|(o, _)| o.clone())
                    .unwrap_or_else(|| live.to_string());
                self.saved_cpu.insert(rel.to_string(), (orig, w));
                if !self.persist() {
                    if let Some(p) = prev {
                        self.saved_cpu.insert(rel.to_string(), p);
                    } else {
                        self.saved_cpu.remove(rel);
                    }
                    return None;
                }
                if write_cpu_weight(rel, &w.to_string()) {
                    Some(w)
                } else {
                    if let Some(p) = prev {
                        self.saved_cpu.insert(rel.to_string(), p);
                    } else {
                        self.saved_cpu.remove(rel);
                    }
                    let _ = self.persist();
                    None
                }
            }
        }
    }

    fn apply_uclamp_max(&mut self, rel: &str, target: Option<u32>) -> Option<u32> {
        let Some(live) = read_uclamp_max(rel) else {
            if self.saved_uclamp.remove(rel).is_some() {
                let _ = self.persist();
            }
            return None;
        };
        let ours = match self.saved_uclamp.get(rel) {
            Some((_, w)) => uclamp_eq(Some(&live), w),
            None => false,
        };
        if !ours && self.saved_uclamp.remove(rel).is_some() {
            let _ = self.persist();
        }
        match target {
            None => {
                if ours {
                    if let Some((orig, _)) = self.saved_uclamp.get(rel).cloned() {
                        if write_uclamp_max(rel, &orig) {
                            self.saved_uclamp.remove(rel);
                            let _ = self.persist();
                        }
                    }
                }
                None
            }
            Some(pct) => {
                let want = format!("{pct}.00");
                if ours && uclamp_eq(Some(&live), &want) {
                    return Some(pct);
                }
                // Respect user-set uclamp.max we did not write.
                if !ours && live != "max" {
                    return None;
                }
                let prev = self.saved_uclamp.get(rel).cloned();
                let orig = prev
                    .as_ref()
                    .map(|(o, _)| o.clone())
                    .unwrap_or(live);
                self.saved_uclamp.insert(rel.to_string(), (orig.clone(), want.clone()));
                if !self.persist() {
                    if let Some(p) = prev {
                        self.saved_uclamp.insert(rel.to_string(), p);
                    } else {
                        self.saved_uclamp.remove(rel);
                    }
                    return None;
                }
                if write_uclamp_max(rel, &want) {
                    // Record the kernel's quantized read-back value for exact ownership.
                    if let Some(actual) = read_uclamp_max(rel).filter(|s| valid_uclamp_val(s)) {
                        self.saved_uclamp.insert(rel.to_string(), (orig.clone(), actual.clone()));
                        if !self.persist() && !uclamp_eq(Some(&actual), &want) {
                            if write_uclamp_max(rel, &orig) {
                                if let Some(p) = prev {
                                    self.saved_uclamp.insert(rel.to_string(), p);
                                } else {
                                    self.saved_uclamp.remove(rel);
                                }
                                let _ = self.persist();
                                return None;
                            }
                        }
                    }
                    Some(pct)
                } else {
                    if let Some(p) = prev {
                        self.saved_uclamp.insert(rel.to_string(), p);
                    } else {
                        self.saved_uclamp.remove(rel);
                    }
                    let _ = self.persist();
                    None
                }
            }
        }
    }

    fn apply_session_task_uclamp(&mut self, target: Option<u32>) {
        match target {
            None => {
                self.session_tid_failed.clear();
                if !self.saved_session_tids.is_empty() {
                    let (_, rem) = release_session_task_uclamp(&self.saved_session_tids);
                    self.saved_session_tids = rem;
                    let _ = self.persist();
                }
            }
            Some(want) => {
                let threads = session_slice_threads();
                let mut live_keys = BTreeSet::new();
                let mut stale_changed = false;
                for (pid, tid, start) in &threads {
                    live_keys.insert(format!("{pid}:{tid}:{start}"));
                }
                self.session_tid_failed.retain(|k| live_keys.contains(k));
                let before_len = self.saved_session_tids.len();
                self.saved_session_tids.retain(|k, _| {
                    if live_keys.contains(k) {
                        return true;
                    }
                    // Keep only if the exact thread identity still exists outside session.slice.
                    parse_tid_key(k).is_some_and(|(p, t, s)| thread_start_time(p, t) == Some(s))
                });
                if self.saved_session_tids.len() != before_len {
                    stale_changed = true;
                }
                let mut pending: Vec<(String, u32, u32, Option<(u32, u32)>)> = Vec::new();
                for (pid, tid, start) in threads {
                    let key = format!("{pid}:{tid}:{start}");
                    if self.session_tid_failed.contains(&key) {
                        continue;
                    }
                    let Some(cur) = crate::sys::get_task_uclamp_min(tid) else {
                        continue;
                    };
                    let prev = self.saved_session_tids.get(&key).copied();
                    let ours = prev.is_some_and(|(_, w)| cur == w);
                    if !ours && prev.is_some() {
                        // Modified externally since we wrote it: drop ownership and leave alone.
                        self.saved_session_tids.remove(&key);
                        stale_changed = true;
                    }
                    if ours && cur == want {
                        continue;
                    }
                    // Respect any pre-existing non-zero scheduler clamp we did not write.
                    if !ours && cur != 0 {
                        continue;
                    }
                    let rollback = if ours { prev } else { None };
                    let orig = rollback.map(|(o, _)| o).unwrap_or(cur);
                    pending.push((key, tid, orig, rollback));
                }
                if pending.is_empty() {
                    if stale_changed {
                        let _ = self.persist();
                    }
                    return;
                }
                // Record ownership BEFORE applying sched_setattr; refuse writes if persist fails.
                for (key, _, orig, _) in &pending {
                    self.saved_session_tids.insert(key.clone(), (*orig, want));
                }
                if !self.persist() {
                    for (key, _, _, prev) in pending {
                        if let Some(p) = prev {
                            self.saved_session_tids.insert(key, p);
                        } else {
                            self.saved_session_tids.remove(&key);
                        }
                    }
                    return;
                }
                let mut any_failed = false;
                for (key, tid, _, prev) in pending {
                    if !crate::sys::set_task_uclamp_min(tid, want) {
                        any_failed = true;
                        self.session_tid_failed.insert(key.clone());
                        if let Some(p) = prev {
                            self.saved_session_tids.insert(key, p);
                        } else {
                            self.saved_session_tids.remove(&key);
                        }
                    }
                }
                if any_failed {
                    let _ = self.persist();
                }
            }
        }
    }

    /// Ownership only (status untouched): called right before each write.
    fn persist(&self) -> bool {
        let mut v = read_state();
        v["saved"] = saved_json(&self.saved);
        v["saved_cpu"] = saved_json(&self.saved_cpu);
        v["saved_cpu_idle"] = saved_json(&self.saved_cpu_idle);
        v["saved_uclamp"] = saved_str_json(&self.saved_uclamp);
        v["saved_uclamp_min"] = saved_str_json(&self.saved_uclamp_min);
        v["saved_session_uclamp_tids"] = saved_tids_json(&self.saved_session_tids);
        v["saved_timerslack_tids"] = saved_slack_json(&self.saved_timerslack_tids);
        v["saved_ctrl"] = ctrl_json(&self.saved_ctrl);
        write_state(&v)
    }

    fn write_status(
        &self,
        limited: &[(String, String, u64, u64)],
        napped: &[(String, String, u64, Option<u32>)],
        enabled: bool,
    ) {
        let saved = saved_json(&self.saved);
        let lim: Vec<Value> = limited
            .iter()
            .map(|(u, n, c, h)| {
                json!({"unit": crate::cap_str(u), "name": crate::cap_str(n), "cur_mb": c / MIB, "high_mb": h / MIB})
            })
            .collect();
        let nap: Vec<Value> = napped
            .iter()
            .take(64)
            .map(|(u, n, w, uc)| {
                json!({
                    "unit": crate::cap_str(u),
                    "name": crate::cap_str(n),
                    "weight": *w,
                    "uclamp": uc.map(|p| Value::from(p as u64)).unwrap_or(Value::Null)
                })
            })
            .collect();
        let evs: Vec<Value> = self.events.iter().map(GovEvent::to_json).collect();
        let (stall_some_ms, stall_full_ms) = self.holt.stall_ms_5m();
        let prev = read_state();
        let mut v = json!({
            "level": self.level.as_str(),
            "enabled": enabled,
            "saved": saved,
            "saved_cpu": saved_json(&self.saved_cpu),
            "saved_cpu_idle": saved_json(&self.saved_cpu_idle),
            "saved_uclamp": saved_str_json(&self.saved_uclamp),
            "saved_uclamp_min": saved_str_json(&self.saved_uclamp_min),
            "saved_session_uclamp_tids": saved_tids_json(&self.saved_session_tids),
            "saved_timerslack_tids": saved_slack_json(&self.saved_timerslack_tids),
            "saved_ctrl": ctrl_json(&self.saved_ctrl),
            "limited": lim,
            "napped": nap,
            "events": evs,
            "stall_ms_5m": json!({"some": stall_some_ms, "full": stall_full_ms}),
            "nudge": self.nudge.clone(),
            "timerslack_count": self.saved_timerslack_tids.len() as u64,
            "cpu_idle_count": self.saved_cpu_idle.len() as u64,
            "sched_ext": sched_ext_active(),
            "filecache_guard": self.fc_guard,
            "refault_mb_s": (self.refault_rate * 10.0).round() / 10.0,
            "cpu_busy": self.cpu_busy,
            "reclaimed_mb": self.reclaimed_total / MIB,
        });
        if let Some(low) = prev.get("saved_low").filter(|m| m.as_object().is_some_and(|o| !o.is_empty())) {
            v["saved_low"] = low.clone();
        }
        let _ = write_state(&v);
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
    let rules = mem_rules();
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
        if leaf_rule(&comms, &rules) == Some("pin") {
            continue;
        }
        let (class, _, _) = desk.facts(&rel, &pids, &comms);
        let cur = read_u64(&rel, "memory.current");
        if cur >= p.min_leaf_bytes() && sweep_eligible(class, aggressive) {
            cands.push((rel, cur));
        }
    }
    cands.sort_by_key(|c| std::cmp::Reverse(c.1));
    let (requested, total, touched) = sweep_passes(&mut cands, p.sweep_budget_bytes(), p.min_leaf_bytes(), deadline, |rel, chunk| {
        cg_reclaim(rel, chunk, SWAPPINESS_CRITICAL).freed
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
    let free_swp = swap_free_mb();
    let p = MemProfile::current().tuned(&mode, swp, free_swp);
    // What the watch daemon last saw (rates need two readings over time).
    let st = read_state();
    println!("mode: {mode}  {}", p.summary());
    println!(
        "anonymous-only reclaim: {}  swap free: {} MB  file cache: {} MB",
        if crate::swappiness_max_supported() {
            "swappiness=max (or untested)"
        } else if crate::swappiness_supported() {
            "swappiness=200 (this kernel has no `max`)"
        } else {
            "unsupported by this kernel"
        },
        free_swp,
        file_cache_mb(),
    );
    match refault_thresholds(&mode) {
        Some((on, off)) => println!(
            "refault guard: {} ({:.1} MiB/s of file cache read back; on >= {on}, off < {off}; needs vm.swappiness <= 10 and >= 1024 MB of free swap)",
            if st["filecache_guard"].as_bool().unwrap_or(false) { "active" } else { "idle" },
            st["refault_mb_s"].as_f64().unwrap_or(0.0),
        ),
        None => println!("refault guard: never runs in this profile"),
    }
    println!(
        "cpu qos: {} without memory pressure (cpu pressure now {:.0}%)  efficiency-core uclamp: {}",
        if st["cpu_busy"].as_bool().unwrap_or(false) { "on" } else { "off" },
        cpu_psi_some(),
        ecore_uclamp_pct().map(|v| format!("{v}%")).unwrap_or_else(|| "homogeneous CPUs".into()),
    );
    let root = format!("{}/", user_root());
    let short = |k: &str| k.strip_prefix(&root).unwrap_or(k).to_string();
    for (k, v) in load_saved_u64(&st, "saved_cpu", "100") {
        println!("  cpu.weight {} (was {}) on {}", v.1, v.0, short(&k));
    }
    for k in load_saved_ctrl(&st) {
        println!("  cpu controller switched on in {}", short(&k));
    }
    let desk = desktop();
    println!(
        "windowed comms: {:?}  focused: {:?} {:?}{}",
        desk.windowed_comms,
        desk.focus,
        desk.focus_comm,
        if desk.blind { "  [BLIND: no compositor answer]" } else { "" }
    );
    let ecore = ecore_uclamp_pct();
    let mut targets: BTreeMap<String, QosTarget> = BTreeMap::new();
    for rel in leaves() {
        let pids = procs(&rel);
        if pids.is_empty() {
            continue;
        }
        let cur = read_u64(&rel, "memory.current");
        let comms: Vec<String> = pids.iter().map(|p| comm(*p)).collect();
        let (class, focus_pid, app_focused) = desk.facts(&rel, &pids, &comms);
        if !desk.blind && !frozen(&rel) {
            let facts = QosFacts {
                app_focused,
                app_visible: desk.app_visible(&pids, &comms),
                exempt_from_nap: comms.iter().any(|c| EXCLUDE_COMMS.contains(&c.as_str())),
                idle_s: u64::MAX,
            };
            targets.insert(rel.clone(), qos_policy(class, Level::Elevated, true, facts, &p, &mode, ecore));
        }
        if cur < 64 * MIB {
            continue;
        }
        let mut why = Vec::new();
        if focus_pid {
            why.push("focused pid".to_string());
        } else if app_focused {
            why.push(format!("app focused ({:?})", desk.focus_comm.as_deref().unwrap_or("")));
        }
        if pids.iter().any(|p| desk.windowed.contains(p)) {
            why.push("window pid".to_string());
        }
        if desk.app_visible(&pids, &comms) {
            why.push("on screen".to_string());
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
        let weight = read_cpu_weight(&rel).unwrap_or(100);
        let uclamp = read_uclamp_max(&rel).unwrap_or_else(|| "max".into());
        println!(
            "{:>6} MB  {:<11} high={:<10} cpu={:<4} uclamp={:<6} {}  [{}]",
            cur / MIB,
            format!("{class:?}"),
            high,
            weight,
            uclamp,
            unit_of(&rel),
            why.join(", ")
        );
    }
    // Where the CPU weights would go (nothing is written here).
    let app_slice = format!("{}/app.slice", user_root());
    let plan = plan_cpu_weights(&targets, &app_slice);
    if !plan.is_empty() {
        println!("cpu plan under memory pressure (apps with no window on screen taken as idle):");
    }
    for (node, t) in &plan {
        let parent = parent_of(node);
        let how = if read_cpu_weight(node).is_some() {
            ""
        } else if (parent == app_slice || parent.starts_with(&format!("{app_slice}/")))
            && has_controller(parent, "cgroup.controllers", "cpu")
        {
            "  [the cpu controller would be switched on in its slice]"
        } else {
            "  [no cpu controller there: skipped]"
        };
        println!(
            "  cpu.weight {}{} on {}{how}",
            t.cpu_weight.unwrap_or(100),
            t.uclamp_max_pct.map(|u| format!(" uclamp {u}%")).unwrap_or_default(),
            short(node)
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
    let nap: Vec<Value> = v["napped"]
        .as_array()
        .map(|a| {
            a.iter()
                .take(64)
                .map(|e| {
                    json!({
                        "unit": crate::cap_str(e["unit"].as_str().unwrap_or("")),
                        "name": crate::cap_str(e["name"].as_str().unwrap_or("")),
                        "weight": e["weight"].as_u64().unwrap_or(0),
                        "uclamp": e["uclamp"].as_u64().map(Value::from).unwrap_or(Value::Null)
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let level = v["level"]
        .as_str()
        .filter(|l| matches!(*l, "calm" | "elevated" | "critical"))
        .unwrap_or("calm");
    let evs: Vec<Value> = v["events"]
        .as_array()
        .map(|a| {
            a.iter()
                .take(EVENT_RING_MAX)
                .map(|e| {
                    json!({
                        "ts": e["ts"].as_u64().unwrap_or(0),
                        "kind": crate::cap_str(e["kind"].as_str().unwrap_or("")),
                        "app": crate::cap_str(e["app"].as_str().unwrap_or("")),
                        "mb": e["mb"].as_u64().unwrap_or(0),
                        "reason": crate::cap_str(e["reason"].as_str().unwrap_or(""))
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let stall_some = v.get("stall_ms_5m").and_then(|s| s["some"].as_u64()).unwrap_or(0);
    let stall_full = v.get("stall_ms_5m").and_then(|s| s["full"].as_u64()).unwrap_or(0);
    let nudge = v
        .get("nudge")
        .and_then(|n| n.as_object())
        .and_then(|o| {
            let kind = o.get("kind").and_then(Value::as_str)?;
            if !matches!(kind, "zram_full" | "runway") {
                return None;
            }
            let app = crate::cap_str(o.get("app").and_then(Value::as_str).unwrap_or(""));
            if kind == "zram_full" {
                Some(json!({"kind": kind, "mb": o.get("mb").and_then(Value::as_u64).unwrap_or(0), "app": app}))
            } else {
                Some(json!({"kind": kind, "secs": o.get("secs").and_then(Value::as_u64).unwrap_or(0), "app": app}))
            }
        })
        .unwrap_or(Value::Null);
    json!({
        "level": level,
        "enabled": v["enabled"].as_bool().unwrap_or(true),
        "limited": lim,
        "napped": nap,
        "events": evs,
        "stall_ms_5m": json!({"some": stall_some, "full": stall_full}),
        "nudge": nudge,
        "timerslack_count": v["timerslack_count"].as_u64().unwrap_or(0),
        "cpu_idle_count": v["cpu_idle_count"].as_u64().unwrap_or(0),
        "sched_ext": v["sched_ext"].as_bool().unwrap_or(false),
        "filecache_guard": v["filecache_guard"].as_bool().unwrap_or(false),
        "refault_mb_s": v["refault_mb_s"].as_f64().filter(|r| r.is_finite()).unwrap_or(0.0).clamp(0.0, 1e6),
        "cpu_busy": v["cpu_busy"].as_bool().unwrap_or(false),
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
        assert_eq!((p8.default_max_ram_pct, p8.min_leaf_mb, p8.floor_mb, p8.freeze_floor_mb), (91, 96, 128, 32));
        assert_eq!((p8.elevated_enter, p8.elevated_exit, p8.critical_enter, p8.critical_exit), (20.0, 26.0, 11.0, 15.0));
        assert_eq!((p8.idle_elevated_s, p8.idle_critical_s, p8.budget_elevated_mb, p8.budget_critical_mb), (90, 25, 128, 256));
        assert_eq!(p8.sweep_budget_mb, 1950);
        assert_eq!(MemProfile::for_total_mb(1024).sweep_budget_mb, 384);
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
        assert_eq!(MemProfile::for_total_mb(8192).default_max_ram_pct, 91);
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
        // Proactive reclaim is anonymous-only (see SWAPPINESS_ANON_ONLY).
        assert_eq!(SWAPPINESS_ELEVATED, SWAPPINESS_ANON_ONLY);
        assert_eq!(b.reclaim.map(|r| (r.swappiness, r.min_idle_s)), Some((SWAPPINESS_ANON_ONLY, 0)));
        let b = policy(Class::Batch, Level::Critical, false, &p);
        assert_eq!(b.reclaim.map(|r| r.swappiness), Some(SWAPPINESS_ANON_ONLY));
        assert!(!policy(Class::Service, Level::Elevated, false, &p).squeeze);
        assert!(policy(Class::Service, Level::Critical, false, &p).squeeze);
        assert!(policy(Class::Service, Level::Elevated, false, &p).reclaim.is_some());
        // Helpers: never squeezed; reclaimed early when unfocused...
        let h = policy(Class::Helper, Level::Elevated, false, &p);
        assert!(!h.squeeze);
        assert_eq!(h.reclaim.map(|r| (r.swappiness, r.min_idle_s)), Some((SWAPPINESS_ANON_ONLY, 30)));
        let h = policy(Class::Helper, Level::Critical, false, &p);
        assert_eq!(h.reclaim.map(|r| (r.swappiness, r.min_idle_s)), Some((200, 0)));
        // ...and while their app is in use only when critical, gently.
        assert_eq!(policy(Class::Helper, Level::Elevated, true, &p).reclaim, None);
        let h = policy(Class::Helper, Level::Critical, true, &p);
        assert!(!h.squeeze && h.reclaim.is_some_and(|r| r.gentle && r.min_idle_s == 0));
        let i = policy(Class::Interactive, Level::Elevated, false, &p);
        assert!(!i.squeeze);
        assert_eq!(i.reclaim.map(|r| (r.swappiness, r.min_idle_s)), Some((SWAPPINESS_ANON_ONLY, 60)));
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

    #[test]
    fn refault_guard_follows_the_refault_rate() {
        // 1000 pages of 16 KiB read back in 2 s = 7.8 MiB/s; 4 KiB pages a quarter of that.
        assert!((refault_rate_mb_s(5000, 6000, 2.0, 16384) - 7.8125).abs() < 1e-9);
        assert!((refault_rate_mb_s(5000, 6000, 2.0, 4096) - 1.953125).abs() < 1e-9);
        // A counter that went backwards, or no elapsed time, is no signal.
        assert_eq!(refault_rate_mb_s(6000, 5000, 2.0, 4096), 0.0);
        assert_eq!(refault_rate_mb_s(5000, 6000, 0.0, 4096), 0.0);
        // Smoothing: one burst does not jump straight to its value.
        assert!((refault_smooth(0.0, 10.0) - 4.0).abs() < 1e-9);
        assert!((refault_smooth(4.0, 0.0) - 2.4).abs() < 1e-9);
        assert_eq!(parse_refault_file("nr_free_pages 12\nworkingset_refault_anon 7\nworkingset_refault_file 108358180\n"), Some(108358180));
        assert_eq!(parse_refault_file("nr_free_pages 12\n"), None);

        // vm.swappiness=1 and 4 GiB of free zram: on at 4 MiB/s, holds down to 1.
        assert!(!refault_guard(false, 3.9, "auto", Some(1), 4096));
        assert!(refault_guard(false, 4.0, "auto", Some(1), 4096));
        assert!(refault_guard(true, 1.0, "auto", Some(1), 4096));
        assert!(!refault_guard(true, 0.9, "auto", Some(1), 4096));
        // Proactive reacts earlier.
        assert!(refault_guard(false, 2.0, "proactive", Some(1), 4096));
        assert!(!refault_guard(false, 2.0, "auto", Some(1), 4096));
        // Conservative and off never run it; nor does a kernel already
        // balancing by itself (swappiness 100), an unreadable swappiness,
        // or less than 1 GiB of swap to compress into.
        assert!(!refault_guard(false, 50.0, "conservative", Some(1), 4096));
        assert!(!refault_guard(false, 50.0, "off", Some(1), 4096));
        assert!(!refault_guard(false, 50.0, "auto", Some(100), 4096));
        assert!(!refault_guard(true, 50.0, "auto", None, 4096));
        assert!(!refault_guard(true, 50.0, "auto", Some(1), 512));

        let p = p16();
        assert!(calm_filecache_reclaim(Class::Foreground, true, &p).is_none());
        assert!(calm_filecache_reclaim(Class::Protected, false, &p).is_none());
        assert!(calm_filecache_reclaim(Class::Helper, true, &p).is_none());
        let b = calm_filecache_reclaim(Class::Batch, false, &p).unwrap();
        assert!(b.gentle && b.per_idle_cap && b.swappiness == SWAPPINESS_ANON_ONLY);
    }

    #[test]
    fn ecore_uclamp_detects_hybrid_topologies_only() {
        // Homogeneous 24-core machine: no uclamp cap.
        assert_eq!(ecore_uclamp_from_caps(&[1024; 24]), None);
        // Apple M2 Pro (4 E-cores @ ~480 + 8 P-cores @ 1024): ~46% cap.
        assert_eq!(ecore_uclamp_from_caps(&[480, 480, 480, 480, 1024, 1024, 1024, 1024]), Some(46));
        // Clamped within [25, 65].
        assert_eq!(ecore_uclamp_from_caps(&[100, 1024]), Some(25));
        assert_eq!(ecore_uclamp_from_caps(&[900, 1024]), Some(65));
        assert_eq!(ecore_uclamp_from_caps(&[]), None);
    }

    #[test]
    fn qos_app_nap_policies() {
        let p = p16();
        let ecore = Some(46);
        let hidden = |idle_s| QosFacts { app_focused: false, app_visible: false, exempt_from_nap: false, idle_s };
        let focused = QosFacts { app_focused: true, app_visible: true, exempt_from_nap: false, idle_s: 0 };
        let boost = QosTarget { cpu_weight: Some(CPU_WEIGHT_FOREGROUND), uclamp_max_pct: None };
        let nap = QosTarget { cpu_weight: Some(CPU_WEIGHT_NAPPED), uclamp_max_pct: ecore };
        let q = |class, level, cpu_busy, f, mode| qos_policy(class, level, cpu_busy, f, &p, mode, ecore);

        // Foreground: boosted under memory pressure OR CPU contention, never clamped.
        assert_eq!(q(Class::Foreground, Level::Elevated, false, focused, "auto"), boost);
        assert_eq!(q(Class::Foreground, Level::Calm, true, focused, "auto"), boost);
        assert_eq!(q(Class::Foreground, Level::Calm, false, focused, "auto"), QosTarget::NONE);
        // Batch: full speed when nothing is contended; yields otherwise.
        assert_eq!(q(Class::Batch, Level::Calm, false, hidden(999), "auto"), QosTarget::NONE);
        let batch = |w| QosTarget { cpu_weight: Some(w), uclamp_max_pct: ecore };
        assert_eq!(q(Class::Batch, Level::Elevated, false, hidden(0), "auto"), batch(CPU_WEIGHT_BATCH_ELEVATED));
        assert_eq!(q(Class::Batch, Level::Critical, false, hidden(0), "auto"), batch(CPU_WEIGHT_BATCH_CRITICAL));
        // CPU contention alone: by weight only. The clamp would slow a build
        // down even with every other core idle.
        assert_eq!(
            q(Class::Batch, Level::Calm, true, hidden(0), "auto"),
            QosTarget { cpu_weight: Some(CPU_WEIGHT_BATCH_ELEVATED), uclamp_max_pct: None }
        );
        // Services are never demoted (an input method is a .service too).
        assert_eq!(q(Class::Service, Level::Calm, true, hidden(999), "auto"), QosTarget::NONE);
        assert_eq!(q(Class::Service, Level::Elevated, false, hidden(999), "auto"), QosTarget::NONE);
        assert_eq!(q(Class::Service, Level::Critical, true, hidden(999), "proactive"), QosTarget::NONE);
        // An app with no window on screen naps after its idle delay, under memory pressure...
        assert_eq!(q(Class::Interactive, Level::Elevated, false, hidden(30), "auto"), QosTarget::NONE);
        assert_eq!(q(Class::Interactive, Level::Elevated, false, hidden(60), "auto"), nap);
        assert_eq!(q(Class::Helper, Level::Elevated, true, hidden(60), "auto"), nap);
        assert_eq!(q(Class::Interactive, Level::Critical, false, hidden(20), "auto"), nap);
        // ...not because a build is keeping the CPUs busy (music on another workspace).
        assert_eq!(q(Class::Helper, Level::Calm, true, hidden(999), "auto"), QosTarget::NONE);
        assert_eq!(q(Class::Interactive, Level::Calm, true, hidden(999), "auto"), QosTarget::NONE);
        // Never while it has a window on screen, the focus, or is a terminal.
        let on_screen = QosFacts { app_visible: true, ..hidden(600) };
        assert_eq!(q(Class::Interactive, Level::Critical, true, on_screen, "proactive"), QosTarget::NONE);
        assert_eq!(q(Class::Interactive, Level::Elevated, false, QosFacts { idle_s: 600, ..focused }, "auto"), QosTarget::NONE);
        let terminal = QosFacts { exempt_from_nap: true, ..hidden(600) };
        assert_eq!(q(Class::Interactive, Level::Critical, true, terminal, "proactive"), QosTarget::NONE);
        // Proactive naps long-hidden apps even with nothing contended; auto does not.
        assert_eq!(q(Class::Interactive, Level::Calm, false, hidden(120), "proactive"), nap);
        assert_eq!(q(Class::Interactive, Level::Calm, false, hidden(119), "proactive"), QosTarget::NONE);
        assert_eq!(q(Class::Interactive, Level::Calm, false, hidden(120), "auto"), QosTarget::NONE);
        // Protected and off are always untouched.
        assert_eq!(q(Class::Protected, Level::Critical, true, hidden(999), "proactive"), QosTarget::NONE);
        assert_eq!(q(Class::Batch, Level::Critical, true, hidden(999), "off"), QosTarget::NONE);
        assert!(uclamp_eq(Some("46.09"), "46.00"));
        assert!(!uclamp_eq(Some("max"), "46.00"));
    }

    #[test]
    fn cpu_gate_and_window_visibility() {
        // Auto: on at 20% CPU pressure, holds down to 10%.
        assert!(!cpu_busy_next(false, 19.9, "auto"));
        assert!(cpu_busy_next(false, 20.0, "auto"));
        assert!(cpu_busy_next(true, 10.0, "auto"));
        assert!(!cpu_busy_next(true, 9.9, "auto"));
        assert!(cpu_busy_next(false, 10.0, "proactive"));
        // Conservative keeps CPU QoS tied to memory pressure; off is off.
        assert!(!cpu_busy_next(true, 99.0, "conservative"));
        assert!(!cpu_busy_next(true, 99.0, "off"));
        assert_eq!(psi_some_avg10("some avg10=37.50 avg60=1.00 avg300=0.10 total=9\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0"), Some(37.5));
        assert_eq!(psi_some_avg10(""), None);

        // Monitors showing workspace 2, and workspace 5 with special -98 open.
        let active = [(2, 0), (5, -98)];
        assert!(window_shown(2, false, &active));
        assert!(window_shown(5, false, &active));
        assert!(window_shown(-98, false, &active), "open special workspace");
        assert!(!window_shown(3, false, &active));
        assert!(!window_shown(-99, false, &active), "closed special workspace");
        assert!(window_shown(3, true, &active), "pinned windows follow the monitor");
        // No monitor has a special workspace open: id 0 must not match "none".
        assert!(!window_shown(0, false, &[(2, 0)]));
    }

    #[test]
    fn cpu_weights_go_where_the_group_meets_other_apps() {
        let app = "/u/app.slice";
        let target = |w: Option<u64>, clamp| QosTarget { cpu_weight: w, uclamp_max_pct: clamp };
        let plan = |t: &[(&str, Option<u64>)]| {
            let targets: BTreeMap<String, QosTarget> = t.iter().map(|(k, w)| (k.to_string(), target(*w, None))).collect();
            plan_cpu_weights(&targets, app)
        };
        let got = |t: &[(&str, Option<u64>)]| -> Vec<(String, u64)> {
            plan(t).into_iter().map(|(k, t)| (k, t.cpu_weight.unwrap())).collect()
        };
        let want = |v: &[(&str, u64)]| -> Vec<(String, u64)> { v.iter().map(|(k, w)| (k.to_string(), *w)).collect() };

        // A direct child of app.slice is weighted in place.
        assert_eq!(
            got(&[("/u/app.slice/chrome.scope", Some(300)), ("/u/app.slice/x.service", None)]),
            want(&[("/u/app.slice/chrome.scope", 300)])
        );
        // Agents three slices deep, all batch: one weight, on the top slice.
        assert_eq!(
            got(&[
                ("/u/app.slice/app-t3.slice/agents.slice/a1.slice/x.scope", Some(25)),
                ("/u/app.slice/app-t3.slice/agents.slice/a1.slice/y.scope", Some(25)),
                ("/u/app.slice/app-t3.slice/agents.slice/a2.slice/z.scope", Some(25)),
                ("/u/app.slice/chrome.scope", None),
            ]),
            want(&[("/u/app.slice/app-t3.slice", 25)])
        );
        // A leaf left alone under the top slice: weigh the highest uniform slice below it.
        assert_eq!(
            got(&[
                ("/u/app.slice/app-t3.slice/agents.slice/a1.slice/x.scope", Some(25)),
                ("/u/app.slice/app-t3.slice/agents.slice/a2.slice/z.scope", Some(25)),
                ("/u/app.slice/app-t3.slice/server.scope", None),
            ]),
            want(&[("/u/app.slice/app-t3.slice/agents.slice", 25)])
        );
        // Launcher apps share app-graphical.slice. The focused one is boosted
        // inside it, and the slice is boosted against the other top-level
        // apps; a napped sibling is demoted inside the slice only.
        assert_eq!(
            got(&[
                ("/u/app.slice/app-graphical.slice/editor.scope", Some(300)),
                ("/u/app.slice/app-graphical.slice/ghostty.scope", None),
                ("/u/app.slice/app-graphical.slice/idle.scope", Some(20)),
                ("/u/app.slice/chrome.scope", Some(20)),
            ]),
            want(&[
                ("/u/app.slice/app-graphical.slice", 300),
                ("/u/app.slice/app-graphical.slice/editor.scope", 300),
                ("/u/app.slice/app-graphical.slice/idle.scope", 20),
                ("/u/app.slice/chrome.scope", 20),
            ])
        );
        // A slice of napped apps only is demoted as a whole (no controller needed).
        assert_eq!(
            got(&[
                ("/u/app.slice/app-graphical.slice/a.scope", Some(20)),
                ("/u/app.slice/app-graphical.slice/b.scope", Some(20)),
                ("/u/app.slice/chrome.scope", Some(300)),
            ]),
            want(&[("/u/app.slice/app-graphical.slice", 20), ("/u/app.slice/chrome.scope", 300)])
        );
        // A sibling whose name merely starts the same is not "under" a slice.
        assert_eq!(
            got(&[("/u/app.slice/app-x.slice/a.scope", Some(20)), ("/u/app.slice/app-x.slice-b/c.scope", None)]),
            want(&[("/u/app.slice/app-x.slice", 20)])
        );
        // Outside app.slice a leaf is weighted in place; nothing targets nothing.
        assert_eq!(
            got(&[("/u/background.slice/s.slice/b.scope", Some(25))]),
            want(&[("/u/background.slice/s.slice/b.scope", 25)])
        );
        assert!(plan(&[("/u/app.slice/a.scope", None)]).is_empty());
        // The clamp travels with the weight: a slice is one target only
        // when its leaves agree on both.
        let nap = target(Some(20), Some(46));
        let mixed: BTreeMap<String, QosTarget> = [
            ("/u/app.slice/s.slice/a.scope".to_string(), nap),
            ("/u/app.slice/s.slice/b.scope".to_string(), nap),
            ("/u/app.slice/t.slice/c.scope".to_string(), nap),
            ("/u/app.slice/t.slice/d.scope".to_string(), target(Some(20), None)),
        ]
        .into_iter()
        .collect();
        let got: Vec<(String, QosTarget)> = plan_cpu_weights(&mixed, app).into_iter().collect();
        assert_eq!(
            got,
            vec![
                ("/u/app.slice/s.slice".to_string(), nap),
                ("/u/app.slice/t.slice/c.scope".to_string(), nap),
                ("/u/app.slice/t.slice/d.scope".to_string(), target(Some(20), None)),
            ]
        );
    }

    #[test]
    fn write_state_reports_failure_when_runtime_dir_unwritable() {
        use std::os::unix::fs::PermissionsExt;
        let base = crate::safefs::test_base();
        let dir = std::path::Path::new(&base).join("omarchy-task-manager");
        let rel = format!("{}/app.slice/x.scope", user_root());
        // Ensure child dir exists, then make it read-only (0o500) so write_atomic fails.
        assert!(write_state(&json!({})));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut m = Map::new();
        m.insert(rel.clone(), json!({"orig": "100", "wrote": 20}));
        let bad_payload = json!({"saved_cpu": Value::Object(m)});
        let failed = !write_state(&bad_payload);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(failed, "write_state must return false when runtime dir is unwritable");
        let mut m_cpu = Map::new();
        m_cpu.insert(rel.clone(), json!({"orig": "100", "wrote": 20}));
        let mut m_uc = Map::new();
        m_uc.insert(rel.clone(), json!({"orig": "max", "wrote": "50.00"}));
        let ok_payload = json!({
            "saved_cpu": Value::Object(m_cpu),
            "saved_uclamp": Value::Object(m_uc)
        });
        assert!(write_state(&ok_payload));
        let st = read_state();
        assert_eq!(
            load_saved_u64(&st, "saved_cpu", "100").get(&rel),
            Some(&("100".to_string(), 20))
        );
        assert_eq!(
            load_saved_str(&st, "saved_uclamp", "max").get(&rel),
            Some(&("max".to_string(), "50.00".to_string()))
        );
    }

    #[test]
    fn session_uclamp_min_tracks_hybrid_topology() {
        assert_eq!(session_uclamp_min_from_ecore(None), None);
        assert_eq!(session_uclamp_min_from_ecore(Some(51)), Some(56));
        assert_eq!(session_uclamp_min_from_ecore(Some(45)), Some(50));
        assert_eq!(session_uclamp_min_from_ecore(Some(25)), Some(35));
        assert_eq!(session_uclamp_min_from_ecore(Some(80)), Some(75));

        // MacBook Neo (A18 Pro: 4 E-cores + 2 P-cores): auto disables P-core boost
        // to avoid starving the 2 P-cores and triggering fanless throttling.
        let neo = cpu_topology_from_caps(&[400, 400, 400, 400, 1024, 1024]);
        assert_eq!(neo, Some((39, 2)));
        assert_eq!(session_uclamp_target("auto", neo), None);
        assert!(session_uclamp_target("on", neo).is_some());
        assert_eq!(session_uclamp_target("off", neo), None);

        // M2 Pro (4 E-cores + 8 P-cores) and base M-series (4P+4E): auto enables boost.
        let m2p = cpu_topology_from_caps(&[440, 440, 440, 440, 1024, 1024, 1024, 1024, 1024, 1024, 1024, 1024]);
        assert_eq!(m2p, Some((42, 8)));
        assert!(session_uclamp_target("auto", m2p).is_some());
        assert_eq!(session_uclamp_target("off", m2p), None);
        assert_eq!(parse_cpulist_count("0-7"), 8);
        assert_eq!(parse_cpulist_count("0-1,4-5"), 4);

        // 8 GB profile stays calm in auto (no +4% nudge) and reserves 25% of zram.
        let base8 = MemProfile::for_total_mb(7800);
        assert_eq!(base8.tuned("auto", Some(1), 2048), base8);
        assert_eq!(reclaim_chunk(2048 * MIB, 0.0, 512 * MIB, Level::Elevated, false, &base8), RECLAIM_CHUNK_CALM);
        assert_eq!(proactive_swap_free_mb(7800, 3800, 3800), 2850);
        assert_eq!(proactive_swap_free_mb(7800, 3800, 900), 0); // <=25% zram left -> stop
        assert_eq!(proactive_swap_free_mb(7800, 0, 0), 0); // disk-only swap -> never proactive
        assert_eq!(proactive_swap_free_mb(16384, 7688, 6400), 6400);
    }

    #[test]
    fn session_uclamp_cleanup_only_touches_owned_thread_identities() {
        // Thread 101 (start 5000): changed by us from 0 -> 573 -> must be restored to 0.
        // Thread 102 (start 6000): pre-existing clamp 573, NOT in saved -> must NEVER be touched.
        // Thread 103 (start 7000): recorded with start 7000, but TID recycled (start 9999) -> skip.
        // Thread 104 (start 8000): owned, restore fails -> retained in remaining for retry.
        let mut saved: OwnedTids = BTreeMap::new();
        saved.insert("100:101:5000".into(), (0, 573));
        saved.insert("100:103:7000".into(), (0, 573));
        saved.insert("100:104:8000".into(), (0, 573));

        let uclamps = std::cell::RefCell::new(BTreeMap::from([
            (101u32, 573u32),
            (102, 573),
            (103, 573),
            (104, 573),
        ]));
        let starts: BTreeMap<(u32, u32), u64> =
            BTreeMap::from([((100, 101), 5000), ((100, 102), 6000), ((100, 103), 9999), ((100, 104), 8000)]);

        let (restored, rem) = release_session_tids_with(
            &saved,
            |p, t| starts.get(&(p, t)).copied(),
            |t| uclamps.borrow().get(&t).copied(),
            |t, v| {
                if t == 104 {
                    return false;
                }
                uclamps.borrow_mut().insert(t, v);
                true
            },
        );
        assert_eq!(restored, 1);
        let uclamps = uclamps.into_inner();
        assert_eq!(uclamps.get(&101), Some(&0));   // owned -> restored
        assert_eq!(uclamps.get(&102), Some(&573)); // pre-existing non-owned -> preserved!
        assert_eq!(uclamps.get(&103), Some(&573)); // recycled TID -> preserved!
        assert_eq!(uclamps.get(&104), Some(&573)); // failed restore -> retained!
        assert_eq!(rem.len(), 1);
        assert_eq!(rem.get("100:104:8000"), Some(&(0, 573)));

        // Round-trip serialization through governor.json format.
        let j = json!({"saved_session_uclamp_tids": saved_tids_json(&rem)});
        assert_eq!(load_saved_session_tids(&j), rem);
    }

    #[test]
    fn v05_scope_stat_and_browser_electron_policy_v2() {
        let stat = parse_memory_stat(
            "anon 2147483648\ninactive_anon 1073741824\nactive_anon 1073741824\n\
             file 536870912\ninactive_file 268435456\n\
             workingset_refault_anon 12\nworkingset_restore_anon 3\n\
             pgscan_proactive 500\npgsteal_proactive 420\n",
        );
        assert_eq!(stat.anon, 2048 * MIB);
        assert_eq!(stat.inactive_anon, 1024 * MIB);
        assert_eq!(stat.active_anon, 1024 * MIB);
        assert_eq!(stat.inactive_file, 256 * MIB);
        assert_eq!((stat.refault_anon, stat.restore_anon), (12, 3));
        assert_eq!((stat.pgscan_proactive, stat.pgsteal_proactive), (500, 420));

        assert!(is_browser_or_electron(&["chrome".into()], "app-x.scope"));
        assert!(is_browser_or_electron(&["t3code".into()], "app-x.scope"));
        assert!(is_browser_or_electron(&[], "omarchy-browser-prewarm.service"));
        assert!(!is_browser_or_electron(&["rustc".into()], "cargo-build.scope"));

        let p = p16();
        // Bug W3 fix: visible unfocused monitor-2 app is NOT reclaimed at Elevated.
        let vis = policy_v2(
            &PolicyCtx {
                class: Class::Interactive,
                level: Level::Elevated,
                app_focused: false,
                app_visible: true,
                browser_electron: false,
                rule: None,
                inactive_anon: 512 * MIB,
            },
            &p,
        );
        assert!(vis.reclaim.is_none());

        // Focused Browser/Electron with >= 384 MiB cold inactive_anon gets gentle cold-tab reclaim.
        let foc_br = policy_v2(
            &PolicyCtx {
                class: Class::Foreground,
                level: Level::Elevated,
                app_focused: true,
                app_visible: true,
                browser_electron: true,
                rule: None,
                inactive_anon: 512 * MIB,
            },
            &p,
        );
        assert!(!foc_br.squeeze);
        assert!(foc_br.reclaim.is_some_and(|r| r.gentle && r.min_idle_s == 0 && r.swappiness == SWAPPINESS_ELEVATED));

        // Focused non-browser stays untouched.
        let foc_ed = policy_v2(
            &PolicyCtx {
                class: Class::Foreground,
                level: Level::Elevated,
                app_focused: true,
                app_visible: true,
                browser_electron: false,
                rule: None,
                inactive_anon: 1024 * MIB,
            },
            &p,
        );
        assert!(foc_ed.reclaim.is_none());

        // Hidden Electron app reclaims faster than generic app.
        let hid_el = policy_v2(
            &PolicyCtx {
                class: Class::Interactive,
                level: Level::Elevated,
                app_focused: false,
                app_visible: false,
                browser_electron: true,
                rule: None,
                inactive_anon: 512 * MIB,
            },
            &p,
        );
        assert_eq!(hid_el.reclaim.map(|r| r.min_idle_s), Some(30));

        // "pin" (HOT) rule vetoes reclaim & squeeze even in Critical.
        let pinned = policy_v2(
            &PolicyCtx {
                class: Class::Batch,
                level: Level::Critical,
                app_focused: false,
                app_visible: false,
                browser_electron: false,
                rule: Some("pin"),
                inactive_anon: 2048 * MIB,
            },
            &p,
        );
        assert_eq!(pinned, Policy { squeeze: false, reclaim: None });

        // "eager" rule allows reclaiming visible unfocused app with <= 15s idle delay.
        let eager = policy_v2(
            &PolicyCtx {
                class: Class::Interactive,
                level: Level::Elevated,
                app_focused: false,
                app_visible: true,
                browser_electron: false,
                rule: Some("eager"),
                inactive_anon: 512 * MIB,
            },
            &p,
        );
        assert!(eager.reclaim.is_some_and(|r| r.min_idle_s <= 15));
    }

    #[test]
    fn v05_aimd_compressibility_holt_and_timerslack_ownership() {
        let now = Instant::now();
        let mut ls = ScopeLoopState::default();
        let s0 = ScopeStat {
            anon: 1024 * MIB,
            inactive_anon: 400 * MIB,
            active_anon: 624 * MIB,
            pgscan_proactive: 100,
            pgsteal_proactive: 90,
            ..Default::default()
        };
        ls.working_set_bytes = 600 * MIB;
        ls.observe(&s0, now);
        // Focused browser bounded by 0.35 * inactive_anon = 140 MiB and allowance = 64 MiB.
        assert_eq!(ls.bound_chunk(128 * MIB, &s0, Level::Elevated, true, 512 * MIB), 64 * MIB);
        // Clean reclaim grows AIMD allowance by +16 MiB.
        let s1 = ScopeStat { pgscan_proactive: 300, pgsteal_proactive: 260, ..s0 };
        ls.on_reclaim_result(&s0, &s1, Some((0, 0)), Some((64 * MIB, 20 * MIB)), 64 * MIB, now);
        assert_eq!(ls.allowance_bytes, 64 * MIB + 16 * MIB);
        assert!(!ls.in_incomp_cooldown(now));

        // Incompressible payload (Δorig=16 MiB, Δused=15 MiB -> ratio 1.07 < 1.15) triggers 300s cooldown.
        ls.on_reclaim_result(&s0, &s1, Some((0, 0)), Some((16 * MIB, 15 * MIB)), 16 * MIB, now);
        assert!(ls.in_incomp_cooldown(now + Duration::from_secs(10)));
        assert_eq!(ls.allowance_bytes, RECLAIM_ALLOWANCE_MIN);

        // Holt predictive escalation: 400 MiB/s drain with < 4s TTE escalates early.
        let p = p16();
        let mut holt = HoltTracker::default();
        holt.sample(now, 16384, 3400, 0, 0);
        holt.sample(now + Duration::from_secs(1), 16384, 3000, 100_000, 20_000);
        holt.sample(now + Duration::from_secs(2), 16384, 2600, 250_000, 50_000);
        holt.sample(now + Duration::from_secs(3), 16384, 2200, 400_000, 80_000);
        assert!(holt.predictive_level(&p).is_some(), "rapid drain must escalate early");
        assert_eq!(holt.stall_ms_5m(), (400, 80));

        // Event ring merges consecutive compress chunks for the same app within 60 s and caps at 12.
        let mut ring = VecDeque::new();
        push_event(&mut ring, "compress", "chrome", 32, "idle 2m");
        push_event(&mut ring, "compress", "chrome", 48, "idle 2m");
        assert_eq!(ring.len(), 1);
        assert_eq!(ring[0].mb, 80);

        // timerslack_ns exact ownership rollback & round-trip.
        let mut saved: OwnedSlack = BTreeMap::new();
        saved.insert("200:201:1000".into(), (50_000, TIMERSLACK_NAPPED_NS));
        saved.insert("200:202:2000".into(), (50_000, TIMERSLACK_NAPPED_NS));
        let slacks = std::cell::RefCell::new(BTreeMap::from([
            ((200u32, 201u32), TIMERSLACK_NAPPED_NS),
            ((200, 202), TIMERSLACK_NAPPED_NS),
        ]));
        let starts = BTreeMap::from([((200u32, 201u32), 1000u64), ((200, 202), 9999)]);
        let (restored, rem) = release_timerslack_tids_with(
            &saved,
            |p, t| starts.get(&(p, t)).copied(),
            |p, t| slacks.borrow().get(&(p, t)).copied(),
            |p, t, v| {
                slacks.borrow_mut().insert((p, t), v);
                true
            },
        );
        assert_eq!(restored, 1);
        assert!(rem.is_empty());
        assert_eq!(slacks.borrow().get(&(200, 201)), Some(&50_000));
        assert_eq!(slacks.borrow().get(&(200, 202)), Some(&TIMERSLACK_NAPPED_NS)); // recycled TID untouched!
        let j = json!({"saved_timerslack_tids": saved_slack_json(&saved)});
        assert_eq!(load_saved_timerslack_tids(&j), saved);
    }
}
