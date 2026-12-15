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
/// Idle threshold (seconds) before hidden unfocused apps yield CPU weight
/// under CPU contention in `Level::Calm` (weight-only, zero clamp/timerslack).
pub const CPU_BUSY_NAP_IDLE_S: u64 = 20;
/// Deepened nice value for Chromium/Electron background renderer main threads
/// (`CrRendererMain`, V8 JS main thread) that Chromium already demoted to
/// `nice > 0` (typically +5) when `LimitNICE=20` is active. On Linux
/// `setpriority(PRIO_PROCESS, pid)` affects the thread-group leader (`tid == pid`,
/// i.e. `CrRendererMain`); worker threads are contained by `uclamp_max` on hybrid CPUs.
pub const BG_RENDERER_NICE: i32 = 10;

/// Media playback, voice/video call, and live-capture apps exempted from
/// `Level::Calm + cpu_busy` weight napping so background calls, music, or
/// OBS streams on another workspace never stutter during a focused build.
pub fn is_media_or_comms_comm(comm: &str) -> bool {
    let low = comm.to_ascii_lowercase();
    const APPS: &[&str] = &[
        "obs", "spotify", "mpv", "vlc", "discord", "vesktop", "zoom",
        "teams", "slack", "rhythmbox", "audacious", "elisa", "amberol",
        "cider", "tidal", "feishin", "plexamp", "audacity", "ardour", "reaper",
    ];
    APPS.iter().any(|a| low == *a || low.starts_with(&format!("{a}-")))
}

/// True when `/proc/{pid}/limits` grants `Max nice priority` soft limit >= 20
/// (meaning unprivileged nice values down to 0 are permitted, so deepening
/// `5 -> 10` is 100% reversible back to `5` on `governor=off`).
fn pid_allows_nice_restore(pid: u32) -> bool {
    let Some(text) = read_trim(&format!("/proc/{pid}/limits")) else {
        return false;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Max nice priority") {
            let soft = rest.split_whitespace().next().unwrap_or("");
            if soft == "unlimited" {
                return true;
            }
            if let Ok(v) = soft.parse::<u64>() {
                return v >= 20;
            }
        }
    }
    false
}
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
    /// Update two-speed EWMA anonymous refault telemetry (in MiB/s) from `memory.stat`.
    /// Uses `workingset_refault_anon` converted by OS page size (4 KiB x86_64, 16 KiB Apple Silicon)
    /// so a single 16 KiB fault on a 50-process browser never triggers false backoff.
    pub fn observe(&mut self, stat: &ScopeStat, now: Instant) {
        if let Some(prev_at) = self.last_sample {
            let dt = now.duration_since(prev_at).as_secs_f64().max(0.25);
            let page_b = crate::sys::page_size();
            let d_refault = stat.refault_anon.saturating_sub(self.prev_refault_anon);
            let d_refault_bytes = d_refault.saturating_mul(page_b);
            let rate_mb_s = (d_refault_bytes as f64) / (MIB as f64 * dt);
            self.refault_ewma_fast = self.refault_ewma_fast * 0.6 + rate_mb_s * 0.4;
            self.refault_ewma_slow = self.refault_ewma_slow * 0.94 + rate_mb_s * 0.06;
            if self.refault_ewma_fast >= 8.0 || d_refault_bytes >= 8 * MIB {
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
        let d_refault_bytes = after_stat
            .refault_anon
            .saturating_sub(before_stat.refault_anon)
            .saturating_mul(crate::sys::page_size());
        let eff = if d_scan >= 64 { d_steal as f64 / d_scan as f64 } else { 1.0 };

        if d_refault_bytes >= 4 * MIB || eff < 0.20 || swapped == 0 {
            self.allowance_bytes = (self.allowance_bytes / 2).max(RECLAIM_ALLOWANCE_MIN);
            if d_refault_bytes >= 4 * MIB {
                self.backoff_until = Some(now + REFAULT_BACKOFF_COOLDOWN);
            }
        } else if eff >= 0.25 && self.refault_ewma_fast < 2.0 {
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
        if focused_browser && (self.refault_ewma_fast >= 2.0 || self.refault_ewma_slow >= 3.0) {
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

/// `push_event` unless the same kind/app was reported in the last minute
/// (a cap held across many ticks is one story, not one per tick).
fn push_event_dedup(ring: &mut VecDeque<GovEvent>, kind: &str, app: &str, mb: u64, reason: &str) {
    let ts = unix_secs();
    if ring.iter().any(|e| e.kind == kind && e.app == app && ts.saturating_sub(e.ts) <= 60) {
        return;
    }
    push_event(ring, kind, app, mb, reason);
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

/// Interactive desktop session comms eligible for P-core `uclamp_min` boost.
/// Filtering out background dbus/portal helpers avoids walking hundreds of
/// idle daemon threads every tick.
fn is_session_ui_comm(comm: &str) -> bool {
    matches!(
        comm,
        "Hyprland"
            | "Xwayland"
            | "quickshell"
            | "qs"
            | "waybar"
            | "walker"
            | "mako"
            | "hyprlock"
            | "pipewire"
            | "pipewire-pulse"
            | "wireplumber"
            | "xdg-desktop-por"
    )
}

/// Interactive UI/render thread comm allowlist for focused-window `uclamp_min`
/// and EEVDF latency-lane slice hints (never matches bulk compiler/worker pools).
pub fn is_focus_ui_thread_comm(comm: &str) -> bool {
    let low = comm.to_ascii_lowercase();
    // Exclude background software raster worker pools (`CompositorTileW*`) so
    // they never crowd out CrRendererMain / VizCompositor / CrGpuMain.
    if low.contains("compositortile") {
        return false;
    }
    const PATS: &[&str] = &[
        "compositor",
        "vizcompositor",
        "crbrowsermain",
        "crrenderermain",
        "crgpumain",
        "qsgrenderthread",
        "geckomain",
        "renderthread",
        "renderer",
    ];
    PATS.iter().any(|p| low.contains(p))
}

/// Audio/realtime media threads exempt from `timerslack_ns` coalescing so
/// hidden background calls/music never underrun.
pub fn is_audio_thread_comm(comm: &str) -> bool {
    let low = comm.to_ascii_lowercase();
    const PATS: &[&str] = &[
        "audio",
        "webrtc",
        "media",
        "pipewire",
        "pw-",
        "pulse",
        "alsa",
        "jack",
        "voice",
        "cubeb",
        "alsoft",
    ];
    PATS.iter().any(|p| low.contains(p))
}

/// Parse `(starttime, num_threads)` from `/proc/PID/stat` (fields 22 & 20).
fn proc_start_and_nthreads(pid: u32) -> Option<(u64, u64)> {
    let text = read_trim(&format!("/proc/{pid}/stat"))?;
    let rp = text.rfind(')')?;
    let rest = text.get(rp + 2..)?;
    let mut it = rest.split_whitespace();
    let nthreads: u64 = it.nth(17)?.parse().ok()?; // field 20 -> index 17 after ') '
    let start: u64 = it.nth(1)?.parse().ok()?;     // field 22 -> +2 -> nth(1)
    Some((start, nthreads))
}

/// Collect `(pid, tid, starttime)` for interactive UI/render threads of one
/// focused window process AND its active Chromium/Electron sibling renderer
/// (`--type=renderer`, `nice <= 0`) and GPU (`--type=gpu-process`) processes
/// inside the same app scope (cap 24 TIDs total so scans stay < 0.5 ms).
fn collect_ui_tids_for_pid(pid: u32, out: &mut Vec<(u32, u32, u64)>, cap: usize) {
    if out.len() >= cap {
        return;
    }
    if let Some(st) = thread_start_time(pid, pid) {
        out.push((pid, pid, st));
    }
    let task_dir = format!("/proc/{pid}/task");
    if let Ok(rd) = std::fs::read_dir(&task_dir) {
        for ent in rd.flatten().take(96) {
            if out.len() >= cap {
                break;
            }
            let Some(tid) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if tid == pid {
                continue;
            }
            let tcomm = read_trim(&format!("/proc/{pid}/task/{tid}/comm")).unwrap_or_default();
            if !is_focus_ui_thread_comm(&tcomm) {
                continue;
            }
            if let Some(st) = thread_start_time(pid, tid) {
                out.push((pid, tid, st));
            }
        }
    }
}

fn focus_ui_threads(pid: u32) -> Vec<(u32, u32, u64)> {
    const CAP: usize = 24;
    let mut out = Vec::new();
    collect_ui_tids_for_pid(pid, &mut out, CAP);
    if out.len() >= CAP {
        return out;
    }
    // Multi-process Chromium/Electron apps run CrRendererMain, VizCompositorThread,
    // and CrGpuMain in child processes inside the focused scope.
    // 1. Always boost `--type=gpu-process` first (safe even without LimitNICE=20).
    // 2. Only boost active (`nice <= 0`) `--type=renderer` PIDs when at least one
    //    sibling renderer has `nice > 0` (proving LimitNICE=20 is active so `nice <= 0`
    //    genuinely isolates active tabs instead of boosting 40 background tabs).
    let Some((rel, _)) = proc_cgroup(pid as u64) else {
        return out;
    };
    let app_prefix = format!("{}/app.slice/", user_root());
    if !rel.starts_with(&app_prefix) {
        return out;
    }
    let mut gpu_pids: Vec<u32> = Vec::new();
    let mut active_renderers: Vec<u32> = Vec::new();
    let mut any_bg_renderer = false;
    for sp in procs(&rel).into_iter().take(256) {
        let Ok(spid) = u32::try_from(sp) else {
            continue;
        };
        if spid == pid {
            continue;
        }
        let Some((nice, _)) = proc_nice_and_start(spid) else {
            continue;
        };
        let Some(raw) = crate::safefs::read_kernel(&format!("/proc/{spid}/cmdline"), 4096) else {
            continue;
        };
        let cmd = String::from_utf8_lossy(&raw).replace('\0', " ");
        if cmd.contains("--type=gpu-process") {
            gpu_pids.push(spid);
        } else if cmd.contains("--type=renderer") && !cmd.contains("--extension-process") {
            if nice > 0 {
                any_bg_renderer = true;
            } else {
                active_renderers.push(spid);
            }
        }
    }
    for gpid in gpu_pids {
        if out.len() >= CAP {
            break;
        }
        collect_ui_tids_for_pid(gpid, &mut out, CAP);
    }
    if any_bg_renderer {
        for rpid in active_renderers {
            if out.len() >= CAP {
                break;
            }
            collect_ui_tids_for_pid(rpid, &mut out, CAP);
        }
    }
    out
}

/// Fast fingerprint of sibling nice states in `pid`'s scope so tab switches
/// inside the same browser window invalidate `focus_threads_cache` immediately.
fn scope_nice_fingerprint(pid: u32) -> (usize, u64) {
    let Some((rel, _)) = proc_cgroup(pid as u64) else {
        return (0, 0);
    };
    let list = procs(&rel);
    let mut h: u64 = 0xcbf29ce484222325;
    for &p in list.iter().take(256) {
        if let Ok(p32) = u32::try_from(p) {
            if let Some((ni, _)) = proc_nice_and_start(p32) {
                let tag = ((p32 as u64) << 8) ^ ((ni > 0) as u64);
                h ^= tag;
                h = h.wrapping_mul(0x100000001b3);
            }
        }
    }
    (list.len(), h)
}

/// Calm-mode proactive browser/Electron cold-tab trickle: when physical headroom
/// is tightening (< 55% raw avail AND < 8 GiB free, so 32-48 GB hosts never touch
/// calm trickle while comfortable) and fast zram has ample room (>= 1 GiB),
/// gently compress cold `inactive_anon` inside unfocused, non-visible browser/Electron
/// scopes even before `Elevated` hits (bounded by per-scope MiB/s refault EWMA).
pub fn calm_browser_reclaim(
    class: Class,
    browser_electron: bool,
    app_focused: bool,
    app_visible: bool,
    inactive_anon: u64,
    avail_pct: f64,
    avail_mb: u64,
    proactive_swp_mb: u64,
    p: &MemProfile,
) -> Option<ReclaimPolicy> {
    if !browser_electron
        || app_focused
        || app_visible
        || class == Class::Protected
        || avail_pct >= 55.0
        || avail_mb >= 8192
        || proactive_swp_mb < 1024
    {
        return None;
    }
    let cold_min = if p.total_mb <= 8192 { 256 * MIB } else { 384 * MIB };
    if inactive_anon < cold_min {
        return None;
    }
    Some(ReclaimPolicy {
        swappiness: SWAPPINESS_ELEVATED,
        min_idle_s: 0,
        gentle: true,
        per_idle_cap: false,
        prio: 2,
    })
}

/// Interactive thread comm allowlist inside `session.slice` so P-core `uclamp_min`
/// boosts only the ~6-10 compositor/render/audio threads instead of all 62+
/// `quickshell` GC, worker, and `QProcess` reaper threads.
pub fn is_session_render_thread_comm(comm: &str) -> bool {
    let low = comm.to_ascii_lowercase();
    const PATS: &[&str] = &[
        "qsgrenderthread",
        "renderthread",
        "compositor",
        "drm",
        "wayland",
        "data-loop",
        "pw-data",
        "hyprland",
        "xwayland",
    ];
    PATS.iter().any(|p| low.contains(p))
}

/// Parse `(nice, starttime)` from `/proc/<pid>/stat` (fields 19 & 22),
/// rejecting zombie (`Z`) and dead (`X`) tasks.
pub fn parse_stat_nice_and_start(stat: &str) -> Option<(i32, u64)> {
    let rp = stat.rfind(')')?;
    let rest = stat.get(rp + 2..)?;
    let mut it = rest.split_whitespace();
    let state = it.next()?;
    if state == "Z" || state == "X" {
        return None;
    }
    let nice: i32 = it.nth(15)?.parse().ok()?; // field 19 -> index 16 after ') ', 15 after state
    let start: u64 = it.nth(2)?.parse().ok()?; // field 22 -> +3 -> nth(2)
    Some((nice, start))
}

fn proc_nice_and_start(pid: u32) -> Option<(i32, u64)> {
    read_trim(&format!("/proc/{pid}/stat")).and_then(|s| parse_stat_nice_and_start(&s))
}

/// True when a Chromium/Electron child cmdline is a tab renderer process
/// (never browser main, GPU, network, audio, storage, zygote, crashpad, or extension).
pub fn is_chromium_bg_candidate_cmdline(cmdline: &str) -> bool {
    if !cmdline.contains("--type=renderer") {
        return false;
    }
    if cmdline.contains("--top-chrome-webui") || cmdline.contains("--extension-process") {
        return false;
    }
    true
}

/// Collect background Chromium/Electron renderer PIDs inside a browser scope
/// using the exact kernel `nice > 0` signal set by Chromium when `RLIMIT_NICE`
/// is permitted (e.g. `LimitNICE=20` on `user@.service`). Returns `(pid, starttime)` pairs.
/// Note: we deliberately do NOT veto the entire process for `ThreadPoolAudio`
/// (Chromium spawns an idle `ThreadPoolAudio` thread in every renderer and
/// already keeps audible background tabs at `nice == 0`; per-TID `is_audio_thread_comm`
/// still exempts individual audio threads from clamping).
fn bg_renderer_pids(pids: &[u64]) -> Vec<(u32, u64)> {
    let mut out = Vec::new();
    for &p in pids.iter().take(128) {
        let Ok(pid) = u32::try_from(p) else {
            continue;
        };
        let Some((nice, st)) = proc_nice_and_start(pid) else {
            continue;
        };
        if nice <= 0 {
            continue;
        }
        let Some(raw) = crate::safefs::read_kernel(&format!("/proc/{pid}/cmdline"), 8192) else {
            continue;
        };
        let cmd = String::from_utf8_lossy(&raw).replace('\0', " ");
        if !is_chromium_bg_candidate_cmdline(&cmd) {
            continue;
        }
        out.push((pid, st));
    }
    out
}

/// Restore per-thread `uclamp_max` overrides recorded in `saved`.
/// Uses `u32::MAX` (`-1`) when `orig >= 1024` so Linux ≥ 5.11 clears `user_defined`,
/// and also sweeps ALL live threads of every restored PID whose `uclamp_max == want`
/// so worker threads spawned while clamped never keep a stale E-core clamp.
fn release_task_uclamp_max(saved: &OwnedTids) -> (usize, OwnedTids) {
    let (mut n, rem) = release_session_tids_with(
        saved,
        thread_start_time,
        crate::sys::get_task_uclamp_max,
        |tid, orig| crate::sys::set_task_uclamp_max(tid, if orig >= 1024 { u32::MAX } else { orig }),
    );
    let mut pids_wants: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for (k, &(_, want)) in saved {
        if let Some((pid, _, _)) = parse_tid_key(k) {
            pids_wants.entry(pid).or_default().insert(want);
        }
    }
    for (pid, wants) in pids_wants {
        let Ok(rd) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for ent in rd.flatten() {
            let Some(tid) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if let Some(cur) = crate::sys::get_task_uclamp_max(tid) {
                if wants.contains(&cur) && crate::sys::set_task_uclamp_max(tid, u32::MAX) {
                    n += 1;
                }
            }
        }
    }
    (n, rem)
}

/// E-core `sched_util_max` units (0..1024) for background renderers on hybrid CPUs.
pub fn bg_renderer_uclamp_max_units(ecore_pct: Option<u32>) -> Option<u32> {
    ecore_pct.map(|pct| ((pct * 1024 + 50) / 100).clamp(200, 700))
}

/// Collect `(pid, tid, starttime)` thread identities belonging to `session.slice`
/// (filtered to interactive compositor/shell/audio main + render threads only,
/// keeping background GC/worker pools on E-cores).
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
                        let c = read_trim(&format!("/proc/{pid}/comm")).unwrap_or_default();
                        if is_session_ui_comm(&c) {
                            pids.push(pid);
                        }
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
        if tids.len() >= 128 {
            break;
        }
        if let Some(st) = thread_start_time(pid, pid) {
            tids.push((pid, pid, st));
        }
        let task_dir = format!("/proc/{pid}/task");
        if let Ok(rd) = std::fs::read_dir(&task_dir) {
            for ent in rd.flatten().take(128) {
                if tids.len() >= 128 {
                    break;
                }
                if let Some(tid) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) {
                    if tid == pid {
                        continue;
                    }
                    let tcomm = read_trim(&format!("/proc/{pid}/task/{tid}/comm")).unwrap_or_default();
                    if !is_session_render_thread_comm(&tcomm) {
                        continue;
                    }
                    if let Some(st) = thread_start_time(pid, tid) {
                        tids.push((pid, tid, st));
                    }
                }
            }
        }
    }
    tids
}

/// Signature of `(pid -> (starttime, num_threads))` for interactive session
/// processes, used to skip redundant `/proc/PID/task` + `sched_getattr` walks.
fn session_slice_signature() -> BTreeMap<u32, (u64, u64)> {
    let root = format!("{CGROOT}{}/session.slice", user_root());
    let mut stack = vec![(std::path::PathBuf::from(root), 0usize)];
    let mut sig = BTreeMap::new();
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
                        let c = read_trim(&format!("/proc/{pid}/comm")).unwrap_or_default();
                        if is_session_ui_comm(&c) {
                            if let Some(sn) = proc_start_and_nthreads(pid) {
                                sig.insert(pid, sn);
                            }
                        }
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
    sig
}

fn load_saved_tids_key(v: &Value, key: &str, default_orig: u32) -> OwnedTids {
    let mut out = BTreeMap::new();
    let Some(obj) = v.get(key).and_then(|x| x.as_object()) else {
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
            .unwrap_or(default_orig);
        out.insert(k.clone(), (orig, wrote));
    }
    out
}

fn load_saved_session_tids(v: &Value) -> OwnedTids {
    load_saved_tids_key(v, "saved_session_uclamp_tids", 0)
}

fn load_saved_slack_key(v: &Value, key: &str) -> OwnedSlack {
    let mut out = BTreeMap::new();
    let Some(obj) = v.get(key).and_then(|x| x.as_object()) else {
        return out;
    };
    for (k, entry) in obj.iter().take(1024) {
        if parse_tid_key(k).is_none() {
            continue;
        }
        let Some(o) = entry.get("orig").and_then(Value::as_u64) else {
            continue;
        };
        let Some(w) = entry.get("wrote").and_then(Value::as_u64) else {
            continue;
        };
        out.insert(k.clone(), (o, w));
    }
    out
}

fn release_sched_slice_tids(saved: &OwnedSlack, default_slice_ns: Option<u64>) -> (usize, OwnedSlack) {
    let mut n = 0;
    let mut rem = BTreeMap::new();
    for (k, &(orig, wrote)) in saved {
        let Some((pid, tid, start)) = parse_tid_key(k) else {
            continue;
        };
        if thread_start_time(pid, tid) != Some(start) {
            continue;
        }
        if crate::sys::get_task_sched_slice(tid) != Some(wrote) {
            continue;
        }
        // Pass 0 when restoring the kernel default slice so we clear
        // `p->se.custom_slice` instead of permanently pinning a custom slice.
        let restore_val = if orig == 0 || default_slice_ns == Some(orig) { 0 } else { orig };
        if crate::sys::set_task_sched_slice(tid, restore_val)
            || (restore_val != 0 && crate::sys::set_task_sched_slice(tid, 0))
        {
            n += 1;
        } else {
            rem.insert(k.clone(), (orig, wrote));
        }
    }
    (n, rem)
}

/// Target focused-window UI-thread `uclamp_min` (0..1024) on hybrid P+E CPUs
/// (>= 4 P-cores, non-performance governor). Measured 2.19x faster p95 and
/// 4.61x lower max first-frame stutter after idle pauses on M2 Pro (4E+8P).
pub fn focus_uclamp_target(focus_boost: bool, topo: Option<(u32, usize)>) -> Option<u32> {
    if !focus_boost {
        return None;
    }
    let (ecore_pct, pcores) = topo?;
    if pcores < 4 {
        return None;
    }
    if read_trim("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor").as_deref() == Some("performance") {
        return None;
    }
    session_uclamp_min_units(Some(ecore_pct))
}

/// Calibrated 2.0 ms interactive EEVDF slice: short enough to slash wakeup
/// latency 15-30x under saturation while wide enough to finish 1.2-1.8 ms UI
/// frames without mid-frame preemption (verified 5/5 wins across M2 Air, M3 Air,
/// M3 Max, M4 Pro, and M5 Pro in Omarchy Mac Lab with 0 regressions).
const FOCUS_EEVDF_SLICE_NS: u64 = 2_000_000;
const FOCUS_EEVDF_MIN_DEFAULT_NS: u64 = 2_500_000;

pub fn focus_slice_target(
    focus_boost: bool,
    cpu_busy: bool,
    _topo: Option<(u32, usize)>,
    default_slice_ns: Option<u64>,
) -> Option<u64> {
    if !focus_boost || !cpu_busy {
        return None;
    }
    if default_slice_ns.is_some_and(|d| d >= FOCUS_EEVDF_MIN_DEFAULT_NS) {
        Some(FOCUS_EEVDF_SLICE_NS)
    } else {
        None
    }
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
            match level {
                Level::Critical => {
                    if f.idle_s >= p.idle_critical_s {
                        low(CPU_WEIGHT_NAPPED)
                    } else {
                        QosTarget::NONE
                    }
                }
                Level::Elevated => {
                    if f.idle_s >= p.idle_elevated_s {
                        low(CPU_WEIGHT_NAPPED)
                    } else {
                        QosTarget::NONE
                    }
                }
                Level::Calm => {
                    if mode == "proactive" && f.idle_s >= p.idle_elevated_s.saturating_mul(2) {
                        low(CPU_WEIGHT_NAPPED)
                    } else if cpu_busy && f.idle_s >= CPU_BUSY_NAP_IDLE_S {
                        // Weight-only yield under CPU contention in Calm (no uclamp/timerslack)
                        // so background audio/calls stay untouched while foreground gets ~80%+ share.
                        QosTarget { cpu_weight: Some(CPU_WEIGHT_BATCH_ELEVATED), uclamp_max_pct: None }
                    } else {
                        QosTarget::NONE
                    }
                }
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

/// Target `timerslack_ns` for a hidden, unfocused, non-exempt scope (None =
/// leave it alone). `on` is the govTimerslack pref: off, nothing is
/// coalesced and everything owned is restored by `apply_timerslack`.
pub fn timerslack_want(on: bool, napped: bool, browser_electron: bool, level: Level, idle_s: u64, p: &MemProfile) -> Option<u64> {
    if !on {
        None
    } else if napped || (browser_electron && level == Level::Critical) {
        Some(TIMERSLACK_NAPPED_NS)
    } else if browser_electron && level == Level::Elevated && idle_s >= (p.idle_elevated_s / 3).min(20) {
        Some(TIMERSLACK_ELEVATED_NS)
    } else {
        None
    }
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
    let (mut n, rem) = release_timerslack_tids_with(saved, thread_start_time, read_timerslack_ns, write_timerslack_ns);
    // Sweep live child threads of every restored PID whose leader starttime
    // still matches (PID-reuse safe!): threads spawned while napped inherit
    // `wrote` (50/100 ms) into both `timer_slack_ns` and `default_timer_slack_ns`.
    let mut pid_restore: BTreeMap<u32, (Option<u64>, u64, BTreeSet<u64>)> = BTreeMap::new();
    for (k, &(orig, wrote)) in saved {
        if let Some((pid, tid, start)) = parse_tid_key(k) {
            let entry = pid_restore.entry(pid).or_insert_with(|| (None, orig, BTreeSet::new()));
            if tid == pid {
                entry.0 = Some(start);
            }
            entry.1 = entry.1.min(orig);
            entry.2.insert(wrote);
        }
    }
    for (pid, (leader_start, orig, wants)) in pid_restore {
        // Require verified leader starttime match before sweeping child tasks so
        // PID reuse can never rewrite an unrelated process.
        let Some(lstart) = leader_start else {
            continue;
        };
        if thread_start_time(pid, pid) != Some(lstart) {
            continue;
        }
        let Ok(rd) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for ent in rd.flatten().take(256) {
            let Some(tid) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if let Some(cur) = read_timerslack_ns(pid, tid) {
                if wants.contains(&cur) && write_timerslack_ns(pid, tid, orig) {
                    n += 1;
                }
            }
        }
    }
    (n, rem)
}

/// Ownership-safe pre-thaw restore called right BEFORE `cgroup.freeze = 0`:
/// reads `governor.json` and restores ONLY knobs that Task Manager itself owns
/// for `cg` (`saved_cpu_idle`, `saved_uclamp`, `saved_timerslack_tids`) so
/// thawed scopes wake on P-cores without 100 ms timer slack and zero user
/// overrides are ever clobbered.
pub fn restore_scope_pre_thaw(cg: &str) {
    let v = read_state();
    let saved_cpu_idle = load_saved_u64(&v, "saved_cpu_idle", "0");
    if let Some((orig, wrote)) = saved_cpu_idle.get(cg) {
        if read_cpu_idle(cg) == Some(*wrote) {
            let _ = write_cpu_idle(cg, orig);
        }
    }
    let saved_uclamp = load_saved_str(&v, "saved_uclamp", "max");
    if let Some((orig, wrote)) = saved_uclamp.get(cg) {
        let live = read_uclamp_max(cg);
        if uclamp_eq(live.as_deref(), wrote) {
            let _ = write_uclamp_max(cg, orig);
        }
    }
    let saved_slack = load_saved_timerslack_tids(&v);
    if !saved_slack.is_empty() {
        let pids: BTreeSet<u32> = procs(cg).into_iter().filter_map(|p| u32::try_from(p).ok()).collect();
        if !pids.is_empty() {
            let mut sub: OwnedSlack = BTreeMap::new();
            for (k, &val) in &saved_slack {
                if parse_tid_key(k).is_some_and(|(p, _, _)| pids.contains(&p)) {
                    sub.insert(k.clone(), val);
                }
            }
            if !sub.is_empty() {
                let _ = release_timerslack_tids(&sub);
            }
        }
    }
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
    /// Scopes that own their own Hyprland window (`win_pid`) match focus strictly
    /// by PID/scope so multiple Chrome/WebApp/Electron instances do not mask one
    /// another as focused; windowless helper scopes still inherit `focus_comm`.
    fn facts(&self, rel: &str, pids: &[u64], comms: &[String]) -> (Class, bool, bool) {
        let focus_pid = self.focus.map(|f| pids.contains(&f)).unwrap_or(false);
        let win_pid = pids.iter().any(|p| self.windowed.contains(p));
        let app_focused = focus_pid
            || (!win_pid && self.focus_comm.as_ref().map(|c| comms.contains(c)).unwrap_or(false));
        let win_comm = comms.iter().any(|c| self.windowed_comms.contains(c));
        (classify(rel, comms, focus_pid, win_pid, win_comm), focus_pid, app_focused)
    }

    /// The leaf (or, for windowless helpers, its app comm) has a window on screen.
    fn app_visible(&self, pids: &[u64], comms: &[String]) -> bool {
        let win_pid = pids.iter().any(|p| self.windowed.contains(p));
        if win_pid {
            pids.iter().any(|p| self.visible.contains(p))
        } else {
            comms.iter().any(|c| self.visible_comms.contains(c))
        }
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

static CACHED_STATUS_JSON: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn read_state() -> Value {
    runtime()
        .and_then(|d| d.read_string(STATE))
        .and_then(|t| crate::json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn write_state(v: &Value) -> bool {
    let ok = runtime().is_some_and(|d| d.write_atomic_fast(STATE, v.to_string().as_bytes()).is_ok());
    if ok {
        if let Ok(mut g) = CACHED_STATUS_JSON.lock() {
            *g = Some(status_json_from_value(v));
        }
    }
    ok
}

/// Fast in-process governor status JSON for `watch --stream`: returns the
/// snapshot already built in RAM by `write_state` (0 syscalls, 0 JSON parses),
/// falling back to `status_json()` on cold start or CLI invocations.
pub fn status_json_cached() -> String {
    if let Ok(g) = CACHED_STATUS_JSON.lock() {
        if let Some(s) = g.as_ref() {
            return s.clone();
        }
    }
    status_json()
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
type OwnedNice = BTreeMap<String, (i32, i32)>;

fn parse_pid_start_key(k: &str) -> Option<(u32, u64)> {
    let (p, s) = k.split_once(':')?;
    Some((p.parse().ok()?, s.parse().ok()?))
}

fn load_saved_nice_key(v: &Value, key: &str) -> OwnedNice {
    let mut out = BTreeMap::new();
    let Some(obj) = v.get(key).and_then(|x| x.as_object()) else {
        return out;
    };
    for (k, entry) in obj.iter().take(512) {
        if parse_pid_start_key(k).is_none() {
            continue;
        }
        let Some(o) = entry.get("orig").and_then(Value::as_i64).and_then(|x| i32::try_from(x).ok()) else {
            continue;
        };
        let Some(w) = entry.get("wrote").and_then(Value::as_i64).and_then(|x| i32::try_from(x).ok()) else {
            continue;
        };
        if (0..=19).contains(&o) && (0..=19).contains(&w) {
            out.insert(k.clone(), (o, w));
        }
    }
    out
}

fn saved_nice_json(saved: &OwnedNice) -> Value {
    let m: Map = saved
        .iter()
        .map(|(k, (o, w))| (k.clone(), json!({"orig": *o as i64, "wrote": *w as i64})))
        .collect();
    Value::Object(m)
}

fn release_bg_renderer_nice(saved: &OwnedNice) -> (usize, OwnedNice) {
    let mut n = 0;
    let mut rem = BTreeMap::new();
    for (k, &(orig, wrote)) in saved {
        let Some((pid, start)) = parse_pid_start_key(k) else {
            continue;
        };
        let Some((cur_nice, cur_start)) = proc_nice_and_start(pid) else {
            continue;
        };
        if cur_start != start {
            continue;
        }
        // Only restore if the process is still at the exact nice value we wrote
        // (if Chromium already snapped it back to nice 0 on tab focus, drop ownership).
        if cur_nice != wrote {
            continue;
        }
        if crate::sys::set_process_nice(pid, orig) {
            n += 1;
        } else {
            rem.insert(k.clone(), (orig, wrote));
        }
    }
    (n, rem)
}

pub fn release_all() -> usize {
    let v = read_state();
    let saved = load_saved_u64(&v, "saved", "max");
    let saved_cpu = load_saved_u64(&v, "saved_cpu", "100");
    let saved_cpu_idle = load_saved_u64(&v, "saved_cpu_idle", "0");
    let saved_uclamp = load_saved_str(&v, "saved_uclamp", "max");
    let saved_uclamp_min = load_saved_str(&v, "saved_uclamp_min", "0.00");
    let saved_session_tids = load_saved_session_tids(&v);
    let saved_timerslack_tids = load_saved_timerslack_tids(&v);
    let saved_focus_uclamp_tids = load_saved_tids_key(&v, "saved_focus_uclamp_tids", 0);
    let saved_focus_slice_tids = load_saved_slack_key(&v, "saved_focus_slice_tids");
    let saved_bg_renderer_uclamp_tids = load_saved_tids_key(&v, "saved_bg_renderer_uclamp_tids", 1024);
    let saved_bg_renderer_nice = load_saved_nice_key(&v, "saved_bg_renderer_nice");
    let default_slice_ns = crate::sys::get_task_sched_slice(0);
    // memory.low written by an earlier version (the focused-app protection,
    // since removed): still restored so an upgrade leaves nothing behind.
    let saved_low = load_saved_u64(&v, "saved_low", "0");
    let saved_ctrl = load_saved_ctrl(&v);
    let mut lab = PerfLab::load(&v);
    let skip: BTreeSet<String> = marker_units().into_iter().collect();
    let mut rem_saved: Owned = BTreeMap::new();
    let mut rem_cpu: Owned = BTreeMap::new();
    let mut rem_cpu_idle: Owned = BTreeMap::new();
    let mut rem_uclamp: OwnedStr = BTreeMap::new();
    let mut rem_uclamp_min: OwnedStr = BTreeMap::new();
    let mut rem_session_tids: OwnedTids = BTreeMap::new();
    let mut rem_timerslack_tids: OwnedSlack = BTreeMap::new();
    let mut rem_focus_uclamp_tids: OwnedTids = BTreeMap::new();
    let mut rem_focus_slice_tids: OwnedSlack = BTreeMap::new();
    let mut rem_bg_renderer_uclamp_tids: OwnedTids = BTreeMap::new();
    let mut rem_bg_renderer_nice: OwnedNice = BTreeMap::new();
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
    if !saved_focus_uclamp_tids.is_empty() {
        let (restored, rem) = release_session_task_uclamp(&saved_focus_uclamp_tids);
        n += restored;
        rem_focus_uclamp_tids = rem;
    }
    if !saved_focus_slice_tids.is_empty() {
        let (restored, rem) = release_sched_slice_tids(&saved_focus_slice_tids, default_slice_ns);
        n += restored;
        rem_focus_slice_tids = rem;
    }
    if !saved_bg_renderer_uclamp_tids.is_empty() {
        let (restored, rem) = release_task_uclamp_max(&saved_bg_renderer_uclamp_tids);
        n += restored;
        rem_bg_renderer_uclamp_tids = rem;
    }
    if !saved_bg_renderer_nice.is_empty() {
        let (restored, rem) = release_bg_renderer_nice(&saved_bg_renderer_nice);
        n += restored;
        rem_bg_renderer_nice = rem;
    }
    if !lab.is_empty() {
        n += lab.release_all(&mut LiveLab { persist: false });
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
        "saved_focus_uclamp_tids": saved_tids_json(&rem_focus_uclamp_tids),
        "saved_focus_slice_tids": saved_slack_json(&rem_focus_slice_tids),
        "saved_bg_renderer_uclamp_tids": saved_tids_json(&rem_bg_renderer_uclamp_tids),
        "saved_bg_renderer_nice": saved_nice_json(&rem_bg_renderer_nice),
        "saved_ctrl": ctrl_json(&rem_ctrl),
        "limited": Vec::<Value>::new(),
        "napped": Vec::<Value>::new(),
        "events": Vec::<Value>::new(),
        "stall_ms_5m": json!({"some": 0, "full": 0}),
        "nudge": Value::Null,
        "filecache_guard": false,
        "refault_mb_s": 0.0,
        "cpu_busy": false,
        "reclaimed_mb": 0,
        "io_qos_count": 0usize,
        "io_psi_some10": 0.0,
        "frame_guard_active": false,
        "focus_boost_active": lab.saved_power_profile.is_some(),
        "io_delegated": io_delegated(),
        "btrfs_root": btrfs_root(),
        "root_io_sched": crate::sys::read_root_block_io().1,
        "io_max_count": lab.io_max_count(),
        "sched_ext_ops": crate::sys::read_sched_ext_ops(),
        "frame_guard_reason": Value::Null
    });
    lab.write_into(&mut out);
    if !rem_low.is_empty() {
        out["saved_low"] = saved_json(&rem_low);
    }
    let _ = write_state(&out);
    n
}

// ---------- Performance Lab (v0.6) ----------
//
// Four rootless runtime knobs, each one recorded in governor.json with the
// value it replaced BEFORE it is written, and restored on toggle-off, when
// the app gets the focus, when the condition clears, and by `release_all`:
//
// * govIoQos: background scopes hammering the disk (or any disk-active
//   background scope under I/O / memory contention) get the idle I/O class
//   (`io.prio.class` when the io controller is delegated, and ioprio_set(2)
//   on their own-UID processes, keyed by `pid:start` so a reused pid is
//   never touched).
// * govTimerslack: gates the existing timerslack_ns coalescing.
// * govFrameGuard: runtime Hyprland options only (never the user's files):
//   direct scanout while enabled, blur/shadows off while the machine is
//   under load, back 10 s after it calms down.
// * govFocusBoost: focused app weight 500 instead of 300, and on AC power
//   only, `balanced` -> `performance` while the foreground keeps the CPUs
//   busy, back 15 s after it stops (or at once on battery).

/// Focused-app cpu.weight with govFocusBoost on.
pub const CPU_WEIGHT_FOCUS_BOOST: u64 = 500;
/// Sustained disk throughput (bytes/s) that marks a background scope as a disk hog.
pub const IO_HAMMER_BPS: f64 = 4.0 * MIB as f64;
/// Ticks at or above IO_HAMMER_BPS before a scope counts as hammering.
pub const IO_HAMMER_TICKS: u32 = 2;
/// Throughput that makes a background scope worth demoting under contention.
pub const IO_ACTIVE_BPS: f64 = 512.0 * 1024.0;
/// System I/O pressure (`some avg10`, %) that counts as contention.
pub const IO_PSI_QOS: f64 = 2.0;
/// System I/O pressure that arms the frame guard.
pub const IO_PSI_FRAME_GUARD: f64 = 5.0;
/// Desktop/victim I/O pressure at which a background disk writer earns an
/// `io.max` write cap on schedulers without idle-class write isolation
/// (`none`, `kyber`, `mq-deadline`).
pub const IO_PSI_IO_MAX: f64 = 5.0;
/// Severe I/O pressure: cap background writers whatever the scheduler.
pub const IO_PSI_IO_MAX_SEVERE: f64 = 15.0;
/// `io.max` write cap on a background disk hog (32 MiB/s).
pub const IO_MAX_WBPS: u64 = 32 * MIB;
/// Consecutive ticks under IO_PSI_QOS before every `io.max` cap is lifted.
pub const IO_MAX_CALM_TICKS: u32 = 2;
/// Ticks a cap can be held below severe pressure before a probe lift re-checks
/// real contention.
pub const IO_MAX_PROBE_TICKS: u32 = 15;
/// Cooldown ticks after a probe lift (~12 s > PSI avg10's 10 s window) so
/// stale avg10 does not immediately re-cap the writer.
pub const IO_MAX_PROBE_COOLDOWN_TICKS: u32 = 6;
/// Root disk / scheduler are re-read every this many ticks (udev may switch
/// the elevator at runtime).
const BLOCK_REFRESH_TICKS: u32 = 15;
/// Frame guard: GPU busy (%) held for FG_GPU_TICKS ticks arms it.
pub const FG_GPU_BUSY_PCT: f64 = 80.0;
pub const FG_GPU_TICKS: u32 = 2;
/// Frame guard: total CPU utilisation (%) held for FG_CPU_TICKS ticks arms it.
pub const FG_CPU_PCT: f64 = 85.0;
pub const FG_CPU_TICKS: u32 = 3;
/// Own-UID processes demoted per scope, and in total.
pub const IOPRIO_PIDS_PER_SCOPE: usize = 32;
const IOPRIO_PIDS_MAX: usize = 1024;
/// Calm needed before blur/shadows come back.
pub const FRAME_GUARD_CALM: Duration = Duration::from_secs(10);
/// Time without foreground CPU load before the power profile comes back.
pub const FOCUS_BOOST_IDLE: Duration = Duration::from_secs(15);
/// `powerprofilesctl get` is a Python start-up: asked at most this often.
const POWER_RECHECK: Duration = Duration::from_secs(30);
const POWERPROFILESCTL: &str = "/usr/bin/powerprofilesctl";

pub const HYPR_DIRECT_SCANOUT: &str = "render:direct_scanout";
pub const HYPR_BLUR: &str = "decoration:blur:enabled";
pub const HYPR_SHADOW: &str = "decoration:shadow:enabled";

/// The only Hyprland options the frame guard touches: (key, bool-typed,
/// value we hold while it is ours).
const HYPR_KEYS: &[(&str, bool, i64)] = &[
    (HYPR_DIRECT_SCANOUT, false, 1),
    (HYPR_BLUR, true, 0),
    (HYPR_SHADOW, true, 0),
];

fn hypr_spec(key: &str) -> Option<(bool, i64)> {
    HYPR_KEYS.iter().find(|(k, _, _)| *k == key).map(|(_, b, w)| (*b, *w))
}

/// Range check of a saved original (direct_scanout is 0..=2, the rest bools).
fn hypr_orig_ok(key: &str, v: i64) -> bool {
    match hypr_spec(key) {
        Some((true, _)) => v == 0 || v == 1,
        Some((false, _)) => (0..=2).contains(&v),
        None => false,
    }
}

/// Runtime Lua for one option (`render:direct_scanout` ->
/// `hl.config({ render = { direct_scanout = 1 } })`), built from the fixed
/// key table and an int only.
pub fn hypr_lua(key: &str, v: i64) -> Option<String> {
    let (is_bool, _) = hypr_spec(key)?;
    let val = if is_bool {
        (if v != 0 { "true" } else { "false" }).to_string()
    } else {
        v.clamp(0, 2).to_string()
    };
    let parts: Vec<&str> = key.split(':').collect();
    let (last, path) = parts.split_last()?;
    let mut s = String::from("hl.config({ ");
    for p in path {
        s.push_str(p);
        s.push_str(" = { ");
    }
    s.push_str(&format!("{last} = {val}"));
    for _ in path {
        s.push_str(" }");
    }
    s.push_str(" })");
    Some(s)
}

/// Valid `io.prio.class` policies (Linux 5.14+ blk-ioprio).
const IO_PRIO_CLASSES: &[&str] = &["no-change", "none-to-rt", "promote-to-rt", "restrict-to-be", "idle"];

/// The four Performance Lab switches (prefs.json, validated as bools).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LabPrefs {
    pub io_qos: bool,
    pub timerslack: bool,
    pub frame_guard: bool,
    pub focus_boost: bool,
}

impl LabPrefs {
    pub const DEFAULT: LabPrefs = LabPrefs { io_qos: true, timerslack: true, frame_guard: false, focus_boost: false };

    pub fn current() -> LabPrefs {
        let on = |k: &str, d: bool| pref_num(k, if d { 1.0 } else { 0.0 }) > 0.0;
        let d = LabPrefs::DEFAULT;
        LabPrefs {
            io_qos: on("govIoQos", d.io_qos),
            timerslack: on("govTimerslack", d.timerslack),
            frame_guard: on("govFrameGuard", d.frame_guard),
            focus_boost: on("govFocusBoost", d.focus_boost),
        }
    }
}

/// Focused-app weight: 500 with govFocusBoost, 300 otherwise.
pub fn focus_weight(boost: bool) -> u64 {
    if boost {
        CPU_WEIGHT_FOCUS_BOOST
    } else {
        CPU_WEIGHT_FOREGROUND
    }
}

/// `rbytes + wbytes` summed over every device line of a cgroup `io.stat`
/// (None when no line carries them).
pub fn parse_io_stat_bytes(text: &str) -> Option<u64> {
    let mut total: Option<u64> = None;
    for line in text.lines() {
        for tok in line.split_whitespace().skip(1) {
            let n = tok
                .strip_prefix("rbytes=")
                .or_else(|| tok.strip_prefix("wbytes="))
                .and_then(|v| v.parse::<u64>().ok());
            if let Some(n) = n {
                total = Some(total.unwrap_or(0).saturating_add(n));
            }
        }
    }
    total
}

/// `read_bytes + write_bytes` of a `/proc/<pid>/io` (bytes that really hit
/// the block layer, not the page cache).
pub fn parse_proc_io_bytes(text: &str) -> Option<u64> {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    let r = field("read_bytes:");
    let w = field("write_bytes:");
    if r.is_none() && w.is_none() {
        return None;
    }
    Some(r.unwrap_or(0).saturating_add(w.unwrap_or(0)))
}

/// `wbytes` summed over every device line of a cgroup `io.stat`.
pub fn parse_io_stat_wbytes(text: &str) -> Option<u64> {
    let mut total: Option<u64> = None;
    for line in text.lines() {
        for tok in line.split_whitespace().skip(1) {
            if let Some(n) = tok.strip_prefix("wbytes=").and_then(|v| v.parse::<u64>().ok()) {
                total = Some(total.unwrap_or(0).saturating_add(n));
            }
        }
    }
    total
}

/// `write_bytes` of a `/proc/<pid>/io`.
pub fn parse_proc_io_wbytes(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("write_bytes:"))
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// The `wbps=` value of `dev`'s line in a cgroup `io.max` text (`max` or a
/// number); None when the device has no line (no limit at all).
pub fn io_max_wbps(text: &str, dev: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        if it.next()? != dev {
            return None;
        }
        it.find_map(|t| t.strip_prefix("wbps=")).map(str::to_string)
    })
}

/// The `io.max` line we write to cap a scope, and the one that lifts it.
pub fn io_max_cap_line(dev: &str) -> String {
    format!("{dev} wbps={IO_MAX_WBPS}")
}

pub fn io_max_release_line(dev: &str) -> String {
    format!("{dev} wbps=max")
}

/// Whether a background disk writer (already an I/O QoS target) gets the
/// `io.max` write cap this tick. `none` and `kyber` do not implement
/// `IOPRIO_CLASS_IDLE` at all, and `mq-deadline` (Apple Silicon ANS NVMe) does
/// not isolate buffered writeback from `kworker` flush threads; only `bfq`
/// enforces idle-class write throttling reliably. So on `none`/`kyber`/
/// `mq-deadline` a sustained writer is capped once the disk is contended
/// (I/O pressure >= 5%, or memory pressure with I/O pressure >= 2%); on `bfq`
/// only under severe I/O pressure (>= 15%). Both triggers need I/O pressure >=
/// IO_PSI_QOS, the level under which `io_max_calm_tick` lifts the caps, so the
/// two never fight.
pub fn io_max_want(sched: &str, io_psi: f64, level: Level, writes_hot: bool) -> bool {
    if !writes_hot {
        return false;
    }
    if io_psi >= IO_PSI_IO_MAX_SEVERE {
        return true;
    }
    matches!(sched, "none" | "kyber" | "mq-deadline")
        && (io_psi >= IO_PSI_IO_MAX || (level != Level::Calm && io_psi >= IO_PSI_QOS))
}

/// Highest `utilN` (%) of an Asahi AGX `agx_stats` text.
pub fn parse_agx_util_pct(text: &str) -> Option<f64> {
    let mut best: Option<f64> = None;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else { continue };
        if matches!(k, "util1" | "util2" | "util3" | "util4") {
            if let Some(u) = v.parse::<f64>().ok().filter(|u| u.is_finite()) {
                let u = u.clamp(0.0, 100.0);
                best = Some(best.map_or(u, |b: f64| b.max(u)));
            }
        }
    }
    best
}

/// True when the root disk's blk-mq I/O scheduler honors `IOPRIO_CLASS_IDLE`
/// (`bfq` and `mq-deadline` since Linux 5.14). `none` and `kyber` ignore I/O
/// priority classes, so writing `io.prio.class` / `ioprio_set` there only adds
/// persist/restore churn with no scheduling effect.
pub fn io_prio_supported(sched: &str) -> bool {
    matches!(sched, "bfq" | "mq-deadline")
}

/// Filesystem-aware `io.max` gate: on Btrfs, throttling a background writer
/// below severe pressure can stall foreground `fsync`/transaction commits behind
/// the capped cgroup's dirty extents, so only engage at `IO_PSI_IO_MAX_SEVERE`.
pub fn io_max_want_fs(sched: &str, btrfs_root: bool, io_psi: f64, level: Level, writes_hot: bool) -> bool {
    if !writes_hot {
        return false;
    }
    if btrfs_root {
        return io_psi >= IO_PSI_IO_MAX_SEVERE;
    }
    io_max_want(sched, io_psi, level, writes_hot)
}

/// Busiest GPU (%) from cheap sysfs counters: Asahi `agx_stats`, amdgpu /
/// others' `gpu_busy_percent`. None when no GPU exposes one.
/// Checks `power/runtime_status` first so runtime-suspended hybrid dGPUs
/// never wake from PCI D3cold.
fn gpu_busy_pct() -> Option<f64> {
    let rd = fs::read_dir("/sys/class/drm").ok()?;
    let mut best: Option<f64> = None;
    for e in rd.flatten().take(64) {
        let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
        let Some(num) = name.strip_prefix("card") else { continue };
        if num.is_empty() || !num.bytes().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let dev = format!("/sys/class/drm/{name}/device");
        if crate::gpu::pci_is_suspended(std::path::Path::new(&dev)) {
            continue;
        }
        let pct = crate::read_capped(&format!("{dev}/agx_stats"), 8192)
            .and_then(|t| parse_agx_util_pct(&t))
            .or_else(|| {
                read_trim(&format!("{dev}/gpu_busy_percent"))
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|u| u.is_finite())
                    .map(|u| u.clamp(0.0, 100.0))
            });
        if let Some(p) = pct {
            best = Some(best.map_or(p, |b: f64| b.max(p)));
        }
    }
    best
}

/// Total CPU utilisation (%) between two `(busy, all)` jiffy readings.
pub fn cpu_util_pct(prev: (u64, u64), cur: (u64, u64)) -> Option<f64> {
    let all = cur.1.checked_sub(prev.1).filter(|d| *d > 0)?;
    let busy = cur.0.saturating_sub(prev.0).min(all);
    Some(busy as f64 * 100.0 / all as f64)
}

/// Sustained GPU / CPU load for the frame guard (consecutive-tick streaks).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FgLoad {
    pub gpu_ticks: u32,
    pub cpu_ticks: u32,
    pub gpu_pct: f64,
    pub cpu_pct: f64,
}

impl FgLoad {
    /// One reading per tick (None = not available: the streak ends).
    pub fn observe(&mut self, gpu_pct: Option<f64>, cpu_pct: Option<f64>) {
        self.gpu_pct = gpu_pct.unwrap_or(0.0);
        self.cpu_pct = cpu_pct.unwrap_or(0.0);
        self.gpu_ticks = if self.gpu_pct >= FG_GPU_BUSY_PCT { self.gpu_ticks.saturating_add(1) } else { 0 };
        self.cpu_ticks = if self.cpu_pct >= FG_CPU_PCT { self.cpu_ticks.saturating_add(1) } else { 0 };
    }

    /// `"gpu 86%"` / `"cpu 91%"` once a streak is long enough.
    pub fn trigger(&self) -> Option<String> {
        if self.gpu_ticks >= FG_GPU_TICKS {
            Some(format!("gpu {:.0}%", self.gpu_pct))
        } else if self.cpu_ticks >= FG_CPU_TICKS {
            Some(format!("cpu {:.0}%", self.cpu_pct))
        } else {
            None
        }
    }

    /// Neither the GPU nor the CPU is over its threshold right now.
    pub fn quiet(&self) -> bool {
        self.gpu_ticks == 0 && self.cpu_ticks == 0
    }

    pub fn reset(&mut self) {
        *self = FgLoad::default();
    }
}

pub fn round2(x: f64) -> f64 {
    if x.is_finite() {
        (x * 100.0).round() / 100.0
    } else {
        0.0
    }
}

/// System I/O pressure `some avg10` (2 decimals) of a `/proc/pressure/io` text.
pub fn parse_io_psi_some10(text: &str) -> f64 {
    round2(psi_some_avg10(text).unwrap_or(0.0).clamp(0.0, 100.0))
}

fn io_psi_some10() -> f64 {
    read_trim("/proc/pressure/io").map(|s| parse_io_psi_some10(&s)).unwrap_or(0.0)
}

/// Read `io.pressure` (`some avg10`, %) for a cgroup, or None if unavailable.
fn read_cg_io_psi(rel: &str) -> Option<f64> {
    if !rel.starts_with('/') || rel.contains("..") || rel.contains('\0') {
        return None;
    }
    read_trim(&format!("{CGROOT}{rel}/io.pressure")).and_then(|s| psi_some_avg10(&s))
}

/// Contention experienced by desktop victims (`session.slice` + focused app),
/// excluding a solitary background writer's own dirty-page iowait. Falls back
/// to system-wide `sys_psi` only if neither cgroup `io.pressure` is readable.
pub fn victim_io_psi(session_psi: Option<f64>, focus_psi: Option<f64>, sys_psi: f64) -> f64 {
    match (session_psi, focus_psi) {
        (Some(s), Some(f)) => s.max(f),
        (Some(s), None) => s,
        (None, Some(f)) => f,
        (None, None) => sys_psi,
    }
}

/// The filesystem type mounted at `/` (the last mount wins, like the kernel).
pub fn root_fstype(mounts: &str) -> Option<String> {
    mounts
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let _dev = it.next()?;
            let mnt = it.next()?;
            let fs = it.next()?;
            (mnt == "/").then(|| fs.to_string())
        })
        .last()
}

fn btrfs_root() -> bool {
    // /proc/mounts is a symlink (the safe reader never follows one).
    crate::read_capped("/proc/self/mounts", 256 * 1024)
        .and_then(|m| root_fstype(&m))
        .is_some_and(|f| f == "btrfs")
}

/// The io controller is available to our delegated subtree.
fn io_delegated() -> bool {
    has_controller(&user_root(), "cgroup.controllers", "io")
}

/// One `/sys/class/power_supply` entry: (type, scope, online).
pub type Supply = (String, Option<String>, Option<u8>);

/// On AC power: a system (non-`Device`) Mains/USB supply is online, or the
/// machine has no system battery at all (a desktop). A laptop whose adapter
/// state cannot be read counts as on battery.
pub fn on_ac_from(supplies: &[Supply]) -> bool {
    let system = |s: &Supply| s.1.as_deref() != Some("Device");
    if supplies
        .iter()
        .any(|s| system(s) && (s.0 == "Mains" || s.0.starts_with("USB")) && s.2 == Some(1))
    {
        return true;
    }
    !supplies.iter().any(|s| system(s) && s.0 == "Battery")
}

fn power_supplies() -> Vec<Supply> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/class/power_supply") else {
        return out;
    };
    for e in rd.flatten().take(32) {
        let dir = e.path();
        let Some(dir) = dir.to_str() else { continue };
        let Some(kind) = read_trim(&format!("{dir}/type")) else { continue };
        let scope = read_trim(&format!("{dir}/scope"));
        let online = read_trim(&format!("{dir}/online")).and_then(|s| s.parse::<u8>().ok());
        out.push((kind, scope, online));
    }
    out
}

/// Bytes moved since the previous sample, over the keys present in both
/// (key 0 = the whole cgroup from io.stat, other keys = pids): a pid that
/// came or went, or a counter that went backwards, contributes nothing.
pub fn io_delta_bytes(prev: &BTreeMap<u32, u64>, cur: &BTreeMap<u32, u64>) -> u64 {
    cur.iter()
        .filter_map(|(k, c)| prev.get(k).map(|p| c.saturating_sub(*p)))
        .fold(0u64, |a, b| a.saturating_add(b))
}

/// Per-scope disk throughput tracker.
#[derive(Clone, Debug, Default)]
pub struct IoTrack {
    last: Option<(Instant, BTreeMap<u32, u64>)>,
    pub rate_bps: f64,
    pub hot_ticks: u32,
    wlast: Option<(Instant, BTreeMap<u32, u64>)>,
    /// Write-only throughput (what an `io.max` wbps cap acts on).
    pub wrate_bps: f64,
    pub whot_ticks: u32,
}

impl IoTrack {
    pub fn observe(&mut self, sample: BTreeMap<u32, u64>, now: Instant) {
        if let Some((at, prev)) = &self.last {
            let dt = now.duration_since(*at).as_secs_f64();
            if dt >= 0.2 {
                self.rate_bps = io_delta_bytes(prev, &sample) as f64 / dt;
                if self.rate_bps >= IO_HAMMER_BPS {
                    self.hot_ticks = self.hot_ticks.saturating_add(1);
                } else {
                    self.hot_ticks = 0;
                }
            } else {
                return; // too close to the last reading to be a rate
            }
        }
        self.last = Some((now, sample));
    }

    pub fn hammering(&self) -> bool {
        self.hot_ticks >= IO_HAMMER_TICKS
    }

    /// Same as `observe`, for write bytes only.
    pub fn observe_writes(&mut self, sample: BTreeMap<u32, u64>, now: Instant) {
        if let Some((at, prev)) = &self.wlast {
            let dt = now.duration_since(*at).as_secs_f64();
            if dt < 0.2 {
                return;
            }
            self.wrate_bps = io_delta_bytes(prev, &sample) as f64 / dt;
            if self.wrate_bps >= IO_HAMMER_BPS {
                self.whot_ticks = self.whot_ticks.saturating_add(1);
            } else {
                self.whot_ticks = 0;
            }
        }
        self.wlast = Some((now, sample));
    }

    /// Writing >= IO_HAMMER_BPS for IO_HAMMER_TICKS ticks.
    pub fn writes_hammering(&self) -> bool {
        self.whot_ticks >= IO_HAMMER_TICKS
    }
}

/// Own-UID processes of a scope, the biggest first, at most `cap`.
fn own_pids(pids: &[u64], cap: usize) -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;
    let uid = crate::sys::uid();
    let mut own: Vec<u32> = pids
        .iter()
        .filter_map(|p| u32::try_from(*p).ok())
        .filter(|p| *p > 0 && fs::metadata(format!("/proc/{p}")).is_ok_and(|m| m.uid() == uid))
        .collect();
    if own.len() > cap {
        own.sort_by_key(|p| std::cmp::Reverse(crate::rss_kb(*p as u64)));
        own.truncate(cap);
    }
    own
}

/// Disk counters of a scope: io.stat when the io controller is on there,
/// else `/proc/<pid>/io` of its own-UID processes (resolved into `own`,
/// reused for ioprio when the scope becomes a target).
/// Returns (read + write bytes, write bytes), keyed alike.
fn io_sample(rel: &str, pids: &[u64], own: &mut Option<Vec<u32>>) -> (BTreeMap<u32, u64>, BTreeMap<u32, u64>) {
    let mut m = BTreeMap::new();
    let mut w = BTreeMap::new();
    if let Some(st) = read_trim(&format!("{CGROOT}{rel}/io.stat")) {
        if let Some(n) = parse_io_stat_bytes(&st) {
            m.insert(0, n);
            w.insert(0, parse_io_stat_wbytes(&st).unwrap_or(0));
            return (m, w);
        }
    }
    for &p in own.get_or_insert_with(|| own_pids(pids, IOPRIO_PIDS_PER_SCOPE)).iter() {
        if let Some(t) = crate::read_capped(&format!("/proc/{p}/io"), 4096) {
            if let Some(n) = parse_proc_io_bytes(&t) {
                m.insert(p, n);
                w.insert(p, parse_proc_io_wbytes(&t).unwrap_or(0));
            }
        }
    }
    (m, w)
}

/// What the governor knows about one scope, for `io_qos_want`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoFacts {
    /// The scope or its app holds the focus.
    pub focused: bool,
    /// Session, our own daemon, protected comms, `pin` rules, terminals/audio.
    pub protected: bool,
    /// Its app has a window on screen.
    pub visible: bool,
    /// Some other app holds the focus.
    pub other_focused: bool,
    /// >= IO_HAMMER_BPS for IO_HAMMER_TICKS ticks.
    pub hammering: bool,
    /// >= IO_ACTIVE_BPS now.
    pub active: bool,
    /// Already demoted by us.
    pub held: bool,
}

/// Whether a scope should run in the idle I/O class this tick. Never the
/// focused app nor a protected scope. A disk hog is demoted while another
/// app has the focus; under contention (I/O pressure or memory level) any
/// disk-active background scope with no window on screen is. Once demoted it
/// stays so until it stops hammering AND the system is calm again.
pub fn io_qos_want(on: bool, f: IoFacts, io_psi: f64, level: Level) -> bool {
    if !on || f.focused || f.protected {
        return false;
    }
    if f.hammering && (f.other_focused || f.held) {
        return true;
    }
    let contention = io_psi >= IO_PSI_QOS || level != Level::Calm;
    contention && !f.visible && (f.active || f.held)
}

/// One scope the I/O QoS wants demoted this tick.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IoTarget {
    pub pids: Vec<u32>,
    pub label: String,
    pub reason: String,
    pub mb_s: u64,
    /// Root disk `major:minor` to cap with `io.max` (see `io_max_want`).
    pub io_max: Option<String>,
    /// Explain reason of the cap (`"none io psi 17%"`).
    pub io_max_reason: String,
    /// True when the root disk scheduler ignores `IOPRIO_CLASS_IDLE` (`none`/`kyber`).
    pub skip_ioprio: bool,
}

/// Where the Performance Lab reads and writes; faked in tests.
pub trait LabBackend {
    fn io_prio_class_get(&mut self, rel: &str) -> Option<String>;
    fn io_prio_class_set(&mut self, rel: &str, v: &str) -> bool;
    /// The scope's whole `io.max` text (None: no such file / no io controller).
    fn io_max_get(&mut self, rel: &str) -> Option<String>;
    fn io_max_set(&mut self, rel: &str, line: &str) -> bool;
    fn ioprio_get(&mut self, pid: u32) -> Option<i32>;
    fn ioprio_set(&mut self, pid: u32, v: i32) -> bool;
    fn start_time(&mut self, pid: u32) -> Option<u64>;
    fn hypr_get(&mut self, key: &str) -> Option<i64>;
    fn hypr_set(&mut self, key: &str, v: i64) -> bool;
    fn hypr_sig(&mut self) -> Option<String>;
    fn power_get(&mut self) -> Option<String>;
    fn power_set(&mut self, profile: &str) -> bool;
    /// Persist/clear the pre-boost power profile across reboots (disk state).
    fn power_persist_orig(&mut self, _orig: Option<&str>) {}
    fn on_ac(&mut self) -> bool;
    /// `name` is listed in `rel`'s `file` (`cgroup.controllers` or
    /// `cgroup.subtree_control`); `rel` may be `user@<uid>.service` itself.
    fn cg_has_ctrl(&mut self, rel: &str, file: &str, name: &str) -> bool;
    /// Write `+io` / `-io` to `rel`'s `cgroup.subtree_control` (Err: errno).
    fn io_subtree_set(&mut self, rel: &str, v: &str) -> Result<(), i32>;
    /// Record ownership (governor.json) before a write: false = do not write.
    fn persist(&mut self, lab: &PerfLab) -> bool;
}

/// The real system. `persist: false` inside `release_all`, which writes the
/// remaining state itself once at the end.
pub struct LiveLab {
    pub persist: bool,
}

impl LabBackend for LiveLab {
    fn io_prio_class_get(&mut self, rel: &str) -> Option<String> {
        if !crate::cg_path_ok(rel) {
            return None;
        }
        read_trim(&format!("{CGROOT}{rel}/io.prio.class")).filter(|s| IO_PRIO_CLASSES.contains(&s.as_str()))
    }
    fn io_prio_class_set(&mut self, rel: &str, v: &str) -> bool {
        IO_PRIO_CLASSES.contains(&v) && cg_write(rel, "io.prio.class", v)
    }
    fn io_max_get(&mut self, rel: &str) -> Option<String> {
        if !crate::cg_path_ok(rel) {
            return None;
        }
        crate::read_capped(&format!("{CGROOT}{rel}/io.max"), 16 * 1024)
    }
    fn io_max_set(&mut self, rel: &str, line: &str) -> bool {
        // Only the two lines we ever write: `<maj:min> wbps=<cap|max>`.
        let ok = line.split_once(' ').is_some_and(|(dev, v)| {
            crate::sys::valid_maj_min(dev) && (v == "wbps=max" || v == format!("wbps={IO_MAX_WBPS}"))
        });
        ok && cg_write(rel, "io.max", line)
    }
    fn ioprio_get(&mut self, pid: u32) -> Option<i32> {
        if pid == 0 {
            return None;
        }
        crate::sys::ioprio_get(pid)
    }
    fn ioprio_set(&mut self, pid: u32, v: i32) -> bool {
        pid != 0 && crate::sys::ioprio_set(pid, v)
    }
    fn start_time(&mut self, pid: u32) -> Option<u64> {
        thread_start_time(pid, pid)
    }
    fn hypr_get(&mut self, key: &str) -> Option<i64> {
        match hypr_spec(key)? {
            (true, _) => crate::hypr::get_option_bool(key).map(i64::from),
            (false, _) => crate::hypr::get_option_int(key),
        }
    }
    fn hypr_set(&mut self, key: &str, v: i64) -> bool {
        let Some(lua) = hypr_lua(key, v) else {
            return false;
        };
        // Lua-config Hyprland (0.55+) answers `eval`; older builds only know
        // `keyword`. Both are runtime-only: nothing is written to any file.
        crate::hypr::eval(&lua)
            || (crate::hypr::valid_option(key)
                && crate::hypr::request_capped(&format!("keyword {key} {v}"), 4096)
                    .is_some_and(|r| r.trim() == "ok"))
    }
    fn hypr_sig(&mut self) -> Option<String> {
        crate::hypr::instance_signature()
    }
    fn power_get(&mut self) -> Option<String> {
        crate::run_capture(POWERPROFILESCTL, &["get"], 3000, 256)
            .map(|s| s.trim().to_string())
            .filter(|s| matches!(s.as_str(), "balanced" | "performance" | "power-saver"))
    }
    fn power_set(&mut self, profile: &str) -> bool {
        matches!(profile, "balanced" | "performance" | "power-saver")
            && crate::run_capture(POWERPROFILESCTL, &["set", profile], 5000, 256).is_some()
    }
    fn power_persist_orig(&mut self, orig: Option<&str>) {
        match orig {
            Some(p) => write_persistent_power_orig(p),
            None => clear_persistent_power_orig(),
        }
    }
    fn on_ac(&mut self) -> bool {
        on_ac_from(&power_supplies())
    }
    fn cg_has_ctrl(&mut self, rel: &str, file: &str, name: &str) -> bool {
        io_ctrl_path_ok(rel)
            && matches!(file, "cgroup.controllers" | "cgroup.subtree_control")
            && has_controller(rel, file, name)
    }
    fn io_subtree_set(&mut self, rel: &str, v: &str) -> Result<(), i32> {
        if !io_ctrl_path_ok(rel) || !matches!(v, "+io" | "-io") {
            return Err(EINVAL);
        }
        crate::safefs::write_kernel_io(&format!("{CGROOT}{rel}/cgroup.subtree_control"), v)
            .map_err(|e| e.raw_os_error().unwrap_or(EIO))
    }
    fn persist(&mut self, lab: &PerfLab) -> bool {
        if !self.persist {
            return true;
        }
        let mut v = read_state();
        lab.write_into(&mut v);
        write_state(&v)
    }
}

const POWER_ORIG_FILE: &str = "focus-boost-orig";

fn read_persistent_power_orig() -> Option<String> {
    let dir = crate::safefs::state().ok()?;
    let s = dir.read_string(POWER_ORIG_FILE)?;
    let t = s.trim();
    matches!(t, "balanced" | "power-saver").then(|| t.to_string())
}

fn write_persistent_power_orig(orig: &str) {
    if !matches!(orig, "balanced" | "power-saver") {
        return;
    }
    if let Ok(dir) = crate::safefs::state() {
        let _ = dir.write_atomic(POWER_ORIG_FILE, orig.as_bytes());
    }
}

fn clear_persistent_power_orig() {
    if let Ok(dir) = crate::safefs::state() {
        let _ = dir.remove(POWER_ORIG_FILE);
    }
}

const ENOENT: i32 = 2;
const EIO: i32 = 5;
const EBUSY: i32 = 16;
const EINVAL: i32 = 22;

/// A cgroup whose `cgroup.subtree_control` the io controller propagation may
/// write: one of ours, or `user@<uid>.service` itself (the delegation root).
fn io_ctrl_path_ok(rel: &str) -> bool {
    rel == user_root() || crate::cg_path_ok(rel)
}

/// Where `+io` has to be switched on for the leaf `scope` to get `io.max` /
/// `io.prio.class`: `user@<uid>.service` down to the scope's parent slice
/// (`user@<uid>.service` -> `app.slice` -> `app-graphical.slice`), top-down.
/// Empty for anything not under `app.slice`.
pub fn io_ctrl_chain(root: &str, scope: &str) -> Vec<String> {
    let app = format!("{root}/app.slice");
    if !scope.starts_with(&format!("{app}/")) || scope.contains('\0') {
        return Vec::new();
    }
    let rest = &scope[root.len()..];
    if rest.split('/').skip(1).any(|c| c.is_empty() || c == "." || c == "..") {
        return Vec::new();
    }
    let parent = parent_of(scope);
    let mut out = vec![root.to_string()];
    let mut cur = root.to_string();
    for comp in parent[root.len() + 1..].split('/') {
        cur = format!("{cur}/{comp}");
        out.push(cur.clone());
    }
    out
}

/// Cgroups whose io controller we switched on, from governor.json (missing
/// key: none, so older files load unchanged).
fn load_saved_io_ctrl(v: &Value) -> BTreeSet<String> {
    v.get("saved_io_ctrl")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .take(256)
                .filter_map(Value::as_str)
                .filter(|k| io_ctrl_path_ok(k))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_pid_key(k: &str) -> Option<(u32, u64)> {
    let (p, s) = k.split_once(':')?;
    let pid = p.parse::<u32>().ok().filter(|p| *p > 0)?;
    let start = s.parse::<u64>().ok()?;
    Some((pid, start))
}

/// Owned state of the Performance Lab knobs (persisted in governor.json).
#[derive(Clone, Debug, Default)]
pub struct PerfLab {
    /// cgroup -> (io.prio.class before us, value we wrote).
    pub saved_io_prio: BTreeMap<String, (String, String)>,
    /// `"pid:start"` -> (ioprio before us, ioprio we wrote).
    pub saved_ioprio_pids: BTreeMap<String, (i32, i32)>,
    /// Hyprland option -> its value before us.
    pub saved_hypr_opts: BTreeMap<String, i64>,
    /// Compositor instance the saved options belong to.
    pub hypr_sig: Option<String>,
    /// Power profile before the focus boost (only ever `balanced`).
    pub saved_power_profile: Option<String>,
    pub frame_guard_active: bool,
    pub focus_boost_active: bool,
    /// cgroup -> root disk `major:minor` we capped through `io.max` (lifted
    /// with `<maj:min> wbps=max`).
    pub saved_io_max: BTreeMap<String, String>,
    /// Why the frame guard is on (`"gpu 86%"`, `"io psi 17%"`, `"critical"`).
    pub frame_guard_reason: Option<String>,
    /// Cgroups whose `cgroup.subtree_control` we gave `+io` (switched back
    /// off with `-io`, deepest first; never one that had `io` before us).
    pub saved_io_ctrl: BTreeSet<String>,
    /// Cgroups where `+io` was refused (not retried until a release).
    io_ctrl_failed: BTreeSet<String>,
    /// Scopes in the idle I/O class (in memory: for the count and on_focus).
    io_scopes: BTreeSet<String>,
    io_scope_keys: BTreeMap<String, BTreeSet<String>>,
    ioprio_failed: BTreeSet<String>,
    io_prio_failed: BTreeSet<String>,
    /// Scopes whose io.max is unavailable or someone else's (not retried).
    io_max_failed: BTreeSet<String>,
    /// Consecutive ticks under IO_PSI_QOS while some io.max cap is held.
    io_calm_ticks: u32,
    /// Consecutive ticks any io.max cap has been held (periodic probe prevents
    /// moderate lingering PSI from holding a cap indefinitely).
    io_hold_ticks: u32,
    /// Post-probe cooldown ticks (> PSI avg10 window) before non-severe re-cap.
    io_probe_cooldown: u32,
    fg_calm_since: Option<Instant>,
    fb_idle_since: Option<Instant>,
    power_checked: Option<Instant>,
}

impl PerfLab {
    /// Re-validated from governor.json: anything malformed is dropped.
    pub fn load(v: &Value) -> PerfLab {
        let mut lab = PerfLab::default();
        if let Some(m) = v.get("saved_io_prio").and_then(Value::as_object) {
            for (k, e) in m.iter().take(1024) {
                if !crate::cg_path_ok(k) {
                    continue;
                }
                let orig = e.get("orig").and_then(Value::as_str).filter(|o| IO_PRIO_CLASSES.contains(o));
                let wrote = e.get("wrote").and_then(Value::as_str).filter(|o| IO_PRIO_CLASSES.contains(o));
                if let (Some(o), Some(w)) = (orig, wrote) {
                    lab.saved_io_prio.insert(k.clone(), (o.to_string(), w.to_string()));
                }
            }
        }
        if let Some(m) = v.get("saved_ioprio_pids").and_then(Value::as_object) {
            for (k, e) in m.iter().take(IOPRIO_PIDS_MAX) {
                if parse_pid_key(k).is_none() {
                    continue;
                }
                let get = |n: &str| {
                    e.get(n)
                        .and_then(Value::as_i64)
                        .and_then(|x| i32::try_from(x).ok())
                        .filter(|x| crate::sys::ioprio_valid_unprivileged(*x))
                };
                if let (Some(o), Some(w)) = (get("orig"), get("wrote")) {
                    lab.saved_ioprio_pids.insert(k.clone(), (o, w));
                }
            }
        }
        if let Some(m) = v.get("saved_hypr_opts").and_then(Value::as_object) {
            for (k, e) in m {
                let raw = e.as_i64().or_else(|| {
                    e.get("orig").and_then(|o| {
                        o.as_i64()
                            .or_else(|| o.as_str().and_then(|s| s.parse::<i64>().ok()))
                    })
                });
                if let Some(o) = raw.filter(|o| hypr_orig_ok(k, *o)) {
                    lab.saved_hypr_opts.insert(k.clone(), o);
                }
            }
        }
        if let Some(m) = v.get("saved_io_max").and_then(Value::as_object) {
            for (k, e) in m.iter().take(1024) {
                if let Some(d) = e.as_str().filter(|d| crate::cg_path_ok(k) && crate::sys::valid_maj_min(d)) {
                    lab.saved_io_max.insert(k.clone(), d.to_string());
                }
            }
        }
        lab.saved_io_ctrl = load_saved_io_ctrl(v);
        lab.hypr_sig = v
            .get("saved_hypr_sig")
            .and_then(Value::as_str)
            .filter(|s| crate::hypr::valid_signature(s))
            .map(str::to_string);
        lab.saved_power_profile = v
            .get("saved_power_profile")
            .and_then(|p| p.as_str().or_else(|| p.get("orig").and_then(Value::as_str)))
            .filter(|p| matches!(*p, "balanced" | "power-saver"))
            .map(str::to_string)
            .or_else(|| {
                if v.get("saved_power_profile").is_none_or(Value::is_null) {
                    read_persistent_power_orig()
                } else {
                    None
                }
            });
        lab.frame_guard_active = false;
        lab.focus_boost_active = lab.saved_power_profile.is_some();
        lab
    }

    /// Ownership fields into a governor.json object.
    pub fn write_into(&self, v: &mut Value) {
        let io: Map = self
            .saved_io_prio
            .iter()
            .map(|(k, (o, w))| (k.clone(), json!({"orig": o, "wrote": w})))
            .collect();
        let pids: Map = self
            .saved_ioprio_pids
            .iter()
            .map(|(k, (o, w))| (k.clone(), json!({"orig": *o, "wrote": *w})))
            .collect();
        let hypr: Map = self.saved_hypr_opts.iter().map(|(k, o)| (k.clone(), Value::from(*o))).collect();
        v["saved_io_prio"] = Value::Object(io);
        v["saved_ioprio_pids"] = Value::Object(pids);
        v["saved_hypr_opts"] = Value::Object(hypr);
        let iomax: Map = self.saved_io_max.iter().map(|(k, d)| (k.clone(), Value::from(d.as_str()))).collect();
        v["saved_io_max"] = Value::Object(iomax);
        v["saved_io_ctrl"] = ctrl_json(&self.saved_io_ctrl);
        v["saved_hypr_sig"] = Value::from(self.hypr_sig.clone());
        v["saved_power_profile"] = Value::from(self.saved_power_profile.clone());
    }

    pub fn is_empty(&self) -> bool {
        self.saved_io_prio.is_empty()
            && self.saved_ioprio_pids.is_empty()
            && self.saved_hypr_opts.is_empty()
            && self.saved_power_profile.is_none()
            && self.saved_io_max.is_empty()
            && self.saved_io_ctrl.is_empty()
    }

    pub fn io_qos_count(&self) -> usize {
        self.io_scopes.len()
    }

    pub fn io_held(&self, rel: &str) -> bool {
        self.io_scopes.contains(rel) || self.saved_io_max.contains_key(rel)
    }

    /// Scopes under our `io.max` write cap.
    pub fn io_max_count(&self) -> usize {
        self.saved_io_max.len()
    }

    // ----- I/O QoS -----

    /// Demote every target, restore every scope that is no longer one.
    pub fn io_sync<B: LabBackend>(
        &mut self,
        b: &mut B,
        targets: &BTreeMap<String, IoTarget>,
        events: &mut VecDeque<GovEvent>,
    ) {
        let stale: Vec<String> = self
            .io_scopes
            .iter()
            .chain(self.saved_io_prio.keys())
            .chain(self.io_scope_keys.keys())
            .chain(self.saved_io_max.keys())
            .filter(|k| !targets.contains_key(*k))
            .cloned()
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect();
        for rel in stale {
            self.io_release_scope(b, &rel, None);
        }
        // Pids owned by no scope (left by a previous run, or the pid moved).
        let attached: BTreeSet<String> = self.io_scope_keys.values().flatten().cloned().collect();
        let orphans: Vec<String> =
            self.saved_ioprio_pids.keys().filter(|k| !attached.contains(*k)).cloned().collect();
        if !orphans.is_empty() {
            self.io_restore_keys(b, &orphans);
            let _ = b.persist(self);
        }
        for (rel, t) in targets {
            if self.io_ctrl_ensure(b, rel) {
                // io.max may exist now where it was missing before.
                self.io_max_failed.clear();
            }
            self.io_apply_scope(b, rel, t, events);
        }
        if self.ioprio_failed.len() > 4096 {
            self.ioprio_failed.clear();
        }
    }

    fn io_apply_scope<B: LabBackend>(
        &mut self,
        b: &mut B,
        rel: &str,
        t: &IoTarget,
        events: &mut VecDeque<GovEvent>,
    ) {
        let newly = !self.io_scopes.contains(rel);
        // 1. The scope's own io.prio.class & ioprio_set(2), only when the root
        //    scheduler honors ioprio (`bfq` / `mq-deadline`). If the scheduler
        //    switched away at runtime (e.g. bfq -> kyber), release stale ioprio
        //    ownership cleanly so it never pins `io_qos_count() > 0`.
        if t.skip_ioprio {
            let mut released = false;
            if let Some((orig, wrote)) = self.saved_io_prio.get(rel).cloned() {
                if b.io_prio_class_get(rel).as_deref() != Some(wrote.as_str())
                    || b.io_prio_class_set(rel, &orig)
                {
                    self.saved_io_prio.remove(rel);
                    released = true;
                }
            }
            if let Some(stale_keys) = self.io_scope_keys.remove(rel) {
                let kv: Vec<String> = stale_keys.into_iter().collect();
                self.io_restore_keys(b, &kv);
                let left: BTreeSet<String> =
                    kv.into_iter().filter(|k| self.saved_ioprio_pids.contains_key(k)).collect();
                if !left.is_empty() {
                    self.io_scope_keys.insert(rel.to_string(), left);
                }
                released = true;
            }
            if released {
                let _ = b.persist(self);
            }
        } else {
            if let Some((_, wrote)) = self.saved_io_prio.get(rel).cloned() {
                if b.io_prio_class_get(rel).as_deref() != Some(wrote.as_str()) {
                    self.saved_io_prio.remove(rel); // changed by someone else: theirs now
                    let _ = b.persist(self);
                }
            } else if !self.io_prio_failed.contains(rel) {
                if let Some(cur) = b.io_prio_class_get(rel).filter(|c| c != "idle") {
                    self.saved_io_prio.insert(rel.to_string(), (cur, "idle".to_string()));
                    if !b.persist(self) {
                        self.saved_io_prio.remove(rel);
                    } else if !b.io_prio_class_set(rel, "idle") {
                        self.saved_io_prio.remove(rel);
                        self.io_prio_failed.insert(rel.to_string());
                        let _ = b.persist(self);
                    }
                }
            }
            // 2. ioprio_set(2) on its own-UID processes (pid:start keyed).
            let mut keys = self.io_scope_keys.remove(rel).unwrap_or_default();
            let mut gone = Vec::new();
            for k in &keys {
                let alive = parse_pid_key(k).is_some_and(|(p, s)| b.start_time(p) == Some(s));
                let ours = alive
                    && self
                        .saved_ioprio_pids
                        .get(k)
                        .is_some_and(|(_, w)| parse_pid_key(k).and_then(|(p, _)| b.ioprio_get(p)) == Some(*w));
                if !ours {
                    gone.push(k.clone());
                }
            }
            for k in &gone {
                keys.remove(k);
                self.saved_ioprio_pids.remove(k);
            }
            let mut pending: Vec<(String, u32, i32)> = Vec::new();
            for &pid in t.pids.iter().take(IOPRIO_PIDS_PER_SCOPE) {
                if keys.len() + pending.len() >= IOPRIO_PIDS_PER_SCOPE
                    || self.saved_ioprio_pids.len() + pending.len() >= IOPRIO_PIDS_MAX
                {
                    break;
                }
                let Some(start) = b.start_time(pid) else { continue };
                let key = format!("{pid}:{start}");
                if keys.contains(&key) || self.saved_ioprio_pids.contains_key(&key) || self.ioprio_failed.contains(&key) {
                    continue;
                }
                let Some(cur) = b.ioprio_get(pid) else {
                    self.ioprio_failed.insert(key);
                    continue;
                };
                // Never take over a real-time task (we could not restore it) and
                // leave one that already runs idle alone (nothing to own).
                let class = crate::sys::ioprio_class(cur);
                if class == crate::sys::IOPRIO_CLASS_RT
                    || class == crate::sys::IOPRIO_CLASS_IDLE
                    || !crate::sys::ioprio_valid_unprivileged(cur)
                {
                    continue;
                }
                pending.push((key, pid, cur));
            }
            if !pending.is_empty() {
                for (k, _, orig) in &pending {
                    self.saved_ioprio_pids.insert(k.clone(), (*orig, crate::sys::IOPRIO_IDLE));
                }
                if !b.persist(self) {
                    for (k, _, _) in &pending {
                        self.saved_ioprio_pids.remove(k);
                    }
                } else {
                    let mut failed = false;
                    for (k, pid, _) in pending {
                        if b.ioprio_set(pid, crate::sys::IOPRIO_IDLE) {
                            keys.insert(k);
                        } else {
                            failed = true;
                            self.saved_ioprio_pids.remove(&k);
                            self.ioprio_failed.insert(k);
                        }
                    }
                    if failed {
                        let _ = b.persist(self);
                    }
                }
            } else if !gone.is_empty() {
                let _ = b.persist(self);
            }
            if !keys.is_empty() {
                self.io_scope_keys.insert(rel.to_string(), keys);
            }
        }
        // 3. io.max write cap on the root disk: a `none` queue ignores both
        // steps above (Apple Silicon ANS NVMe), and severe pressure needs more.
        if let Some(dev) = t.io_max.as_deref() {
            self.io_max_hold(b, rel, dev, &t.label, &t.io_max_reason, events);
        } else if self.saved_io_max.contains_key(rel) {
            // Kept until I/O pressure calms down (io_max_calm_tick).
            self.io_max_verify(b, rel);
        }
        let held = self.io_scope_keys.contains_key(rel)
            || self.saved_io_prio.contains_key(rel)
            || self.saved_io_max.contains_key(rel);
        if held {
            self.io_scopes.insert(rel.to_string());
            if newly {
                eprintln!("governor: idle I/O class for {} ({})", t.label, t.reason);
                push_event(events, "io_idle", &t.label, t.mb_s, &t.reason);
            }
        } else {
            self.io_scopes.remove(rel);
        }
    }

    /// Restore the given `pid:start` keys still holding what we wrote;
    /// failures stay owned for a retry. Returns how many were restored.
    fn io_restore_keys<B: LabBackend>(&mut self, b: &mut B, keys: &[String]) -> usize {
        let mut n = 0;
        for k in keys {
            let Some((orig, wrote)) = self.saved_ioprio_pids.get(k).copied() else { continue };
            let Some((pid, start)) = parse_pid_key(k) else {
                self.saved_ioprio_pids.remove(k);
                continue;
            };
            if b.start_time(pid) != Some(start) || b.ioprio_get(pid) != Some(wrote) {
                self.saved_ioprio_pids.remove(k); // gone, reused or changed since: not ours
                continue;
            }
            if b.ioprio_set(pid, orig) {
                self.saved_ioprio_pids.remove(k);
                n += 1;
            }
        }
        n
    }

    /// Restore one scope's io.prio.class and process ioprio (plus any owned
    /// key of a pid in `pids`, e.g. the scope's live pids on focus).
    /// Returns true when something was restored.
    pub fn io_release_scope<B: LabBackend>(&mut self, b: &mut B, rel: &str, pids: Option<&BTreeSet<u32>>) -> bool {
        let mut n = 0;
        let mut changed = false;
        if let Some((orig, wrote)) = self.saved_io_prio.get(rel).cloned() {
            changed = true;
            if b.io_prio_class_get(rel).as_deref() != Some(wrote.as_str()) {
                self.saved_io_prio.remove(rel);
            } else if b.io_prio_class_set(rel, &orig) {
                self.saved_io_prio.remove(rel);
                n += 1;
            }
        }
        if self.saved_io_max.contains_key(rel) {
            changed = true;
            if self.io_max_release(b, rel) {
                n += 1;
            }
        }
        let mut keys: BTreeSet<String> = self.io_scope_keys.remove(rel).unwrap_or_default();
        if let Some(pids) = pids {
            keys.extend(
                self.saved_ioprio_pids
                    .keys()
                    .filter(|k| parse_pid_key(k).is_some_and(|(p, _)| pids.contains(&p)))
                    .cloned(),
            );
        }
        if !keys.is_empty() {
            changed = true;
            let keys: Vec<String> = keys.into_iter().collect();
            n += self.io_restore_keys(b, &keys);
            let left: BTreeSet<String> = keys.into_iter().filter(|k| self.saved_ioprio_pids.contains_key(k)).collect();
            if !left.is_empty() {
                self.io_scope_keys.insert(rel.to_string(), left);
            }
        }
        if !self.saved_io_prio.contains_key(rel)
            && !self.io_scope_keys.contains_key(rel)
            && !self.saved_io_max.contains_key(rel)
        {
            self.io_scopes.remove(rel);
        }
        if changed {
            let _ = b.persist(self);
        }
        n > 0
    }

    /// Restore every I/O knob we own. Returns how many were restored.
    pub fn io_release_all<B: LabBackend>(&mut self, b: &mut B) -> usize {
        let mut n = 0;
        let rels: Vec<String> = self.saved_io_prio.keys().cloned().collect();
        for rel in rels {
            let Some((orig, wrote)) = self.saved_io_prio.get(&rel).cloned() else { continue };
            if b.io_prio_class_get(&rel).as_deref() != Some(wrote.as_str()) {
                self.saved_io_prio.remove(&rel);
            } else if b.io_prio_class_set(&rel, &orig) {
                self.saved_io_prio.remove(&rel);
                n += 1;
            }
        }
        let keys: Vec<String> = self.saved_ioprio_pids.keys().cloned().collect();
        n += self.io_restore_keys(b, &keys);
        let capped: Vec<String> = self.saved_io_max.keys().cloned().collect();
        for rel in capped {
            if self.io_max_release(b, &rel) {
                n += 1;
            }
        }
        // Last: io.prio.class / io.max above live in files the controller provides.
        n += self.io_ctrl_release(b);
        self.io_scope_keys.clear();
        self.io_scopes = self.saved_io_prio.keys().chain(self.saved_io_max.keys()).cloned().collect();
        self.ioprio_failed.clear();
        self.io_prio_failed.clear();
        self.io_max_failed.clear();
        self.io_calm_ticks = 0;
        let _ = b.persist(self);
        n
    }

    /// Forget scopes that no longer exist (their settings died with them).
    pub fn io_retain(&mut self, live: &BTreeSet<String>) {
        self.io_scopes.retain(|k| live.contains(k));
        self.io_scope_keys.retain(|k, _| live.contains(k));
        self.saved_io_prio.retain(|k, _| still_there(k));
        self.saved_io_max.retain(|k, _| still_there(k));
        self.saved_io_ctrl.retain(|k| still_there(k));
        self.io_prio_failed.retain(|k| live.contains(k));
        self.io_max_failed.retain(|k| live.contains(k));
    }

    // ----- io controller propagation -----

    /// Mirror of `Governor::enable_cpu_controller` for the io controller.
    /// With `Delegate=io` on `user@.service`, `io` reaches
    /// `user@<uid>.service/cgroup.controllers`, but a leaf scope only gets
    /// `io.max` / `io.prio.class` once every slice above it lists `io` in its
    /// `cgroup.subtree_control`. Writes `+io` top-down from
    /// `user@<uid>.service` to the scope's parent slice wherever it is
    /// missing, recording each cgroup before its write so release switches
    /// it back off. Returns true when a `+io` was written.
    fn io_ctrl_ensure<B: LabBackend>(&mut self, b: &mut B, rel: &str) -> bool {
        let root = user_root();
        if !b.cg_has_ctrl(&root, "cgroup.controllers", "io") {
            return false; // not delegated: per-process ioprio only
        }
        if b.io_max_get(rel).is_some() && b.io_prio_class_get(rel).is_some() {
            return false;
        }
        let mut wrote = false;
        for node in io_ctrl_chain(&root, rel) {
            if b.cg_has_ctrl(&node, "cgroup.subtree_control", "io") {
                continue; // already on (ours or someone else's): untouched
            }
            if self.io_ctrl_failed.contains(&node) || !b.cg_has_ctrl(&node, "cgroup.controllers", "io") {
                break;
            }
            self.saved_io_ctrl.insert(node.clone());
            if !b.persist(self) {
                self.saved_io_ctrl.remove(&node);
                break;
            }
            match b.io_subtree_set(&node, "+io") {
                Ok(()) => {
                    wrote = true;
                    eprintln!("governor: io controller on in {} (its apps get io.max / io.prio.class)", unit_of(&node));
                }
                Err(e) => {
                    self.saved_io_ctrl.remove(&node);
                    self.io_ctrl_failed.insert(node.clone());
                    let _ = b.persist(self);
                    eprintln!("governor: io controller refused in {} (errno {e})", unit_of(&node));
                    break;
                }
            }
        }
        wrote
    }

    /// Write `-io` where we wrote `+io`, deepest cgroup first
    /// (`app-graphical.slice` -> `app.slice` -> `user@<uid>.service`).
    /// `EBUSY` (a child still uses io: someone else's now) and `ENOENT` (the
    /// slice is gone) end ownership quietly; any other error keeps it for a
    /// retry. The caller persists. Returns how many were switched off.
    pub fn io_ctrl_release<B: LabBackend>(&mut self, b: &mut B) -> usize {
        let mut nodes: Vec<String> = self.saved_io_ctrl.iter().cloned().collect();
        nodes.sort_by(|a, c| c.matches('/').count().cmp(&a.matches('/').count()).then_with(|| c.cmp(a)));
        let mut n = 0;
        for node in nodes {
            if !b.cg_has_ctrl(&node, "cgroup.subtree_control", "io") {
                self.saved_io_ctrl.remove(&node); // already off, or gone
                continue;
            }
            match b.io_subtree_set(&node, "-io") {
                Ok(()) => {
                    self.saved_io_ctrl.remove(&node);
                    n += 1;
                    eprintln!("governor: io controller off again in {}", unit_of(&node));
                }
                Err(EBUSY) | Err(ENOENT) => {
                    self.saved_io_ctrl.remove(&node);
                }
                Err(_) => {}
            }
        }
        self.io_ctrl_failed.clear();
        n
    }

    // ----- io.max write cap -----

    /// Cap `rel`'s writes to the root disk `dev` at IO_MAX_WBPS. Ownership is
    /// recorded before the write; a limit someone else set is never touched.
    fn io_max_hold<B: LabBackend>(
        &mut self,
        b: &mut B,
        rel: &str,
        dev: &str,
        label: &str,
        reason: &str,
        events: &mut VecDeque<GovEvent>,
    ) -> bool {
        if !crate::sys::valid_maj_min(dev) {
            return false;
        }
        if let Some(d) = self.saved_io_max.get(rel).cloned() {
            if d == dev {
                return self.io_max_verify(b, rel);
            }
            // The root disk changed under us: lift the old cap first.
            self.io_max_release(b, rel);
            let _ = b.persist(self);
            if self.saved_io_max.contains_key(rel) {
                return false;
            }
        }
        if self.io_max_failed.contains(rel) {
            return false;
        }
        let Some(text) = b.io_max_get(rel) else {
            self.io_max_failed.insert(rel.to_string()); // no io controller on this scope
            return false;
        };
        if io_max_wbps(&text, dev).is_some_and(|w| w != "max") {
            self.io_max_failed.insert(rel.to_string()); // someone else's limit
            return false;
        }
        self.saved_io_max.insert(rel.to_string(), dev.to_string());
        if !b.persist(self) {
            self.saved_io_max.remove(rel);
            return false;
        }
        if !b.io_max_set(rel, &io_max_cap_line(dev)) {
            self.saved_io_max.remove(rel);
            self.io_max_failed.insert(rel.to_string());
            let _ = b.persist(self);
            return false;
        }
        eprintln!("governor: io.max {} wbps {} MiB/s for {label} ({reason})", dev, IO_MAX_WBPS / MIB);
        push_event_dedup(events, "io_max", label, IO_MAX_WBPS / MIB, reason);
        true
    }

    /// Still our cap? A value changed since is someone else's (or systemd
    /// reset the io controller): drop ownership without permanently
    /// blacklisting the scope.
    fn io_max_verify<B: LabBackend>(&mut self, b: &mut B, rel: &str) -> bool {
        let Some(dev) = self.saved_io_max.get(rel).cloned() else {
            return false;
        };
        match b.io_max_get(rel) {
            Some(t) if io_max_wbps(&t, &dev).as_deref() == Some(IO_MAX_WBPS.to_string().as_str()) => true,
            Some(_) => {
                self.saved_io_max.remove(rel);
                let _ = b.persist(self);
                false
            }
            None => true, // unreadable right now: kept, io_retain drops a dead scope
        }
    }

    /// Lift one cap (`<maj:min> wbps=max`) if it still holds our value.
    /// The caller persists.
    fn io_max_release<B: LabBackend>(&mut self, b: &mut B, rel: &str) -> bool {
        let Some(dev) = self.saved_io_max.get(rel).cloned() else {
            return false;
        };
        match b.io_max_get(rel) {
            Some(t) if io_max_wbps(&t, &dev).as_deref() == Some(IO_MAX_WBPS.to_string().as_str()) => {
                if b.io_max_set(rel, &io_max_release_line(&dev)) {
                    self.saved_io_max.remove(rel);
                    true
                } else {
                    false // kept for a retry
                }
            }
            _ => {
                self.saved_io_max.remove(rel); // changed by someone else, or gone
                false
            }
        }
    }

    pub fn io_max_in_cooldown(&self) -> bool {
        self.io_probe_cooldown > 0
    }

    /// Lift every cap once victim I/O pressure stays under IO_PSI_QOS for
    /// IO_MAX_CALM_TICKS ticks, or after a periodic probe window
    /// (IO_MAX_PROBE_TICKS ~30s) while pressure is below IO_PSI_IO_MAX_SEVERE
    /// (followed by IO_MAX_PROBE_COOLDOWN_TICKS so avg10 can settle).
    pub fn io_max_calm_tick<B: LabBackend>(&mut self, b: &mut B, io_psi: f64) -> usize {
        if self.saved_io_max.is_empty() {
            self.io_calm_ticks = 0;
            self.io_hold_ticks = 0;
            self.io_probe_cooldown = self.io_probe_cooldown.saturating_sub(1);
            return 0;
        }
        self.io_hold_ticks = self.io_hold_ticks.saturating_add(1);
        let probe_due = self.io_hold_ticks >= IO_MAX_PROBE_TICKS && io_psi < IO_PSI_IO_MAX_SEVERE;
        if io_psi < IO_PSI_QOS {
            self.io_calm_ticks = self.io_calm_ticks.saturating_add(1);
        } else {
            self.io_calm_ticks = 0;
        }
        if self.io_calm_ticks < IO_MAX_CALM_TICKS && !probe_due {
            return 0;
        }
        let was_probe = probe_due && self.io_calm_ticks < IO_MAX_CALM_TICKS;
        self.io_calm_ticks = 0;
        self.io_hold_ticks = 0;
        if was_probe {
            self.io_probe_cooldown = IO_MAX_PROBE_COOLDOWN_TICKS;
        }
        let rels: Vec<String> = self.saved_io_max.keys().cloned().collect();
        let mut n = 0;
        for r in &rels {
            if self.io_max_release(b, r) {
                n += 1;
            }
        }
        let (prio, keys, capped) = (&self.saved_io_prio, &self.io_scope_keys, &self.saved_io_max);
        self.io_scopes
            .retain(|k| prio.contains_key(k) || keys.contains_key(k) || capped.contains_key(k));
        let _ = b.persist(self);
        if n > 0 && !was_probe {
            eprintln!("governor: io pressure calm, lifted {n} io.max cap(s)");
        }
        n
    }

    // ----- frame guard -----

    /// Own `key` at its held value. A value changed under us (a config
    /// reload, the user) is theirs: ownership is dropped, and re-taken at the
    /// next activation (each tick for direct scanout).
    fn hypr_hold<B: LabBackend>(&mut self, b: &mut B, key: &str, sig: &str) -> bool {
        let Some((_, want)) = hypr_spec(key) else {
            return false;
        };
        let Some(live) = b.hypr_get(key) else {
            return false;
        };
        if self.saved_hypr_opts.contains_key(key) {
            if live == want {
                return true;
            }
            self.saved_hypr_opts.remove(key);
            let _ = b.persist(self);
            return false;
        }
        if live == want || !hypr_orig_ok(key, live) {
            return live == want;
        }
        let prev_sig = self.hypr_sig.clone();
        self.saved_hypr_opts.insert(key.to_string(), live);
        self.hypr_sig = Some(sig.to_string());
        if !b.persist(self) {
            self.saved_hypr_opts.remove(key);
            self.hypr_sig = prev_sig;
            return false;
        }
        if b.hypr_set(key, want) && b.hypr_get(key) == Some(want) {
            return true;
        }
        // Not applied (or not verifiable): put back what we may have changed.
        let _ = b.hypr_set(key, live);
        self.saved_hypr_opts.remove(key);
        let _ = b.persist(self);
        false
    }

    /// Give one option back: only if it still holds our value.
    fn hypr_release<B: LabBackend>(&mut self, b: &mut B, key: &str) -> bool {
        let Some(orig) = self.saved_hypr_opts.get(key).copied() else {
            return false;
        };
        let Some((_, want)) = hypr_spec(key) else {
            self.saved_hypr_opts.remove(key);
            return false;
        };
        match b.hypr_get(key) {
            Some(live) if live == want => {
                if b.hypr_set(key, orig) {
                    self.saved_hypr_opts.remove(key);
                    true
                } else {
                    false // kept for a retry
                }
            }
            Some(_) => {
                self.saved_hypr_opts.remove(key);
                false
            }
            None => false, // compositor not answering: retry later
        }
    }

    /// Restore every option we hold (a different compositor instance never
    /// had our values: those are just forgotten).
    pub fn hypr_release_all<B: LabBackend>(&mut self, b: &mut B) -> usize {
        let mut n = 0;
        if !self.saved_hypr_opts.is_empty() {
            let sig = b.hypr_sig();
            if sig.is_some() && sig != self.hypr_sig {
                self.saved_hypr_opts.clear();
            } else {
                let keys: Vec<String> = self.saved_hypr_opts.keys().cloned().collect();
                for k in keys {
                    if self.hypr_release(b, &k) {
                        n += 1;
                    }
                }
            }
        }
        if self.saved_hypr_opts.is_empty() {
            self.hypr_sig = None;
        }
        self.frame_guard_active = false;
        self.frame_guard_reason = None;
        self.fg_calm_since = None;
        let _ = b.persist(self);
        n
    }

    /// One frame guard step. `load`: CPU busy, memory pressure or heavy I/O
    /// pressure. `calm`: none of them (and I/O pressure low).
    pub fn frame_guard_tick<B: LabBackend>(
        &mut self,
        b: &mut B,
        on: bool,
        load: bool,
        calm: bool,
        reason: &str,
        now: Instant,
        events: &mut VecDeque<GovEvent>,
    ) {
        if !on {
            if !self.saved_hypr_opts.is_empty() || self.frame_guard_active {
                self.hypr_release_all(b);
            }
            self.frame_guard_reason = None;
            return;
        }
        let Some(sig) = b.hypr_sig() else {
            return; // no compositor: nothing to guard
        };
        if !self.saved_hypr_opts.is_empty() && self.hypr_sig.as_deref() != Some(sig.as_str()) {
            // The compositor restarted: our values died with the old instance.
            self.saved_hypr_opts.clear();
            self.frame_guard_active = false;
            self.frame_guard_reason = None;
            self.fg_calm_since = None;
            self.hypr_sig = None;
            let _ = b.persist(self);
        }
        self.hypr_hold(b, HYPR_DIRECT_SCANOUT, &sig);
        if load {
            self.fg_calm_since = None;
            if !self.frame_guard_active {
                self.hypr_hold(b, HYPR_BLUR, &sig);
                self.hypr_hold(b, HYPR_SHADOW, &sig);
                self.frame_guard_active = true;
                self.frame_guard_reason = Some(reason.to_string());
                eprintln!("governor: frame guard on ({reason}): blur and shadows off");
                push_event(events, "frame_guard", "Hyprland", 0, reason);
            } else if self.frame_guard_reason.is_none() {
                self.frame_guard_reason = Some(reason.to_string());
            }
        } else if self.frame_guard_active {
            if !calm {
                self.fg_calm_since = None;
                return;
            }
            let since = *self.fg_calm_since.get_or_insert(now);
            if now.duration_since(since) >= FRAME_GUARD_CALM {
                self.hypr_release(b, HYPR_BLUR);
                self.hypr_release(b, HYPR_SHADOW);
                let _ = b.persist(self);
                if !self.saved_hypr_opts.contains_key(HYPR_BLUR) && !self.saved_hypr_opts.contains_key(HYPR_SHADOW) {
                    self.frame_guard_active = false;
                    self.frame_guard_reason = None;
                    self.fg_calm_since = None;
                    eprintln!("governor: frame guard off (calm): blur and shadows restored");
                }
            }
        }
    }

    // ----- focus boost -----

    /// Give the power profile back if it is still the one we set; one that
    /// was changed since is the user's and is just forgotten.
    pub fn power_release<B: LabBackend>(&mut self, b: &mut B) -> bool {
        let Some(orig) = self.saved_power_profile.clone() else {
            self.focus_boost_active = false;
            return false;
        };
        let mut restored = false;
        match b.power_get() {
            Some(cur) if cur == "performance" => {
                if b.power_set(&orig) {
                    self.saved_power_profile = None;
                    b.power_persist_orig(None);
                    restored = true;
                }
            }
            Some(_) => {
                self.saved_power_profile = None;
                b.power_persist_orig(None);
            }
            None => {} // daemon unreachable: kept for a retry
        }
        self.fb_idle_since = None;
        self.power_checked = None;
        self.focus_boost_active = self.saved_power_profile.is_some();
        let _ = b.persist(self);
        restored
    }

    /// One focus boost step. `busy`: the CPUs are contended while an app
    /// has the focus.
    pub fn focus_boost_tick<B: LabBackend>(
        &mut self,
        b: &mut B,
        on: bool,
        busy: bool,
        app: &str,
        now: Instant,
        events: &mut VecDeque<GovEvent>,
    ) {
        if !on {
            if self.saved_power_profile.is_some() {
                self.power_release(b);
            }
            self.focus_boost_active = false;
            self.fb_idle_since = None;
            return;
        }
        let ac = b.on_ac();
        if ac && busy {
            self.fb_idle_since = None;
            let due = self.power_checked.is_none_or(|t| now.duration_since(t) >= POWER_RECHECK);
            if self.saved_power_profile.is_none() && due {
                self.power_checked = Some(now);
                if b.power_get().as_deref() == Some("balanced") {
                    self.saved_power_profile = Some("balanced".to_string());
                    if !b.persist(self) {
                        self.saved_power_profile = None;
                    } else {
                        b.power_persist_orig(Some("balanced"));
                        if b.power_set("performance") {
                            eprintln!("governor: focus boost: power profile balanced -> performance");
                            push_event(events, "focus_boost", app, 0, "ac + cpu busy");
                        } else {
                            self.saved_power_profile = None;
                            b.power_persist_orig(None);
                            let _ = b.persist(self);
                        }
                    }
                }
            }
        } else if self.saved_power_profile.is_some() {
            if !ac {
                self.power_release(b);
            } else {
                let since = *self.fb_idle_since.get_or_insert(now);
                if now.duration_since(since) >= FOCUS_BOOST_IDLE {
                    self.power_release(b);
                }
            }
        }
        self.focus_boost_active = self.saved_power_profile.is_some();
    }

    /// Everything back (governor off, daemon start/stop).
    pub fn release_all<B: LabBackend>(&mut self, b: &mut B) -> usize {
        let mut n = self.io_release_all(b);
        n += self.hypr_release_all(b);
        if self.saved_power_profile.is_some() && self.power_release(b) {
            n += 1;
        }
        self.focus_boost_active = self.saved_power_profile.is_some();
        n
    }
}

/// Frame guard inputs for one tick: (load, calm, reason). Load = CPU
/// pressure, memory pressure, I/O pressure >= IO_PSI_FRAME_GUARD, or a
/// sustained GPU / CPU utilisation streak; calm = none of them, with I/O
/// pressure under IO_PSI_QOS and neither the GPU nor the CPU over its line.
pub fn frame_guard_inputs(cpu_load: bool, cpu_psi: f64, lvl: Level, io_psi: f64, fg: &FgLoad) -> (bool, bool, String) {
    let util = fg.trigger();
    let load = cpu_load || lvl != Level::Calm || io_psi >= IO_PSI_FRAME_GUARD || util.is_some();
    let calm = !cpu_load && lvl == Level::Calm && io_psi < IO_PSI_QOS && fg.quiet();
    let reason = if lvl != Level::Calm {
        lvl.as_str().to_string()
    } else if io_psi >= IO_PSI_FRAME_GUARD {
        format!("io psi {io_psi:.0}%")
    } else if let Some(u) = util {
        u
    } else {
        format!("cpu pressure {cpu_psi:.0}%")
    };
    (load, calm, reason)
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
    /// Focused-window interactive UI/render threads with `uclamp_min` boost.
    saved_focus_uclamp_tids: OwnedTids,
    /// Focused-window interactive UI/render threads with EEVDF 2.0 ms slice.
    saved_focus_slice_tids: OwnedSlack,
    /// Background Chromium/Electron renderer threads (`nice > 0`) clamped to E-core `uclamp_max`.
    saved_bg_renderer_uclamp_tids: OwnedTids,
    /// Background Chromium/Electron renderers deepened from Chromium's `nice +5` to `+10`.
    saved_bg_renderer_nice: OwnedNice,
    /// PIDs of background browser renderers observed on the last full scan (so
    /// `can_skip_calm` can distinguish bg-renderer timerslack from napped-scope timerslack
    /// and `poll_bg_renderers_restore` can restore timerslack-only renderers on promotion).
    last_bg_renderer_pids: BTreeSet<u32>,
    /// Fingerprint of governor-relevant preferences so toggling App Nap / Lab knobs
    /// forces an immediate full scan instead of waiting out the 10 s calm skip.
    last_prefs_fp: Option<u64>,
    bg_renderer_failed: BTreeSet<String>,
    /// Two-speed calm tick counter: skips redundant 55-cgroup walks when completely idle.
    calm_skip_ticks: u8,
    /// Hysteresis latch for calm-skip I/O PSI (enter < 3.5%, leave >= 5.0%).
    calm_io_skip: bool,
    /// Forces a full cgroup/desktop scan on the next tick (set on focus/level/PSI events).
    force_scan: bool,
    /// Structural status key (excluding volatile float tails) last written to `governor.json`.
    last_status_json: std::cell::RefCell<String>,
    /// Timestamp of last disk write of `governor.json` (throttles volatile-only flushes to 30 s).
    last_status_flush: std::cell::Cell<Option<Instant>>,
    /// Stat `(ino, mtime_s, mtime_ns, len)` of our last `governor.json` write so external
    /// mutations (CLI `release_all` or tmpfs deletion) force an immediate rewrite.
    last_status_meta: std::cell::RefCell<Option<(u64, i64, i64, u64)>>,
    /// Last focused window PID so 1 Hz title updates (e.g. Bybit ticker) do not
    /// trigger redundant scope un-slack / "unnap" storms.
    last_focused_pid: Option<u64>,
    /// Kernel default EEVDF slice (`sched_runtime` on our own thread at startup)
    /// so release passes `0` instead of pinning `se.custom_slice = 1`.
    default_slice_ns: Option<u64>,
    /// Memoized `(pid, starttime, num_threads, scope_procs, nice_hash) -> ui_threads`
    /// so focus sync skips redundant `/proc/PID/task` walks while invalidating
    /// immediately on in-window tab switches or newly spawned tabs.
    focus_threads_cache: Option<((u32, u64, u64, usize, u64), Vec<(u32, u32, u64)>)>,
    focus_uclamp_failed: BTreeSet<String>,
    focus_slice_failed: BTreeSet<String>,
    /// Memoized `(pid -> (starttime, num_threads))` for `session.slice` to avoid
    /// walking `/proc/PID/task` every 2 s when thread counts are unchanged.
    session_sig: BTreeMap<u32, (u64, u64)>,
    session_scan_ticks: u32,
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
    /// Performance Lab knobs (I/O QoS, frame guard, focus boost).
    lab: PerfLab,
    /// Per-scope disk throughput.
    io_track: BTreeMap<String, IoTrack>,
    /// System I/O pressure, `some avg10` (%).
    io_psi: f64,
    io_delegated: bool,
    btrfs_root: bool,
    /// CPU contention (hysteresis) regardless of App Nap / sched_ext: drives
    /// the frame guard and the focus boost.
    cpu_load: bool,
    /// Physical disk behind `/` (`major:minor`) and its active scheduler.
    root_blk_dev: Option<String>,
    root_io_sched: String,
    /// Ticks until the root disk / scheduler are read again.
    block_refresh: u32,
    /// Running sched_ext scheduler (`lavd`...), None when disabled.
    sched_ext_ops: Option<String>,
    /// Sustained GPU / CPU utilisation streaks (frame guard triggers).
    fg_load: FgLoad,
    /// Last `/proc/stat` (busy, all) jiffies for the CPU utilisation.
    cpu_prev: Option<(u64, u64)>,
    /// Legacy `saved_low` map loaded once at startup and carried forward into `governor.json`.
    legacy_saved_low: Option<Value>,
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
            saved_focus_uclamp_tids: load_saved_tids_key(&rem, "saved_focus_uclamp_tids", 0),
            saved_focus_slice_tids: load_saved_slack_key(&rem, "saved_focus_slice_tids"),
            saved_bg_renderer_uclamp_tids: load_saved_tids_key(&rem, "saved_bg_renderer_uclamp_tids", 1024),
            saved_bg_renderer_nice: load_saved_nice_key(&rem, "saved_bg_renderer_nice"),
            last_bg_renderer_pids: BTreeSet::new(),
            last_prefs_fp: None,
            bg_renderer_failed: BTreeSet::new(),
            calm_skip_ticks: 0,
            calm_io_skip: true,
            force_scan: true,
            last_status_json: std::cell::RefCell::new(String::new()),
            last_status_flush: std::cell::Cell::new(None),
            last_status_meta: std::cell::RefCell::new(None),
            last_focused_pid: None,
            default_slice_ns: crate::sys::get_task_sched_slice(0),
            focus_threads_cache: None,
            focus_uclamp_failed: BTreeSet::new(),
            focus_slice_failed: BTreeSet::new(),
            session_sig: BTreeMap::new(),
            session_scan_ticks: 0,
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
            lab: PerfLab::load(&rem),
            io_track: BTreeMap::new(),
            io_psi: 0.0,
            io_delegated: io_delegated(),
            btrfs_root: btrfs_root(),
            cpu_load: false,
            root_blk_dev: None,
            root_io_sched: String::new(),
            block_refresh: 0,
            sched_ext_ops: crate::sys::read_sched_ext_ops(),
            fg_load: FgLoad::default(),
            cpu_prev: None,
            legacy_saved_low: rem
                .get("saved_low")
                .filter(|m| m.as_object().is_some_and(|o| !o.is_empty()))
                .cloned(),
        }
    }

    /// True when every owned `saved_timerslack_tids` entry belongs to a known
    /// background browser renderer (never a napped/Elevated whole-app scope).
    fn only_bg_renderer_timerslack(&self) -> bool {
        self.saved_timerslack_tids
            .keys()
            .all(|k| parse_tid_key(k).is_some_and(|(p, _, _)| self.last_bg_renderer_pids.contains(&p)))
    }

    /// Fast check: immediately restore E-core `uclamp_max`, deepened `nice`, and
    /// 100 ms `timerslack_ns` on any background Chromium renderer that Chromium just
    /// promoted back to `nice <= 0` (tab switch inside the same browser window).
    pub fn poll_bg_renderers_restore(&mut self) {
        let has_bg_slack = !self.last_bg_renderer_pids.is_empty()
            && !self.saved_timerslack_tids.is_empty();
        if self.saved_bg_renderer_uclamp_tids.is_empty()
            && self.saved_bg_renderer_nice.is_empty()
            && !has_bg_slack
        {
            return;
        }
        let mut pids: BTreeSet<u32> = BTreeSet::new();
        for k in self.saved_bg_renderer_uclamp_tids.keys() {
            if let Some((pid, _, _)) = parse_tid_key(k) {
                pids.insert(pid);
            }
        }
        for k in self.saved_bg_renderer_nice.keys() {
            if let Some((pid, _)) = parse_pid_start_key(k) {
                pids.insert(pid);
            }
        }
        if has_bg_slack {
            for k in self.saved_timerslack_tids.keys() {
                if let Some((pid, _, _)) = parse_tid_key(k) {
                    if self.last_bg_renderer_pids.contains(&pid) {
                        pids.insert(pid);
                    }
                }
            }
        }
        let mut promoted: BTreeSet<u32> = BTreeSet::new();
        for pid in pids {
            let still_bg = proc_nice_and_start(pid).is_some_and(|(nice, _)| nice > 0);
            if !still_bg {
                promoted.insert(pid);
            }
        }
        if promoted.is_empty() {
            return;
        }
        // Invalidate focus_threads_cache and force a full scan so the newly promoted
        // active renderer immediately receives focus-lane boosts if Focus Boost is active.
        self.focus_threads_cache = None;
        self.force_scan = true;
        for pid in &promoted {
            self.last_bg_renderer_pids.remove(pid);
        }
        // Drop ownership of nice overrides on renderers Chromium already promoted back to nice 0.
        self.saved_bg_renderer_nice
            .retain(|k, _| !parse_pid_start_key(k).is_some_and(|(p, _)| promoted.contains(&p)));
        let mut stale_uc: OwnedTids = BTreeMap::new();
        for (k, &v) in &self.saved_bg_renderer_uclamp_tids {
            if parse_tid_key(k).is_some_and(|(p, _, _)| promoted.contains(&p)) {
                stale_uc.insert(k.clone(), v);
            }
        }
        if !stale_uc.is_empty() {
            let (_, rem) = release_task_uclamp_max(&stale_uc);
            for k in stale_uc.keys() {
                if !rem.contains_key(k) {
                    self.saved_bg_renderer_uclamp_tids.remove(k);
                }
            }
        }
        let mut stale_sl: OwnedSlack = BTreeMap::new();
        for (k, &v) in &self.saved_timerslack_tids {
            if parse_tid_key(k).is_some_and(|(p, _, _)| promoted.contains(&p)) {
                stale_sl.insert(k.clone(), v);
            }
        }
        if !stale_sl.is_empty() {
            let (_, rem) = release_timerslack_tids(&stale_sl);
            for k in stale_sl.keys() {
                if !rem.contains_key(k) {
                    self.saved_timerslack_tids.remove(k);
                }
            }
        }
        let _ = self.persist();
    }

    pub fn level(&self) -> Level {
        self.level
    }

    pub fn has_bg_renderers(&self) -> bool {
        !self.saved_bg_renderer_uclamp_tids.is_empty()
            || !self.saved_bg_renderer_nice.is_empty()
            || (!self.last_bg_renderer_pids.is_empty() && !self.saved_timerslack_tids.is_empty())
    }

    pub fn is_cpu_busy(&self) -> bool {
        self.cpu_busy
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
        if self.last_focused_pid == Some(pid) {
            // Same window (e.g. Bybit live ticker updating document.title at 1 Hz):
            // avoid un-slacking background tabs / spamming "unnap" events; just
            // check if any background renderer was promoted to nice <= 0.
            self.poll_bg_renderers_restore();
            return;
        }
        self.last_focused_pid = Some(pid);
        self.force_scan = true;
        self.poll_bg_renderers_restore();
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
            let w = focus_weight(LabPrefs::current().focus_boost);
            for node in &nodes {
                if read_cpu_weight(node).is_some() {
                    let _ = self.apply_cpu_weight(node, Some(w));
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
        // 5. Give the focused scope its I/O priority back (io.prio.class and
        // the ioprio of every owned pid in it).
        // (Includes the io.max write cap: lifted with `<maj:min> wbps=max`.)
        if (self.lab.io_held(&rel) || !self.lab.saved_ioprio_pids.is_empty())
            && self.lab.io_release_scope(&mut LiveLab { persist: true }, &rel, Some(&pids))
        {
            woke = true;
        }
        // 6. Immediately apply v0.8 focus-lane protections (< 1 ms on window switch)
        //    when the governor is enabled:
        //    - Interactive UI-thread uclamp_min on hybrid P+E CPUs (>= 4 P-cores)
        //    - Calibrated EEVDF 2.0 ms latency slice while CPU is contended
        if Self::mode() != "off" && !sched_ext_active() {
            let lab_prefs = LabPrefs::current();
            let app_nap_on = pref_num("govAppNap", 1.0) > 0.0;
            if let Ok(p32) = u32::try_from(pid) {
                let topo = cpu_topology();
                // Zero-idle-power default: under App Nap, enable UI/renderer P-core
                // uclamp_min and 2.0 ms EEVDF slice automatically when CPU is contended
                // (or always for uclamp_min when Focus Boost is explicitly enabled).
                let lane_uclamp = lab_prefs.focus_boost || (app_nap_on && self.cpu_busy);
                let lane_slice = lab_prefs.focus_boost || app_nap_on;
                let u_want = focus_uclamp_target(lane_uclamp, topo);
                self.sync_focus_uclamp(Some(p32), u_want);
                let s_want = focus_slice_target(lane_slice, self.cpu_busy, topo, self.default_slice_ns);
                self.sync_focus_slice(Some(p32), s_want);
            }
        }
        if woke {
            let _ = self.persist();
            let app = comm(pid);
            let label_str = if app.is_empty() { unit_of(&rel) } else { app };
            push_event(&mut self.events, "unnap", &label_str, 0, "focused");
        }
    }

    /// Release focus-lane hints immediately when switching to an empty workspace.
    pub fn on_unfocus(&mut self) {
        self.last_focused_pid = None;
        self.force_scan = true;
        self.focus_threads_cache = None;
        self.sync_focus_uclamp(None, None);
        self.sync_focus_slice(None, None);
    }

    /// Force a full cgroup scan on the next tick (e.g. after a kernel PSI wakeup).
    pub fn mark_dirty(&mut self) {
        self.force_scan = true;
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
            self.io_track.clear();
            self.cpu_load = false;
            self.fg_load.reset();
            self.cpu_prev = None;
            self.lab.frame_guard_active = false;
            self.lab.frame_guard_reason = None;
            self.lab.focus_boost_active = self.lab.saved_power_profile.is_some();
            if !self.saved.is_empty()
                || !self.saved_cpu.is_empty()
                || !self.saved_cpu_idle.is_empty()
                || !self.saved_uclamp.is_empty()
                || !self.saved_uclamp_min.is_empty()
                || !self.saved_session_tids.is_empty()
                || !self.saved_timerslack_tids.is_empty()
                || !self.saved_focus_uclamp_tids.is_empty()
                || !self.saved_focus_slice_tids.is_empty()
                || !self.saved_bg_renderer_uclamp_tids.is_empty()
                || !self.saved_bg_renderer_nice.is_empty()
                || !self.saved_ctrl.is_empty()
                || !self.lab.is_empty()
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
                self.saved_focus_uclamp_tids = load_saved_tids_key(&rem, "saved_focus_uclamp_tids", 0);
                self.saved_focus_slice_tids = load_saved_slack_key(&rem, "saved_focus_slice_tids");
                self.saved_bg_renderer_uclamp_tids = load_saved_tids_key(&rem, "saved_bg_renderer_uclamp_tids", 1024);
                self.saved_bg_renderer_nice = load_saved_nice_key(&rem, "saved_bg_renderer_nice");
                self.saved_ctrl = load_saved_ctrl(&rem);
                self.lab = PerfLab::load(&rem);
                if self.saved.is_empty()
                    && self.saved_cpu.is_empty()
                    && self.saved_cpu_idle.is_empty()
                    && self.saved_uclamp.is_empty()
                    && self.saved_uclamp_min.is_empty()
                    && self.saved_session_tids.is_empty()
                    && self.saved_timerslack_tids.is_empty()
                    && self.saved_focus_uclamp_tids.is_empty()
                    && self.saved_focus_slice_tids.is_empty()
                    && self.saved_bg_renderer_uclamp_tids.is_empty()
                    && self.saved_bg_renderer_nice.is_empty()
                    && self.saved_ctrl.is_empty()
                    && self.lab.is_empty()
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
        let lab = LabPrefs::current();
        let session_boost_mode = pref_str("govSessionBoost", "auto");
        let rules = mem_rules();
        let scx_on = sched_ext_active();
        {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            mode.hash(&mut h);
            (proactive_swp >= 1024).hash(&mut h);
            reclaim_on.hash(&mut h);
            app_nap_on.hash(&mut h);
            lab.io_qos.hash(&mut h);
            lab.frame_guard.hash(&mut h);
            lab.focus_boost.hash(&mut h);
            lab.timerslack.hash(&mut h);
            session_boost_mode.hash(&mut h);
            scx_on.hash(&mut h);
            rules.hash(&mut h);
            let fp = h.finish();
            if self.last_prefs_fp != Some(fp) {
                self.last_prefs_fp = Some(fp);
                self.force_scan = true;
            }
        }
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
            self.force_scan = true;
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
            self.force_scan = true;
        }
        let cpu_psi = cpu_psi_some();
        let cpu_busy = app_nap_on && !scx_on && cpu_busy_next(self.cpu_busy, cpu_psi, &mode);
        if cpu_busy != self.cpu_busy {
            eprintln!(
                "governor: cpu qos {} (cpu pressure {cpu_psi:.0}%)",
                if cpu_busy { "on" } else { "off" }
            );
            self.cpu_busy = cpu_busy;
            self.force_scan = true;
        }
        self.cpu_load = cpu_busy_next(self.cpu_load, cpu_psi, &mode);
        self.io_psi = io_psi_some10();
        self.io_delegated = io_delegated();
        self.sched_ext_ops = crate::sys::read_sched_ext_ops();

        // Two-speed calm fast-path: when firmly Calm (`avail_pct >= elevated_exit_pct`,
        // working on 8 GB, 16 GB, and 32+ GB hosts), no caps/naps/I/O holds are active,
        // I/O PSI is calm (hysteresis: enter < 3.5%, leave >= 5.0%), and no focus or
        // PSI event occurred, scan full cgroup leaves every 5th tick (10 s)
        // instead of every 2 s. Cuts calm daemon CPU & Hyprland IPC by ~5x.
        if self.calm_io_skip {
            if self.io_psi >= IO_PSI_IO_MAX {
                self.calm_io_skip = false;
            }
        } else if self.io_psi < 3.5 {
            self.calm_io_skip = true;
        }
        let can_skip_calm = !self.force_scan
            && lvl == Level::Calm
            && !fc_guard
            && !cpu_busy
            && !self.cpu_load
            && avail_pct >= p.elevated_exit
            && self.calm_io_skip
            && !lab.frame_guard
            && self.saved.is_empty()
            && self.saved_cpu.is_empty()
            && self.saved_cpu_idle.is_empty()
            && self.saved_uclamp.is_empty()
            && self.only_bg_renderer_timerslack()
            && self.lab.io_qos_count() == 0
            && !self.lab.focus_boost_active;
        if can_skip_calm {
            self.calm_skip_ticks = self.calm_skip_ticks.saturating_add(1);
            if self.calm_skip_ticks < 5 {
                self.write_status(&[], &[], true);
                return;
            }
        }
        self.calm_skip_ticks = 0;
        self.force_scan = false;
        if self.block_refresh == 0 {
            let (dev, sched) = crate::sys::read_root_block_io();
            if dev != self.root_blk_dev || sched != self.root_io_sched {
                eprintln!(
                    "governor: root disk {} scheduler {}",
                    dev.as_deref().unwrap_or("unknown"),
                    if sched.is_empty() { "unknown" } else { sched.as_str() }
                );
            }
            self.root_blk_dev = dev;
            self.root_io_sched = sched;
            self.block_refresh = BLOCK_REFRESH_TICKS;
        }
        self.block_refresh -= 1;
        // Frame guard GPU / CPU streaks (only read while it is switched on).
        if lab.frame_guard {
            let st = crate::cpu_times();
            let cur = (st.0, st.1);
            let cpu_pct = self.cpu_prev.and_then(|prev| cpu_util_pct(prev, cur));
            self.cpu_prev = Some(cur);
            self.fg_load.observe(gpu_busy_pct(), cpu_pct);
        } else {
            self.fg_load.reset();
            self.cpu_prev = None;
        }
        let topo = cpu_topology();
        let ecore = topo.map(|(pct, _)| pct);
        let desk = desktop();
        let session_io_psi = read_cg_io_psi(&format!("{}/session.slice", user_root()));
        let focus_io_psi = desk
            .focus
            .and_then(proc_cgroup)
            .and_then(|(frel, _)| read_cg_io_psi(&frel));
        let cap_io_psi = victim_io_psi(session_io_psi, focus_io_psi, self.io_psi);
        let ours_frozen: BTreeSet<String> = marker_units().into_iter().collect();

        let mut limited: Vec<(String, String, u64, u64)> = Vec::new(); // (unit, label, cur, high)
        let avail_mb_now = ((self.profile.total_mb as f64) * (avail_pct / 100.0)).round() as u64;
        let mut budget = if !reclaim_on {
            0
        } else if fc_guard {
            BUDGET_CALM_FILECACHE
        } else if lvl == Level::Calm && avail_pct < 55.0 && avail_mb_now < 8192 && proactive_swp >= 1024 {
            // Calm proactive cold-browser trickle budget (64 MiB per 2 s tick).
            RECLAIM_CHUNK_ELEVATED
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
        let mut bg_renderer_targets: BTreeMap<u32, u64> = BTreeMap::new(); // pid -> starttime (nice>0 Chromium renderers)
        let mut io_targets: BTreeMap<String, IoTarget> = BTreeMap::new();
        let io_psi = self.io_psi;
        let mut demoted: Vec<(String, Vec<u64>)> = Vec::new();
        let mut biggest_hog: Option<(u64, String)> = None;

        for rel in leaves() {
            let pids = procs(&rel);
            if pids.is_empty() {
                continue;
            }
            live.insert(rel.clone());
            let comms: Vec<String> = pids.iter().map(|p| comm(*p)).collect();
            let (mut class, _, app_focused) = desk.facts(&rel, &pids, &comms);
            if class != Class::Protected && crate::scope_has_fuse(&pids) {
                // FUSE daemon scopes (AppImage runtime, rclone, squashfuse):
                // never throttle, SCHED_IDLE, or IOPRIO_IDLE a FUSE server or
                // every mapped client stalls in D-state.
                class = Class::Protected;
            }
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
            let exempt_nap = rule == Some("pin")
                || comms.iter().any(|c| EXCLUDE_COMMS.contains(&c.as_str()))
                || (lvl == Level::Calm && comms.iter().any(|c| is_media_or_comms_comm(c)));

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
                let t = qos_policy(class, lvl, cpu_busy, facts, &p, &mode, ecore);
                if t.cpu_weight == Some(CPU_WEIGHT_FOREGROUND) {
                    QosTarget { cpu_weight: Some(focus_weight(lab.focus_boost)), ..t }
                } else {
                    t
                }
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
                let napped = qos.cpu_weight == Some(CPU_WEIGHT_NAPPED);
                let want_slack = timerslack_want(lab.timerslack, napped, browser_electron, lvl, idle.as_secs(), &p);
                if let Some(ns) = want_slack {
                    for &pid in &pids {
                        if let Ok(p32) = u32::try_from(pid) {
                            slack_targets.insert(p32, ns);
                        }
                    }
                }
            }

            // Per-renderer background containment INSIDE focused/visible
            // Chrome & Electron scopes: when LimitNICE=20 lets Chromium
            // renice its own hidden tab renderers (nice > 0), clamp ONLY those
            // background renderers to E-cores (uclamp_max) + 100 ms timerslack
            // without touching the active tab, GPU, network, or audio processes.
            if !desk.blind && app_nap_on && browser_electron && rule != Some("pin") && !exempt_nap {
                for (rpid, rst) in bg_renderer_pids(&pids) {
                    bg_renderer_targets.insert(rpid, rst);
                    if lab.timerslack {
                        slack_targets
                            .entry(rpid)
                            .and_modify(|v| *v = (*v).max(TIMERSLACK_NAPPED_NS))
                            .or_insert(TIMERSLACK_NAPPED_NS);
                    }
                }
            }

            // I/O QoS: background disk hogs (and disk-active background
            // scopes under contention) run in the idle I/O class.
            let io_never = app_focused || class == Class::Protected || exempt_nap;
            if io_never {
                self.io_track.remove(&rel);
            } else if lab.io_qos && !desk.blind {
                let mut own: Option<Vec<u32>> = None;
                let (sample, wsample) = io_sample(&rel, &pids, &mut own);
                let tr = self.io_track.entry(rel.clone()).or_default();
                tr.observe(sample, now);
                tr.observe_writes(wsample, now);
                let f = IoFacts {
                    focused: app_focused,
                    protected: false,
                    visible: app_visible,
                    other_focused: desk.focus.is_some(),
                    hammering: tr.hammering(),
                    active: tr.rate_bps >= IO_ACTIVE_BPS,
                    held: self.lab.io_held(&rel),
                };
                if io_qos_want(true, f, io_psi, lvl) {
                    let mb_s = (tr.rate_bps / MIB as f64).round() as u64;
                    let reason = if f.hammering {
                        format!("disk {mb_s} MB/s")
                    } else if io_psi >= IO_PSI_QOS {
                        format!("io pressure {io_psi:.1}%")
                    } else {
                        lvl.as_str().to_string()
                    };
                    // io.max write cap: only with the io controller delegated,
                    // a known physical root disk, and real desktop victim
                    // I/O contention (not the writer's own dirty-page iowait).
                    let cap_allowed = !self.lab.io_max_in_cooldown() || cap_io_psi >= IO_PSI_IO_MAX_SEVERE;
                    let io_max = match self.root_blk_dev.as_deref() {
                        Some(dev)
                            if self.io_delegated
                                && cap_allowed
                                && io_max_want_fs(&self.root_io_sched, self.btrfs_root, cap_io_psi, lvl, tr.writes_hammering()) =>
                        {
                            Some(dev.to_string())
                        }
                        _ => None,
                    };
                    let io_max_reason =
                        format!("{} desktop io psi {:.0}%", self.root_io_sched, cap_io_psi).trim_start().to_string();
                    let skip_ioprio = !self.root_io_sched.is_empty() && !io_prio_supported(&self.root_io_sched);
                    let own = if skip_ioprio {
                        Vec::new()
                    } else {
                        own.unwrap_or_else(|| own_pids(&pids, IOPRIO_PIDS_PER_SCOPE))
                    };
                    io_targets.insert(
                        rel.clone(),
                        IoTarget { pids: own, label: lbl.clone(), reason, mb_s, io_max, io_max_reason, skip_ioprio },
                    );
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
            } else if lvl == Level::Calm {
                if rule == Some("pin") || mode == "conservative" {
                    Policy { squeeze: false, reclaim: None }
                } else {
                    Policy {
                        squeeze: false,
                        reclaim: calm_browser_reclaim(
                            class,
                            browser_electron,
                            app_focused,
                            app_visible,
                            stat.inactive_anon,
                            avail_pct,
                            avail_mb_now,
                            proactive_swp,
                            &p,
                        ),
                    }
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
        // Rootless per-TID E-core uclamp_max + deepened nice (+5 -> +10) on Chromium
        // background renderers (works both on hybrid P+E and homogeneous x86 CPUs).
        self.last_bg_renderer_pids = bg_renderer_targets.keys().copied().collect();
        let bg_uclamp = if scx_on || !app_nap_on { None } else { bg_renderer_uclamp_max_units(ecore) };
        self.sync_bg_renderer_uclamp(&bg_renderer_targets, bg_uclamp);
        self.sync_bg_renderer_nice(&bg_renderer_targets, !scx_on && app_nap_on);
        // Performance Lab: I/O QoS, frame guard, focus boost.
        let mut live_lab = LiveLab { persist: true };
        if lab.io_qos {
            self.lab.io_sync(&mut live_lab, &io_targets, &mut self.events);
            self.lab.io_max_calm_tick(&mut live_lab, cap_io_psi);
        } else if !self.lab.saved_io_prio.is_empty()
            || !self.lab.saved_ioprio_pids.is_empty()
            || !self.lab.saved_io_max.is_empty()
            || !self.lab.saved_io_ctrl.is_empty()
            || self.lab.io_qos_count() > 0
        {
            let n = self.lab.io_release_all(&mut live_lab);
            eprintln!("governor: I/O QoS off, restored {n} I/O priorit(ies) / io.max cap(s)");
        }
        if !lab.io_qos {
            self.io_track.clear();
        }
        let (fg_load, fg_calm, fg_reason) = frame_guard_inputs(self.cpu_load, cpu_psi, lvl, io_psi, &self.fg_load);
        self.lab
            .frame_guard_tick(&mut live_lab, lab.frame_guard, fg_load, fg_calm, &fg_reason, now, &mut self.events);
        let fg_app = desk.focus_comm.clone().unwrap_or_default();
        let fb_busy = self.cpu_load && desk.focus.is_some();
        self.lab
            .focus_boost_tick(&mut live_lab, lab.focus_boost, fb_busy, &fg_app, now, &mut self.events);
        // Focus Latency Lane: UI/active-renderer/GPU P-core uclamp_min (hybrid >= 4 P-cores)
        // and calibrated EEVDF 2.0 ms slice under CPU contention (base slice >= 2.5 ms).
        // Zero idle battery cost: under default App Nap both lanes stay off when `!cpu_busy`,
        // activating automatically under contention (Focus Boost keeps uclamp_min on always).
        let focus_p32 = desk.focus.and_then(|p| u32::try_from(p).ok());
        let lane_uclamp = lab.focus_boost || (app_nap_on && self.cpu_busy);
        let lane_slice = lab.focus_boost || app_nap_on;
        if scx_on || (!lane_uclamp && !lane_slice) {
            self.sync_focus_uclamp(None, None);
            self.sync_focus_slice(None, None);
        } else {
            self.sync_focus_uclamp(focus_p32, focus_uclamp_target(lane_uclamp, topo));
            let s_want = focus_slice_target(lane_slice, self.cpu_busy, topo, self.default_slice_ns);
            self.sync_focus_slice(focus_p32, s_want);
        }
        // Heterogeneous P+E CPUs: keep session.slice threads (compositor + shell)
        // above E-core capacity via sched_setattr(2) when permitted by pref and
        // topology (auto-skipped on <= 2 P-core SoCs such as MacBook Neo / A18 Pro).
        // Under sched_ext the BPF scheduler places threads itself: never fight
        // it with per-thread uclamp (memory, I/O and timer knobs still run).
        self.apply_session_task_uclamp(if scx_on { None } else { session_uclamp_target(&session_boost_mode, topo) });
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
        self.io_track.retain(|k, _| live.contains(k));
        self.lab.io_retain(&live);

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
        self.nudge = if (zram_full && (disk_swp >= 256 || lvl != Level::Calm))
            || (disk_swp >= 1024 && lvl == Level::Critical)
        {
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
        // Two-pass order: probe process leaders across ALL target PIDs first so
        // the 512-thread cap never starves main threads behind multi-threaded renderers.
        let mut pending: Vec<(String, u32, u32, u64, u64, Option<(u64, u64)>)> = Vec::new();
        let mut readable_pids: Vec<(u32, u64)> = Vec::new();
        for (&pid, &want_ns) in targets {
            if self.saved_timerslack_tids.len() + pending.len() >= 512 {
                break;
            }
            let Some(start) = thread_start_time(pid, pid) else {
                continue;
            };
            let leader_key = format!("{pid}:{pid}:{start}");
            if self.timerslack_failed.contains(&leader_key) {
                continue;
            }
            let Some(cur) = read_timerslack_ns(pid, pid) else {
                self.timerslack_failed.insert(leader_key);
                continue;
            };
            readable_pids.push((pid, want_ns));
            let prev = self.saved_timerslack_tids.get(&leader_key).copied();
            let ours = prev.is_some_and(|(_, w)| cur == w);
            if !ours && prev.is_some() {
                self.saved_timerslack_tids.remove(&leader_key);
            }
            if !((ours && cur == want_ns) || (!ours && cur >= want_ns)) {
                let rollback = if ours { prev } else { None };
                let orig = rollback.map(|(o, _)| o).unwrap_or(cur);
                pending.push((leader_key, pid, pid, orig, want_ns, rollback));
            }
        }
        for (pid, want_ns) in readable_pids {
            if self.saved_timerslack_tids.len() + pending.len() >= 512 {
                break;
            }
            let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
                continue;
            };
            let mut added = 0usize;
            for ent in rd.flatten().take(64) {
                if added >= 24 || self.saved_timerslack_tids.len() + pending.len() >= 512 {
                    break;
                }
                let Some(tid) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                if tid == pid {
                    continue;
                }
                let tcomm = read_trim(&format!("/proc/{pid}/task/{tid}/comm")).unwrap_or_default();
                if is_audio_thread_comm(&tcomm) {
                    continue;
                }
                let Some(tst) = thread_start_time(pid, tid) else {
                    continue;
                };
                let key = format!("{pid}:{tid}:{tst}");
                if self.timerslack_failed.contains(&key) {
                    continue;
                }
                let Some(tcur) = read_timerslack_ns(pid, tid) else {
                    self.timerslack_failed.insert(key);
                    continue;
                };
                added += 1;
                let prev = self.saved_timerslack_tids.get(&key).copied();
                let ours = prev.is_some_and(|(_, w)| tcur == w);
                if !ours && prev.is_some() {
                    self.saved_timerslack_tids.remove(&key);
                }
                if ours && tcur == want_ns {
                    continue;
                }
                // A child thread cloned by an already-slacked renderer inherits
                // `default_timer_slack_ns == want_ns`: track it with Linux default
                // 50_000 ns so tab-focus / governor-off restores it cleanly.
                let pid_owned = self
                    .saved_timerslack_tids
                    .keys()
                    .any(|k| parse_tid_key(k).is_some_and(|(p, _, _)| p == pid));
                if !ours && tcur >= want_ns {
                    if pid_owned && tcur == want_ns {
                        pending.push((key, pid, tid, 50_000, want_ns, None));
                    }
                    continue;
                }
                let rollback = if ours { prev } else { None };
                let orig = rollback.map(|(o, _)| o).unwrap_or(tcur);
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

    fn focus_ui_threads_cached(&mut self, pid: u32) -> Vec<(u32, u32, u64)> {
        if let Some((st, nt)) = proc_start_and_nthreads(pid) {
            let (scope_n, nice_h) = scope_nice_fingerprint(pid);
            let sig = (pid, st, nt, scope_n, nice_h);
            if let Some((cached_sig, ref list)) = self.focus_threads_cache {
                if cached_sig == sig {
                    return list.clone();
                }
            }
            let list = focus_ui_threads(pid);
            self.focus_threads_cache = Some((sig, list.clone()));
            return list;
        }
        self.focus_threads_cache = None;
        Vec::new()
    }

    fn sync_focus_uclamp(&mut self, pid: Option<u32>, target: Option<u32>) {
        let threads = match (pid, target) {
            (Some(p), Some(_)) => self.focus_ui_threads_cached(p),
            _ => Vec::new(),
        };
        let want_keys: BTreeSet<String> = threads
            .iter()
            .map(|(tp, tid, st)| format!("{tp}:{tid}:{st}"))
            .collect();
        let mut stale = BTreeMap::new();
        for (k, &v) in &self.saved_focus_uclamp_tids {
            let keep = target == Some(v.1) && want_keys.contains(k);
            if !keep {
                stale.insert(k.clone(), v);
            }
        }
        if !stale.is_empty() {
            let (_, rem) = release_session_task_uclamp(&stale);
            for k in stale.keys() {
                if !rem.contains_key(k) {
                    self.saved_focus_uclamp_tids.remove(k);
                }
            }
            let _ = self.persist();
        }
        let Some(want) = target else {
            self.focus_uclamp_failed.clear();
            return;
        };
        if pid.is_none() {
            self.focus_uclamp_failed.clear();
            return;
        }
        if self.focus_uclamp_failed.len() > 256 {
            self.focus_uclamp_failed.clear();
        }
        let mut pending: Vec<(String, u32, u32, Option<(u32, u32)>)> = Vec::new();
        for (tp, tid, st) in threads {
            let key = format!("{tp}:{tid}:{st}");
            if self.focus_uclamp_failed.contains(&key) {
                continue;
            }
            if let Some(&(_, w)) = self.saved_focus_uclamp_tids.get(&key) {
                if w == want {
                    continue;
                }
            }
            let Some(cur) = crate::sys::get_task_uclamp_min(tid) else {
                continue;
            };
            let prev = self.saved_focus_uclamp_tids.get(&key).copied();
            let ours = prev.is_some_and(|(_, w)| cur == w);
            if !ours && cur != 0 {
                continue;
            }
            let orig = if ours { prev.map(|(o, _)| o).unwrap_or(0) } else { cur };
            pending.push((key, tid, orig, if ours { prev } else { None }));
        }
        if pending.is_empty() {
            return;
        }
        for (k, _, orig, _) in &pending {
            self.saved_focus_uclamp_tids.insert(k.clone(), (*orig, want));
        }
        if !self.persist() {
            for (k, _, _, prev) in pending {
                if let Some(pv) = prev {
                    self.saved_focus_uclamp_tids.insert(k, pv);
                } else {
                    self.saved_focus_uclamp_tids.remove(&k);
                }
            }
            return;
        }
        let mut failed = false;
        for (k, tid, _, prev) in pending {
            if !crate::sys::set_task_uclamp_min(tid, want) {
                failed = true;
                self.focus_uclamp_failed.insert(k.clone());
                if let Some(pv) = prev {
                    self.saved_focus_uclamp_tids.insert(k, pv);
                } else {
                    self.saved_focus_uclamp_tids.remove(&k);
                }
            }
        }
        if failed {
            let _ = self.persist();
        }
    }

    fn sync_focus_slice(&mut self, pid: Option<u32>, target_ns: Option<u64>) {
        let threads = match (pid, target_ns) {
            (Some(p), Some(_)) => self.focus_ui_threads_cached(p),
            _ => Vec::new(),
        };
        let want_keys: BTreeSet<String> = threads
            .iter()
            .map(|(tp, tid, st)| format!("{tp}:{tid}:{st}"))
            .collect();
        let mut stale = BTreeMap::new();
        for (k, &v) in &self.saved_focus_slice_tids {
            let keep = target_ns == Some(v.1) && want_keys.contains(k);
            if !keep {
                stale.insert(k.clone(), v);
            }
        }
        if !stale.is_empty() {
            let (_, rem) = release_sched_slice_tids(&stale, self.default_slice_ns);
            for k in stale.keys() {
                if !rem.contains_key(k) {
                    self.saved_focus_slice_tids.remove(k);
                }
            }
            let _ = self.persist();
        }
        let Some(want) = target_ns else {
            self.focus_slice_failed.clear();
            return;
        };
        if pid.is_none() {
            self.focus_slice_failed.clear();
            return;
        }
        if self.focus_slice_failed.len() > 256 {
            self.focus_slice_failed.clear();
        }
        let mut pending: Vec<(String, u32, u64, Option<(u64, u64)>)> = Vec::new();
        for (tp, tid, st) in threads {
            let key = format!("{tp}:{tid}:{st}");
            if self.focus_slice_failed.contains(&key) {
                continue;
            }
            if let Some(&(_, w)) = self.saved_focus_slice_tids.get(&key) {
                if w == want {
                    continue;
                }
            }
            let Some(cur) = crate::sys::get_task_sched_slice(tid) else {
                continue;
            };
            if cur <= want {
                continue;
            }
            let prev = self.saved_focus_slice_tids.get(&key).copied();
            let ours = prev.is_some_and(|(_, w)| cur == w);
            let orig = if ours { prev.map(|(o, _)| o).unwrap_or(cur) } else { cur };
            pending.push((key, tid, orig, if ours { prev } else { None }));
        }
        if pending.is_empty() {
            return;
        }
        for (k, _, orig, _) in &pending {
            self.saved_focus_slice_tids.insert(k.clone(), (*orig, want));
        }
        if !self.persist() {
            for (k, _, _, prev) in pending {
                if let Some(pv) = prev {
                    self.saved_focus_slice_tids.insert(k, pv);
                } else {
                    self.saved_focus_slice_tids.remove(&k);
                }
            }
            return;
        }
        let mut failed = false;
        for (k, tid, _, prev) in pending {
            if !crate::sys::set_task_sched_slice(tid, want) {
                failed = true;
                self.focus_slice_failed.insert(k.clone());
                if let Some(pv) = prev {
                    self.saved_focus_slice_tids.insert(k, pv);
                } else {
                    self.saved_focus_slice_tids.remove(&k);
                }
            }
        }
        if failed {
            let _ = self.persist();
        }
    }

    /// Rootless per-TID E-core `uclamp_max` containment for Chromium/Electron
    /// background renderers (`nice > 0`, unlocked by `LimitNICE=20`).
    /// Restores immediately when Chromium raises the tab back to `nice <= 0`.
    /// Deepen Chromium/Electron background renderer `nice` from +5 to +10
    /// (EEVDF share vs active nice-0 tab goes from 3.1:1 to 9.3:1) inside a
    /// single browser cgroup — works on both hybrid Apple Silicon and x86_64.
    /// Chromium restores `nice 0` itself on tab focus (permitted by LimitNICE=20).
    fn sync_bg_renderer_nice(&mut self, targets: &BTreeMap<u32, u64>, active: bool) {
        let mut stale: OwnedNice = BTreeMap::new();
        for (k, &v) in &self.saved_bg_renderer_nice {
            let keep = active
                && parse_pid_start_key(k).is_some_and(|(p, st)| targets.get(&p) == Some(&st));
            if !keep {
                stale.insert(k.clone(), v);
            }
        }
        if !stale.is_empty() {
            let (_, rem) = release_bg_renderer_nice(&stale);
            let mut removed = 0usize;
            for k in stale.keys() {
                if !rem.contains_key(k) && self.saved_bg_renderer_nice.remove(k).is_some() {
                    removed += 1;
                }
            }
            if removed > 0 {
                let _ = self.persist();
            }
        }
        if !active || targets.is_empty() {
            return;
        }
        let mut pending: Vec<(String, u32, i32, Option<(i32, i32)>)> = Vec::new();
        for (&pid, &st) in targets {
            if self.saved_bg_renderer_nice.len() + pending.len() >= 128 {
                break;
            }
            let key = format!("{pid}:{st}");
            if self.saved_bg_renderer_nice.get(&key).is_some_and(|&(_, w)| w == BG_RENDERER_NICE) {
                continue;
            }
            let Some((cur_nice, cur_st)) = proc_nice_and_start(pid) else {
                continue;
            };
            if cur_st != st || cur_nice <= 0 || cur_nice >= BG_RENDERER_NICE {
                continue;
            }
            // Require RLIMIT_NICE soft limit >= 20 so `10 -> orig` rollback on
            // governor=off is guaranteed reversible (and never touches inherited
            // `nice -n 5` processes under RLIMIT_NICE=0).
            if !pid_allows_nice_restore(pid) {
                continue;
            }
            let prev = self.saved_bg_renderer_nice.get(&key).copied();
            pending.push((key, pid, cur_nice, prev));
        }
        if pending.is_empty() {
            return;
        }
        for (k, _, orig, _) in &pending {
            self.saved_bg_renderer_nice.insert(k.clone(), (*orig, BG_RENDERER_NICE));
        }
        if !self.persist() {
            for (k, _, _, prev) in pending {
                if let Some(pv) = prev {
                    self.saved_bg_renderer_nice.insert(k, pv);
                } else {
                    self.saved_bg_renderer_nice.remove(&k);
                }
            }
            return;
        }
        let mut failed = false;
        for (k, pid, orig, prev) in pending {
            // Re-verify nice immediately after persist() so we never clobber a
            // tab that Chromium promoted back to nice 0 during the JSON write.
            let still_same = proc_nice_and_start(pid).is_some_and(|(n, _)| n == orig);
            if !still_same || !crate::sys::set_process_nice(pid, BG_RENDERER_NICE) {
                failed = true;
                if let Some(pv) = prev {
                    self.saved_bg_renderer_nice.insert(k, pv);
                } else {
                    self.saved_bg_renderer_nice.remove(&k);
                }
            }
        }
        if failed {
            let _ = self.persist();
        }
    }

    fn sync_bg_renderer_uclamp(&mut self, targets: &BTreeMap<u32, u64>, want_opt: Option<u32>) {
        let mut stale: OwnedTids = BTreeMap::new();
        for (k, &v) in &self.saved_bg_renderer_uclamp_tids {
            let keep = want_opt.is_some_and(|w| w == v.1)
                && parse_tid_key(k).is_some_and(|(p, _, _)| targets.contains_key(&p));
            if !keep {
                stale.insert(k.clone(), v);
            }
        }
        if !stale.is_empty() {
            let (_, rem) = release_task_uclamp_max(&stale);
            for k in stale.keys() {
                if !rem.contains_key(k) {
                    self.saved_bg_renderer_uclamp_tids.remove(k);
                }
            }
            let _ = self.persist();
        }
        let Some(want) = want_opt else {
            self.bg_renderer_failed.clear();
            return;
        };
        if targets.is_empty() {
            return;
        }
        if self.bg_renderer_failed.len() > 512 {
            self.bg_renderer_failed.clear();
        }
        // Two-pass scan: clamp EVERY renderer leader thread (`tid == pid`,
        // `CrRendererMain` V8 JS main thread) first before spending budget on
        // worker threads, and detect `clone()`-inherited `cur == want` so child
        // threads record `orig = 1024` instead of poisoning restore with `want`.
        let mut owned_pids: BTreeSet<u32> = self
            .saved_bg_renderer_uclamp_tids
            .keys()
            .filter_map(|k| parse_tid_key(k).map(|(p, _, _)| p))
            .collect();
        let mut pending: Vec<(String, u32, u32, Option<(u32, u32)>)> = Vec::new();
        let mut queued_keys: BTreeSet<String> = BTreeSet::new();
        let focus_owned: BTreeSet<String> = self.saved_focus_uclamp_tids.keys().cloned().collect();
        let consider_tid = |pid: u32, tid: u32, saved: &OwnedTids, failed: &mut BTreeSet<String>, owned_pids: &mut BTreeSet<u32>, pending: &mut Vec<(String, u32, u32, Option<(u32, u32)>)>, queued_keys: &mut BTreeSet<String>| {
            if saved.len() + pending.len() >= 256 {
                return;
            }
            let tcomm = read_trim(&format!("/proc/{pid}/task/{tid}/comm")).unwrap_or_default();
            if is_audio_thread_comm(&tcomm) {
                return;
            }
            let Some(st) = thread_start_time(pid, tid) else {
                return;
            };
            let key = format!("{pid}:{tid}:{st}");
            if failed.contains(&key) || queued_keys.contains(&key) || focus_owned.contains(&key) {
                return;
            }
            if saved.get(&key).is_some_and(|&(_, w)| w == want) {
                return;
            }
            let Some(cur) = crate::sys::get_task_uclamp_max(tid) else {
                failed.insert(key);
                return;
            };
            let prev = saved.get(&key).copied();
            let ours = prev.is_some_and(|(_, w)| cur == w);
            if !ours && cur < want {
                return; // respect tighter external clamp
            }
            // If a child thread inherited `cur == want` via `clone()` from an
            // already-clamped leader, record `orig = 1024` (reset) instead of `want`.
            let orig = if ours {
                prev.map(|(o, _)| o).unwrap_or(1024)
            } else if cur == want && owned_pids.contains(&pid) {
                1024
            } else {
                cur
            };
            owned_pids.insert(pid);
            queued_keys.insert(key.clone());
            pending.push((key, tid, orig, if ours { prev } else { None }));
        };
        // Pass 1: leader threads (`tid == pid`) across all background renderers.
        for (&pid, _) in targets {
            consider_tid(
                pid,
                pid,
                &self.saved_bg_renderer_uclamp_tids,
                &mut self.bg_renderer_failed,
                &mut owned_pids,
                &mut pending,
                &mut queued_keys,
            );
        }
        // Pass 2: worker threads up to the 256-TID budget.
        for (&pid, _) in targets {
            if self.saved_bg_renderer_uclamp_tids.len() + pending.len() >= 256 {
                break;
            }
            let Ok(rd) = fs::read_dir(format!("/proc/{pid}/task")) else {
                continue;
            };
            for ent in rd.flatten().take(32) {
                if self.saved_bg_renderer_uclamp_tids.len() + pending.len() >= 256 {
                    break;
                }
                let Some(tid) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                if tid == pid {
                    continue;
                }
                consider_tid(
                    pid,
                    tid,
                    &self.saved_bg_renderer_uclamp_tids,
                    &mut self.bg_renderer_failed,
                    &mut owned_pids,
                    &mut pending,
                    &mut queued_keys,
                );
            }
        }
        if pending.is_empty() {
            return;
        }
        for (k, _, orig, _) in &pending {
            self.saved_bg_renderer_uclamp_tids.insert(k.clone(), (*orig, want));
        }
        if !self.persist() {
            for (k, _, _, prev) in pending {
                if let Some(pv) = prev {
                    self.saved_bg_renderer_uclamp_tids.insert(k, pv);
                } else {
                    self.saved_bg_renderer_uclamp_tids.remove(&k);
                }
            }
            return;
        }
        let mut failed = false;
        for (k, tid, _, prev) in pending {
            if !crate::sys::set_task_uclamp_max(tid, want) {
                failed = true;
                self.bg_renderer_failed.insert(k.clone());
                if let Some(pv) = prev {
                    self.saved_bg_renderer_uclamp_tids.insert(k, pv);
                } else {
                    self.saved_bg_renderer_uclamp_tids.remove(&k);
                }
            }
        }
        if failed {
            let _ = self.persist();
        }
    }

    fn apply_session_task_uclamp(&mut self, target: Option<u32>) {
        match target {
            None => {
                self.session_tid_failed.clear();
                self.session_sig.clear();
                self.session_scan_ticks = 0;
                if !self.saved_session_tids.is_empty() {
                    let (_, rem) = release_session_task_uclamp(&self.saved_session_tids);
                    self.saved_session_tids = rem;
                    let _ = self.persist();
                }
            }
            Some(want) => {
                // Memoize session.slice process thread counts: skip full /proc/PID/task
                // + sched_getattr walks when unchanged, doing a periodic refresh every 60 s.
                self.session_scan_ticks = self.session_scan_ticks.saturating_add(1);
                let sig = session_slice_signature();
                let all_at_want = !self.saved_session_tids.is_empty()
                    && self.saved_session_tids.values().all(|&(_, w)| w == want);
                if sig == self.session_sig && all_at_want && self.session_scan_ticks < 30 {
                    return;
                }
                self.session_sig = sig;
                self.session_scan_ticks = 0;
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
        self.last_status_json.borrow_mut().clear();
        self.last_status_flush.set(None);
        *self.last_status_meta.borrow_mut() = None;
        let mut v = read_state();
        v["saved"] = saved_json(&self.saved);
        v["saved_cpu"] = saved_json(&self.saved_cpu);
        v["saved_cpu_idle"] = saved_json(&self.saved_cpu_idle);
        v["saved_uclamp"] = saved_str_json(&self.saved_uclamp);
        v["saved_uclamp_min"] = saved_str_json(&self.saved_uclamp_min);
        v["saved_session_uclamp_tids"] = saved_tids_json(&self.saved_session_tids);
        v["saved_timerslack_tids"] = saved_slack_json(&self.saved_timerslack_tids);
        v["saved_focus_uclamp_tids"] = saved_tids_json(&self.saved_focus_uclamp_tids);
        v["saved_focus_slice_tids"] = saved_slack_json(&self.saved_focus_slice_tids);
        v["saved_bg_renderer_uclamp_tids"] = saved_tids_json(&self.saved_bg_renderer_uclamp_tids);
        v["saved_bg_renderer_nice"] = saved_nice_json(&self.saved_bg_renderer_nice);
        v["saved_ctrl"] = ctrl_json(&self.saved_ctrl);
        self.lab.write_into(&mut v);
        write_state(&v)
    }

    fn write_status(
        &mut self,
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
            "saved_focus_uclamp_tids": saved_tids_json(&self.saved_focus_uclamp_tids),
            "saved_focus_slice_tids": saved_slack_json(&self.saved_focus_slice_tids),
            "saved_bg_renderer_uclamp_tids": saved_tids_json(&self.saved_bg_renderer_uclamp_tids),
            "saved_bg_renderer_nice": saved_nice_json(&self.saved_bg_renderer_nice),
            "saved_ctrl": ctrl_json(&self.saved_ctrl),
            "limited": lim,
            "napped": nap,
            "events": evs,
            "stall_ms_5m": json!({"some": stall_some_ms, "full": stall_full_ms}),
            "nudge": self.nudge.clone(),
            "timerslack_count": self.saved_timerslack_tids.len() as u64,
            "bg_renderer_count": self.saved_bg_renderer_uclamp_tids.len() as u64,
            "cpu_idle_count": self.saved_cpu_idle.len() as u64,
            "sched_ext": sched_ext_active(),
            "filecache_guard": self.fc_guard,
            "refault_mb_s": (self.refault_rate * 10.0).round() / 10.0,
            "cpu_busy": self.cpu_busy,
            "reclaimed_mb": self.reclaimed_total / MIB,
            "io_qos_count": self.lab.io_qos_count(),
            "io_psi_some10": round2(self.io_psi),
            "frame_guard_active": self.lab.frame_guard_active,
            "focus_boost_active": self.lab.focus_boost_active,
            "io_delegated": self.io_delegated,
            "btrfs_root": self.btrfs_root,
            "root_io_sched": self.root_io_sched.clone(),
            "io_max_count": self.lab.io_max_count(),
            "sched_ext_ops": self.sched_ext_ops.clone(),
            "frame_guard_reason": self.lab.frame_guard_reason.clone(),
        });
        self.lab.write_into(&mut v);
        if let Some(low) = &self.legacy_saved_low {
            v["saved_low"] = low.clone();
        }
        // Always refresh the in-process RAM cache for `watch --stream` (0 syscalls,
        // built outside the mutex so stream readers always see fresh status).
        let live_status = status_json_from_value(&v);
        if let Ok(mut g) = CACHED_STATUS_JSON.lock() {
            *g = Some(live_status);
        }
        // Structural dedup key strips volatile float tails (`io_psi_some10`,
        // `refault_mb_s`, `stall_ms_5m`) in-place (zero deep clone) so calm float
        // decay doesn't rewrite `governor.json` 30 times/min. Flush immediately on
        // structural change or external file mutation, and at most every 30 s.
        let (orig_io_psi, orig_refault, orig_stall) = if let Value::Object(obj) = &mut v {
            (
                obj.insert("io_psi_some10".into(), Value::Null),
                obj.insert("refault_mb_s".into(), Value::Null),
                obj.insert("stall_ms_5m".into(), Value::Null),
            )
        } else {
            (None, None, None)
        };
        let struct_key = v.to_string();
        if let Value::Object(obj) = &mut v {
            if let Some(val) = orig_io_psi {
                obj.insert("io_psi_some10".into(), val);
            }
            if let Some(val) = orig_refault {
                obj.insert("refault_mb_s".into(), val);
            }
            if let Some(val) = orig_stall {
                obj.insert("stall_ms_5m".into(), val);
            }
        }
        let struct_changed = struct_key != *self.last_status_json.borrow();
        let rt_dir = runtime();
        let ext_changed = !struct_changed
            && rt_dir
                .as_ref()
                .and_then(|d| d.meta_key(STATE))
                != *self.last_status_meta.borrow();
        let stale_flush = self
            .last_status_flush
            .get()
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
        if struct_changed || ext_changed || stale_flush {
            let serialized = v.to_string();
            if let Some(d) = rt_dir {
                if d.write_atomic_fast(STATE, serialized.as_bytes()).is_ok() {
                    *self.last_status_json.borrow_mut() = struct_key;
                    self.last_status_flush.set(Some(Instant::now()));
                    *self.last_status_meta.borrow_mut() = d.meta_key(STATE);
                }
            }
        }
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
    let mut focused_browser_cand: Option<(String, u64)> = None;
    for rel in leaves() {
        if Instant::now() >= deadline {
            break;
        }
        let pids = procs(&rel);
        if pids.is_empty() {
            continue;
        }
        let comms: Vec<String> = pids.iter().map(|p| comm(*p)).collect();
        if leaf_rule(&comms, &rules) == Some("pin") {
            continue;
        }
        let is_focus = focus.is_some_and(|f| pids.contains(&f));
        if is_focus {
            // Emergency pre-freeze sweep: gently reclaim cold inactive_anon
            // (swappiness=max, never file cache) from a focused browser/Electron
            // scope so gigabytes of idle tabs compress BEFORE freezing bystanders.
            if aggressive && is_browser_or_electron(&comms, &unit_of(&rel)) {
                let st = read_scope_stat(&rel);
                if st.inactive_anon >= 256 * MIB {
                    let cap = (st.inactive_anon as f64 * 0.35) as u64;
                    if cap >= p.min_leaf_bytes() {
                        focused_browser_cand = Some((rel, cap));
                    }
                }
            }
            continue;
        }
        let (class, _, _) = desk.facts(&rel, &pids, &comms);
        let cur = read_u64(&rel, "memory.current");
        if cur >= p.min_leaf_bytes() && sweep_eligible(class, aggressive) {
            cands.push((rel, cur));
        }
    }
    cands.sort_by_key(|c| std::cmp::Reverse(c.1));
    let (mut requested, mut total, mut touched) = sweep_passes(&mut cands, p.sweep_budget_bytes(), p.min_leaf_bytes(), deadline, |rel, chunk| {
        cg_reclaim(rel, chunk, SWAPPINESS_CRITICAL).freed
    });
    if let Some((frel, fcap)) = focused_browser_cand {
        // Gate focused-browser anon reclaim strictly on FREE ZRAM (never spill
        // active browser pages onto disk /swap/swapfile when zram is already full).
        let (_, zfree_mb) = crate::zram_stats();
        let zram_room = zfree_mb.saturating_sub(256) * MIB;
        let rem_budget = p.sweep_budget_bytes().saturating_sub(requested).min(fcap).min(zram_room);
        if rem_budget >= 32 * MIB && Instant::now() < deadline {
            let mut fc = [(frel, rem_budget)];
            let (fr, ft, fn_) = sweep_passes(&mut fc, rem_budget, 32 * MIB, deadline, |rel, chunk| {
                cg_reclaim(rel, chunk, SWAPPINESS_ANON_ONLY).swapped
            });
            requested = requested.saturating_add(fr);
            total = total.saturating_add(ft);
            touched = touched.saturating_add(fn_);
        }
    }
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
    let lab = LabPrefs::current();
    let onoff = |b: bool| if b { "on" } else { "off" };
    println!(
        "performance lab: io qos {} ({} scope(s) idle, io pressure {:.2}%, io controller {}, btrfs root {})  timerslack {}  frame guard {} ({})  focus boost {} ({})",
        onoff(lab.io_qos),
        st["io_qos_count"].as_u64().unwrap_or(0),
        io_psi_some10(),
        if io_delegated() { "delegated" } else { "not delegated: per-process ioprio" },
        if btrfs_root() { "yes" } else { "no" },
        onoff(lab.timerslack),
        onoff(lab.frame_guard),
        if st["frame_guard_active"].as_bool().unwrap_or(false) { "active" } else { "idle" },
        onoff(lab.focus_boost),
        if st["focus_boost_active"].as_bool().unwrap_or(false) { "performance profile held" } else { "idle" },
    );
    let (rdev, rsched) = crate::sys::read_root_block_io();
    println!(
        "root disk: {} (scheduler {})  io.max caps: {}  sched_ext: {}  frame guard reason: {}",
        rdev.as_deref().unwrap_or("unknown"),
        if rsched.is_empty() { "unknown" } else { rsched.as_str() },
        st["saved_io_max"].as_object().map(|m| m.len()).unwrap_or(0),
        crate::sys::read_sched_ext_ops().unwrap_or_else(|| "off".into()),
        st["frame_guard_reason"].as_str().unwrap_or("none"),
    );
    let root = format!("{}/", user_root());
    let short = |k: &str| k.strip_prefix(&root).unwrap_or(k).to_string();
    for (k, v) in load_saved_u64(&st, "saved_cpu", "100") {
        println!("  cpu.weight {} (was {}) on {}", v.1, v.0, short(&k));
    }
    for k in load_saved_ctrl(&st) {
        println!("  cpu controller switched on in {}", short(&k));
    }
    for k in load_saved_io_ctrl(&st) {
        println!("  io controller switched on in {}", short(&k));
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
/// A blk-mq scheduler name as `/sys/block/*/queue/scheduler` prints it
/// (`""` = unknown).
fn valid_sched_name(s: &str) -> bool {
    s.len() <= 32 && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

pub fn status_json() -> String {
    let v = read_state();
    status_json_from_value(&v)
}

fn status_json_from_value(v: &Value) -> String {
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
        "reclaimed_mb": v["reclaimed_mb"].as_u64().unwrap_or(0),
        "io_qos_count": v["io_qos_count"].as_u64().unwrap_or(0).min(4096),
        "io_psi_some10": round2(v["io_psi_some10"].as_f64().filter(|r| r.is_finite()).unwrap_or(0.0).clamp(0.0, 100.0)),
        "frame_guard_active": v["frame_guard_active"].as_bool().unwrap_or(false),
        "focus_boost_active": v["focus_boost_active"].as_bool().unwrap_or(false),
        "io_delegated": v["io_delegated"].as_bool().unwrap_or(false),
        "btrfs_root": v["btrfs_root"].as_bool().unwrap_or(false),
        "root_io_sched": v["root_io_sched"].as_str().filter(|s| valid_sched_name(s)).unwrap_or(""),
        "io_max_count": v["io_max_count"].as_u64().unwrap_or(0).min(4096),
        "sched_ext_ops": v["sched_ext_ops"]
            .as_str()
            .and_then(|o| crate::sys::parse_sched_ext_ops(Some("enabled"), Some(o)))
            .map(Value::from)
            .unwrap_or(Value::Null),
        "frame_guard_reason": v["frame_guard_reason"].as_str().map(|r| Value::from(crate::cap_str(r))).unwrap_or(Value::Null)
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
        assert_eq!(classify("/u/app.slice/pipewire.service", &s(&["pipewire"]), false, false, false), Class::Protected);
        assert_eq!(classify("/u/app.slice/hermes-gateway.service", &s(&["hermes"]), false, false, false), Class::Service);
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
        // workingset_restore_file is a subset of workingset_refault_file; must not be double-counted.
        assert_eq!(
            parse_refault_file("nr_free_pages 12\nworkingset_refault_file 100\nworkingset_restore_file 42\n"),
            Some(100)
        );
        assert_eq!(parse_refault_file("nr_free_pages 12\n"), None);

        // vm.swappiness=1 and 4 GiB of free zram: on at 4 MiB/s, holds down to 1.
        assert!(!refault_guard(false, 3.9, "auto", Some(1), 4096));
        assert!(refault_guard(false, 4.0, "auto", Some(1), 4096));
        assert!(refault_guard(true, 1.0, "auto", Some(1), 4096));
        assert!(!refault_guard(true, 0.9, "auto", Some(1), 4096));
        // Proactive reacts earlier.
        assert!(refault_guard(false, 2.0, "proactive", Some(1), 4096));
        assert!(!refault_guard(false, 2.0, "auto", Some(1), 4096));
        // Conservative, off, swappiness > 10, unreadable swappiness, or < 1 GiB free swap never run it.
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
    fn v08_audio_focus_ui_and_slice_helpers() {
        assert!(is_audio_thread_comm("AudioThread"));
        assert!(is_audio_thread_comm("pipewire-media"));
        assert!(is_audio_thread_comm("pw-data-loop"));
        assert!(is_audio_thread_comm("CubebUtils"));
        assert!(is_audio_thread_comm("ALSoftP0"));
        assert!(!is_audio_thread_comm("Chrome_IOThread"));
        assert!(!is_audio_thread_comm("chromium"));

        assert!(is_focus_ui_thread_comm("Compositor"));
        assert!(is_focus_ui_thread_comm("VizCompositorTh"));
        assert!(is_focus_ui_thread_comm("CrGpuMain"));
        assert!(!is_focus_ui_thread_comm("CompositorTileW"));
        assert!(is_focus_ui_thread_comm("RenderThread"));
        assert!(is_focus_ui_thread_comm("renderer")); // Ghostty lowercase
        assert!(!is_focus_ui_thread_comm("ThreadPoolForeg"));

        assert!(is_media_or_comms_comm("spotify"));
        assert!(is_media_or_comms_comm("Discord"));
        assert!(is_media_or_comms_comm("obs"));
        assert!(is_media_or_comms_comm("mpv"));
        assert!(!is_media_or_comms_comm("chromium"));
        assert!(!is_media_or_comms_comm("code"));

        assert_eq!(focus_uclamp_target(false, Some((46, 8))), None);
        assert_eq!(focus_uclamp_target(true, Some((46, 2))), None);
        assert_eq!(focus_uclamp_target(true, None), None);
        if read_trim("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor").as_deref() != Some("performance") {
            assert_eq!(focus_uclamp_target(true, Some((46, 8))), session_uclamp_min_units(Some(46)));
        }

        // 2.0 ms calibrated EEVDF slice: works on both hybrid AND homogeneous CPUs
        // whenever focus_boost + cpu_busy + default slice >= 2.5 ms.
        assert_eq!(focus_slice_target(true, true, Some((46, 8)), Some(2_800_000)), Some(2_000_000));
        assert_eq!(focus_slice_target(true, true, Some((46, 2)), Some(2_800_000)), Some(2_000_000));
        assert_eq!(focus_slice_target(true, true, None, Some(2_800_000)), Some(2_000_000));
        assert_eq!(focus_slice_target(true, true, Some((46, 8)), Some(2_000_000)), None); // BORE 2.0 ms
        assert_eq!(focus_slice_target(true, false, Some((46, 8)), Some(2_800_000)), None);
        assert_eq!(focus_slice_target(false, true, Some((46, 8)), Some(2_800_000)), None);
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
        // Under CPU contention in Calm: hidden unfocused apps yield weight-only
        // (25, no uclamp/timerslack) after CPU_BUSY_NAP_IDLE_S (20 s) so foreground
        // gets ~80%+ share while background audio/downloads stay safe.
        let calm_busy = QosTarget { cpu_weight: Some(CPU_WEIGHT_BATCH_ELEVATED), uclamp_max_pct: None };
        assert_eq!(q(Class::Interactive, Level::Calm, true, hidden(19), "auto"), QosTarget::NONE);
        assert_eq!(q(Class::Helper, Level::Calm, true, hidden(999), "auto"), calm_busy);
        assert_eq!(q(Class::Interactive, Level::Calm, true, hidden(999), "auto"), calm_busy);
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
    fn v09_consejo_fixes_scope_focus_nice_and_persistence() {
        // Two separate Chromium scopes: PID 100 (focused, visible on ws 1) and
        // PID 200 (unfocused, hidden on ws 2), plus windowless helper PID 300.
        let mut windowed = BTreeSet::new();
        windowed.insert(100);
        windowed.insert(200);
        let mut windowed_comms = BTreeSet::new();
        windowed_comms.insert("chromium".to_string());
        let mut visible = BTreeSet::new();
        visible.insert(100);
        let mut visible_comms = BTreeSet::new();
        visible_comms.insert("chromium".to_string());
        let desk = Desktop {
            blind: false,
            windowed,
            windowed_comms,
            visible,
            visible_comms,
            focus_rank: BTreeMap::new(),
            focus_rank_comm: BTreeMap::new(),
            focus_state: FocusState::Window(100),
            focus: Some(100),
            focus_comm: Some("chromium".to_string()),
        };
        let chr = vec!["chromium".to_string()];
        // Scope 1 (owns focused PID 100): Foreground, focused, visible.
        let (c1, fp1, af1) = desk.facts("/user.slice/app-chrome1.scope", &[100, 101], &chr);
        assert_eq!(c1, Class::Foreground);
        assert!(fp1 && af1);
        assert!(desk.app_visible(&[100, 101], &chr));
        // Scope 2 (owns hidden window PID 200): Interactive, NOT focused, NOT visible!
        let (c2, fp2, af2) = desk.facts("/user.slice/app-chrome2.scope", &[200, 201], &chr);
        assert_eq!(c2, Class::Interactive);
        assert!(!fp2 && !af2);
        assert!(!desk.app_visible(&[200, 201], &chr));
        // Scope 3 (windowless helper with same comm): still inherits focus & visibility.
        let (_c3, fp3, af3) = desk.facts("/user.slice/app-chrome-helper.scope", &[300], &chr);
        assert!(!fp3 && af3);
        assert!(desk.app_visible(&[300], &chr));

        // Saved nice map round-trip and validation (rejects negative/out-of-range).
        let mut m = OwnedNice::new();
        m.insert("1234:99999".to_string(), (5, BG_RENDERER_NICE));
        let v = json!({
            "saved_bg_renderer_nice": saved_nice_json(&m),
        });
        let loaded = load_saved_nice_key(&v, "saved_bg_renderer_nice");
        assert_eq!(loaded.get("1234:99999"), Some(&(5, 10)));
        assert_eq!(parse_pid_start_key("1234:99999"), Some((1234, 99999)));
        assert_eq!(parse_pid_start_key("bad"), None);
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

        // v0.9 MiB/s refault unit fix: a few 16 KiB page faults (e.g. 16 pages in 2 s = 0.125 MiB/s)
        // must NEVER disable focused-browser reclaim or trigger backoff; a real 12 MiB/s burst MUST.
        let mut ls_u = ScopeLoopState::default();
        let st0 = ScopeStat { anon: 2048 * MIB, inactive_anon: 1024 * MIB, refault_anon: 100, ..Default::default() };
        ls_u.observe(&st0, now);
        let st_tiny = ScopeStat { refault_anon: 116, ..st0 };
        ls_u.observe(&st_tiny, now + Duration::from_secs(2));
        assert!(!ls_u.in_backoff(now + Duration::from_secs(3)));
        assert!(ls_u.bound_chunk(64 * MIB, &st_tiny, Level::Elevated, true, 512 * MIB) > 0);
        // Real 16 MiB refault burst triggers backoff and zeros focused-browser chunk.
        let pages_16m = (16 * MIB) / crate::sys::page_size();
        let st_burst = ScopeStat { refault_anon: 116 + pages_16m, ..st0 };
        ls_u.observe(&st_burst, now + Duration::from_secs(4));
        assert!(ls_u.in_backoff(now + Duration::from_secs(5)));
        assert_eq!(ls_u.bound_chunk(64 * MIB, &st_burst, Level::Elevated, true, 512 * MIB), 0);

        // v0.9 calm browser trickle, session render thread filter, and Chromium nice>0 renderer detection.
        assert!(calm_browser_reclaim(Class::Foreground, true, false, false, 512 * MIB, 42.0, 4096, 4096, &p).is_some());
        assert!(calm_browser_reclaim(Class::Foreground, true, true, false, 512 * MIB, 42.0, 4096, 4096, &p).is_none());
        assert!(calm_browser_reclaim(Class::Foreground, true, false, true, 512 * MIB, 42.0, 4096, 4096, &p).is_none());
        assert!(calm_browser_reclaim(Class::Foreground, true, false, false, 512 * MIB, 42.0, 12000, 4096, &p).is_none());
        assert!(calm_browser_reclaim(Class::Foreground, true, false, false, 512 * MIB, 60.0, 4096, 4096, &p).is_none());
        assert!(calm_browser_reclaim(Class::Foreground, false, false, false, 512 * MIB, 42.0, 4096, 4096, &p).is_none());
        assert!(is_session_render_thread_comm("QSGRenderThread"));
        assert!(!is_session_render_thread_comm("QThread"));
        assert!(!is_session_render_thread_comm("QProcessManager"));
        assert!(is_chromium_bg_candidate_cmdline("/opt/google/chrome/chrome --type=renderer --renderer-client-id=112"));
        assert!(!is_chromium_bg_candidate_cmdline("/opt/google/chrome/chrome --type=gpu-process"));
        assert!(!is_chromium_bg_candidate_cmdline("/opt/google/chrome/chrome --type=renderer --top-chrome-webui"));
        assert!(!is_chromium_bg_candidate_cmdline("/opt/google/chrome/chrome --type=renderer --extension-process"));
        assert_eq!(
            parse_stat_nice_and_start("1234 (chrome) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 25 5 18 0 987654 100"),
            Some((5, 987654))
        );
        assert_eq!(bg_renderer_uclamp_max_units(Some(35)), Some(358));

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

#[cfg(test)]
mod lab_tests {
    use super::*;
    use crate::sys::{ioprio_value, IOPRIO_CLASS_BE, IOPRIO_CLASS_RT, IOPRIO_IDLE};

    const SIG: &str = "abc123_1700000000_42";

    /// In-memory system: every write asserts the ownership it changes was
    /// persisted first.
    #[derive(Default)]
    struct Fake {
        io_class: BTreeMap<String, String>,
        ioprio: BTreeMap<u32, i32>,
        start: BTreeMap<u32, u64>,
        ioprio_deny: BTreeSet<u32>,
        hypr: BTreeMap<String, i64>,
        sig: Option<String>,
        hypr_fail: bool,
        power: Option<String>,
        ac: bool,
        persisted: Option<PerfLab>,
        persist_fail: bool,
        writes: Vec<String>,
        /// cgroup -> io.max text (absent = no io.max file there).
        io_max: BTreeMap<String, String>,
        io_max_fail: bool,
        /// cgroup -> `cgroup.controllers` / `cgroup.subtree_control` text.
        ctrls: BTreeMap<String, String>,
        subtree: BTreeMap<String, String>,
        /// cgroup -> errno its next `cgroup.subtree_control` write fails with.
        subtree_errno: BTreeMap<String, i32>,
        /// Leaf scopes that get io.max / io.prio.class once their parent
        /// lists `io` in its `cgroup.subtree_control`.
        io_leaves: BTreeSet<String>,
    }

    impl Fake {
        fn new() -> Fake {
            let mut f = Fake { sig: Some(SIG.into()), ac: true, ..Default::default() };
            f.hypr.insert(HYPR_DIRECT_SCANOUT.into(), 0);
            f.hypr.insert(HYPR_BLUR.into(), 1);
            f.hypr.insert(HYPR_SHADOW.into(), 1);
            f.power = Some("balanced".into());
            f
        }
        fn proc(&mut self, pid: u32, start: u64, prio: i32) {
            self.start.insert(pid, start);
            self.ioprio.insert(pid, prio);
        }
        fn saved(&self) -> PerfLab {
            self.persisted.clone().unwrap_or_default()
        }
    }

    impl LabBackend for Fake {
        fn io_prio_class_get(&mut self, rel: &str) -> Option<String> {
            self.io_class.get(rel).cloned()
        }
        fn io_prio_class_set(&mut self, rel: &str, v: &str) -> bool {
            if v == "idle" {
                assert_eq!(
                    self.saved().saved_io_prio.get(rel).map(|(_, w)| w.as_str()),
                    Some("idle"),
                    "io.prio.class written before its original was persisted"
                );
            }
            self.writes.push(format!("io.prio.class {rel}={v}"));
            self.io_class.insert(rel.into(), v.into());
            true
        }
        fn io_max_get(&mut self, rel: &str) -> Option<String> {
            self.io_max.get(rel).cloned()
        }
        fn io_max_set(&mut self, rel: &str, line: &str) -> bool {
            if self.io_max_fail || !self.io_max.contains_key(rel) {
                return false;
            }
            let (dev, v) = line.split_once(' ').expect("`<dev> wbps=<v>`");
            let w = v.strip_prefix("wbps=").expect("only wbps is ever written");
            if w != "max" {
                assert_eq!(w, IO_MAX_WBPS.to_string());
                assert_eq!(
                    self.saved().saved_io_max.get(rel).map(String::as_str),
                    Some(dev),
                    "io.max written before its ownership was persisted"
                );
            }
            self.writes.push(format!("io.max {rel}={line}"));
            // The kernel drops a device's line once every limit is max.
            let mut lines: Vec<String> =
                self.io_max[rel].lines().filter(|l| !l.starts_with(&format!("{dev} "))).map(str::to_string).collect();
            if w != "max" {
                lines.push(format!("{dev} rbps=max wbps={w} riops=max wiops=max"));
            }
            self.io_max.insert(rel.into(), lines.join("\n"));
            true
        }
        fn ioprio_get(&mut self, pid: u32) -> Option<i32> {
            self.ioprio.get(&pid).copied()
        }
        fn ioprio_set(&mut self, pid: u32, v: i32) -> bool {
            if self.ioprio_deny.contains(&pid) || !self.ioprio.contains_key(&pid) {
                return false;
            }
            if v == IOPRIO_IDLE {
                let key = format!("{pid}:{}", self.start[&pid]);
                assert!(self.saved().saved_ioprio_pids.contains_key(&key), "ioprio written before persist");
            }
            self.writes.push(format!("ioprio {pid}={v}"));
            self.ioprio.insert(pid, v);
            true
        }
        fn start_time(&mut self, pid: u32) -> Option<u64> {
            self.start.get(&pid).copied()
        }
        fn hypr_get(&mut self, key: &str) -> Option<i64> {
            self.sig.as_ref()?;
            self.hypr.get(key).copied()
        }
        fn hypr_set(&mut self, key: &str, v: i64) -> bool {
            if self.hypr_fail || self.sig.is_none() {
                return false;
            }
            let (_, want) = hypr_spec(key).unwrap();
            if v == want {
                assert!(self.saved().saved_hypr_opts.contains_key(key), "{key} set before persist");
            }
            self.writes.push(format!("hypr {key}={v}"));
            self.hypr.insert(key.into(), v);
            true
        }
        fn hypr_sig(&mut self) -> Option<String> {
            self.sig.clone()
        }
        fn power_get(&mut self) -> Option<String> {
            self.power.clone()
        }
        fn power_set(&mut self, profile: &str) -> bool {
            if profile == "performance" {
                assert!(self.saved().saved_power_profile.is_some(), "profile changed before persist");
                assert!(self.ac, "power profile changed on battery");
            }
            self.writes.push(format!("power {profile}"));
            self.power = Some(profile.into());
            true
        }
        fn on_ac(&mut self) -> bool {
            self.ac
        }
        fn cg_has_ctrl(&mut self, rel: &str, file: &str, name: &str) -> bool {
            let m = match file {
                "cgroup.controllers" => &self.ctrls,
                "cgroup.subtree_control" => &self.subtree,
                _ => panic!("unexpected {file}"),
            };
            m.get(rel).is_some_and(|t| t.split_whitespace().any(|c| c == name))
        }
        fn io_subtree_set(&mut self, rel: &str, v: &str) -> Result<(), i32> {
            if v == "+io" {
                assert!(self.saved().saved_io_ctrl.contains(rel), "+io written before its ownership was persisted");
            }
            if let Some(e) = self.subtree_errno.get(rel) {
                return Err(*e);
            }
            self.writes.push(format!("subtree {rel}={v}"));
            let mut ctl: Vec<String> = self
                .subtree
                .get(rel)
                .map(|t| t.split_whitespace().filter(|c| *c != "io").map(str::to_string).collect())
                .unwrap_or_default();
            if v == "+io" {
                ctl.push("io".into());
                ctl.sort();
                // The children now have io available...
                let kids: Vec<String> =
                    self.ctrls.keys().filter(|k| parent_of(k) == rel).cloned().collect();
                for k in kids {
                    let c = self.ctrls.get_mut(&k).unwrap();
                    if !c.split_whitespace().any(|x| x == "io") {
                        c.push_str(" io");
                    }
                }
                // ...and a leaf right below gets its io files.
                let leaves: Vec<String> = self.io_leaves.iter().filter(|k| parent_of(k) == rel).cloned().collect();
                for k in leaves {
                    self.io_max.entry(k.clone()).or_default();
                    self.io_class.entry(k).or_insert_with(|| "no-change".into());
                }
            } else {
                let leaves: Vec<String> = self.io_leaves.iter().filter(|k| parent_of(k) == rel).cloned().collect();
                for k in leaves {
                    self.io_max.remove(&k);
                    self.io_class.remove(&k);
                }
            }
            self.subtree.insert(rel.into(), ctl.join(" "));
            Ok(())
        }
        fn persist(&mut self, lab: &PerfLab) -> bool {
            if self.persist_fail {
                return false;
            }
            self.persisted = Some(lab.clone());
            true
        }
    }

    fn rel(name: &str) -> String {
        format!("{}/app.slice/{name}", user_root())
    }

    fn target(pids: &[u32]) -> IoTarget {
        IoTarget { pids: pids.to_vec(), label: "rsync".into(), reason: "disk 40 MB/s".into(), mb_s: 40, ..Default::default() }
    }

    const DEV: &str = "259:0";

    /// A target the tick decided to cap with io.max on DEV.
    fn capped(pids: &[u32]) -> IoTarget {
        IoTarget { io_max: Some(DEV.into()), io_max_reason: "none io psi 17%".into(), ..target(pids) }
    }

    fn io_max_events(ev: &VecDeque<GovEvent>) -> usize {
        ev.iter().filter(|e| e.kind == "io_max").count()
    }

    fn be4() -> i32 {
        ioprio_value(IOPRIO_CLASS_BE, 4)
    }

    #[test]
    fn io_stat_and_proc_io_parsing() {
        let io = "8:0 rbytes=1048576 wbytes=2097152 rios=10 wios=20 dbytes=0 dios=0\n\
                  259:0 rbytes=100 wbytes=50 rios=1 wios=1 dbytes=9 dios=1\n";
        assert_eq!(parse_io_stat_bytes(io), Some(1048576 + 2097152 + 150));
        assert_eq!(parse_io_stat_bytes(""), None);
        assert_eq!(parse_io_stat_bytes("8:0 rios=1 wios=2"), None);
        // dbytes (discards) never count.
        assert_eq!(parse_io_stat_bytes("8:0 rbytes=0 wbytes=0 dbytes=999"), Some(0));
        let pio = "rchar: 999\nwchar: 999\nsyscr: 1\nsyscw: 1\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n";
        assert_eq!(parse_proc_io_bytes(pio), Some(12288));
        assert_eq!(parse_proc_io_bytes("rchar: 5\n"), None);
    }

    #[test]
    fn io_pressure_parsing_rounds_to_two_decimals() {
        let t = "some avg10=2.346 avg60=1.00 avg300=0.50 total=123\nfull avg10=9.99 avg60=0 avg300=0 total=1\n";
        assert_eq!(parse_io_psi_some10(t), 2.35);
        assert_eq!(parse_io_psi_some10("full avg10=3.00 avg60=0 avg300=0 total=1"), 0.0);
        assert_eq!(parse_io_psi_some10(""), 0.0);
        assert_eq!(parse_io_psi_some10("some avg10=250.0 avg60=0 avg300=0 total=1"), 100.0);
        assert_eq!(round2(f64::NAN), 0.0);
    }

    #[test]
    fn root_filesystem_and_ac_power_detection() {
        let m = "proc /proc proc rw 0 0\n/dev/nvme0n1p2 / btrfs rw,subvol=/@ 0 0\n/dev/nvme0n1p1 /boot vfat rw 0 0\n";
        assert_eq!(root_fstype(m).as_deref(), Some("btrfs"));
        assert_eq!(root_fstype("overlay / overlay rw 0 0\n/dev/x / ext4 rw 0 0\n").as_deref(), Some("ext4"));
        assert_eq!(root_fstype("proc /proc proc rw 0 0\n"), None);
        let s = |k: &str, scope: Option<&str>, on: Option<u8>| (k.to_string(), scope.map(str::to_string), on);
        // Desktop: only peripheral (Device-scope) batteries.
        assert!(on_ac_from(&[s("Battery", Some("Device"), None), s("Battery", Some("Device"), Some(0))]));
        assert!(on_ac_from(&[]));
        // Laptop on battery / on the adapter / USB-C PD / unknown adapter state.
        assert!(!on_ac_from(&[s("Battery", None, None), s("Mains", None, Some(0))]));
        assert!(on_ac_from(&[s("Battery", None, None), s("Mains", None, Some(1))]));
        assert!(on_ac_from(&[s("Battery", Some("System"), None), s("USB", None, Some(1))]));
        assert!(!on_ac_from(&[s("Battery", None, None), s("Mains", None, None)]));
        // A charging mouse dock is not the machine's adapter.
        assert!(!on_ac_from(&[s("Battery", None, None), s("USB", Some("Device"), Some(1))]));
    }

    #[test]
    fn io_rate_tracking_needs_sustained_hammering() {
        let t0 = Instant::now();
        let mut tr = IoTrack::default();
        let at = |s: u64| t0 + Duration::from_secs(s);
        tr.observe(BTreeMap::from([(10, 0), (11, 0)]), at(0));
        assert!(!tr.hammering());
        // 2 s, pid 10 wrote 20 MiB (10 MiB/s), pid 11 vanished, pid 12 is new.
        tr.observe(BTreeMap::from([(10, 20 * MIB), (12, 900 * MIB)]), at(2));
        assert!((tr.rate_bps - 10.0 * MIB as f64).abs() < 1.0);
        assert!(!tr.hammering(), "one hot tick is not sustained");
        tr.observe(BTreeMap::from([(10, 40 * MIB), (12, 900 * MIB)]), at(4));
        assert!(tr.hammering());
        tr.observe(BTreeMap::from([(10, 41 * MIB), (12, 900 * MIB)]), at(6));
        assert!(!tr.hammering(), "0.5 MiB/s ends the streak");
        assert!(tr.rate_bps >= IO_ACTIVE_BPS);
        // A counter going backwards (cgroup recreated) contributes nothing.
        assert_eq!(io_delta_bytes(&BTreeMap::from([(0, 100)]), &BTreeMap::from([(0, 50)])), 0);
    }

    #[test]
    fn io_qos_decision() {
        let bg = IoFacts { other_focused: true, ..Default::default() };
        let hog = IoFacts { hammering: true, active: true, ..bg };
        assert!(io_qos_want(true, hog, 0.0, Level::Calm));
        assert!(!io_qos_want(false, hog, 9.0, Level::Critical), "pref off");
        assert!(!io_qos_want(true, IoFacts { focused: true, ..hog }, 9.0, Level::Critical));
        assert!(!io_qos_want(true, IoFacts { protected: true, ..hog }, 9.0, Level::Critical));
        // Nobody focused: a hog alone is not demoted, unless already held.
        let alone = IoFacts { other_focused: false, ..hog };
        assert!(!io_qos_want(true, alone, 0.0, Level::Calm));
        assert!(io_qos_want(true, IoFacts { held: true, ..alone }, 0.0, Level::Calm));
        // Contention: any disk-active hidden background scope.
        let active = IoFacts { active: true, ..bg };
        assert!(!io_qos_want(true, active, 1.99, Level::Calm));
        assert!(io_qos_want(true, active, 2.0, Level::Calm));
        assert!(io_qos_want(true, active, 0.0, Level::Elevated));
        assert!(!io_qos_want(true, IoFacts { visible: true, ..active }, 5.0, Level::Critical));
        assert!(!io_qos_want(true, bg, 5.0, Level::Critical), "no disk activity: left alone");
        // Held: kept while contended, released once quiet AND calm.
        let held = IoFacts { held: true, ..bg };
        assert!(io_qos_want(true, held, 3.0, Level::Calm));
        assert!(!io_qos_want(true, held, 0.5, Level::Calm));
    }

    #[test]
    fn io_qos_applies_idle_records_first_and_restores_on_focus() {
        let mut f = Fake::new();
        let r = rel("app-rsync-1.scope");
        f.io_class.insert(r.clone(), "no-change".into());
        f.proc(100, 5000, 0);
        f.proc(101, 5001, be4());
        f.proc(102, 5002, ioprio_value(IOPRIO_CLASS_RT, 0)); // never taken over
        f.proc(103, 5003, IOPRIO_IDLE); // already idle: nothing to own
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let targets = BTreeMap::from([(r.clone(), target(&[100, 101, 102, 103]))]);
        lab.io_sync(&mut f, &targets, &mut ev);
        assert_eq!(f.io_class[&r], "idle");
        assert_eq!(f.ioprio[&100], IOPRIO_IDLE);
        assert_eq!(f.ioprio[&101], IOPRIO_IDLE);
        assert_eq!(f.ioprio[&102], ioprio_value(IOPRIO_CLASS_RT, 0));
        assert_eq!(lab.io_qos_count(), 1);
        assert_eq!(lab.saved_io_prio[&r], ("no-change".to_string(), "idle".to_string()));
        assert_eq!(lab.saved_ioprio_pids["100:5000"], (0, IOPRIO_IDLE));
        assert_eq!(lab.saved_ioprio_pids["101:5001"], (be4(), IOPRIO_IDLE));
        assert!(!lab.saved_ioprio_pids.contains_key("102:5002"));
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].kind, "io_idle");
        assert_eq!(ev[0].mb, 40);
        // Next tick: still a target, no new event, no rewrite.
        let n = f.writes.len();
        lab.io_sync(&mut f, &targets, &mut ev);
        assert_eq!((ev.len(), f.writes.len()), (1, n));
        // Focus: everything back at once.
        assert!(lab.io_release_scope(&mut f, &r, Some(&BTreeSet::from([100, 101]))));
        assert_eq!(f.io_class[&r], "no-change");
        assert_eq!(f.ioprio[&100], 0);
        assert_eq!(f.ioprio[&101], be4());
        assert_eq!(lab.io_qos_count(), 0);
        assert!(lab.is_empty());
        assert!(f.saved().is_empty(), "restoration persisted");
    }

    #[test]
    fn io_qos_never_restores_reused_or_changed_pids() {
        let mut f = Fake::new();
        let r = rel("app-build-2.scope");
        f.proc(200, 7000, 0);
        f.proc(201, 7001, 0);
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        lab.io_sync(&mut f, &BTreeMap::from([(r.clone(), target(&[200, 201]))]), &mut ev);
        // pid 200 exited and was reused; pid 201 was re-niced by the user.
        f.proc(200, 9999, IOPRIO_IDLE);
        f.ioprio.insert(201, be4());
        // Calm again / pref off: no targets.
        lab.io_sync(&mut f, &BTreeMap::new(), &mut ev);
        assert_eq!(f.ioprio[&200], IOPRIO_IDLE, "a reused pid is never touched");
        assert_eq!(f.ioprio[&201], be4(), "a value changed since is theirs");
        assert!(lab.is_empty());
        assert_eq!(lab.io_qos_count(), 0);
    }

    #[test]
    fn io_qos_caps_pids_and_rolls_back_when_persist_fails() {
        let mut f = Fake::new();
        let r = rel("app-many-3.scope");
        let pids: Vec<u32> = (1000..1100).collect();
        for &p in &pids {
            f.proc(p, p as u64, 0);
        }
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        f.persist_fail = true;
        lab.io_sync(&mut f, &BTreeMap::from([(r.clone(), target(&pids))]), &mut ev);
        assert!(lab.is_empty() && f.writes.is_empty(), "nothing written without recorded ownership");
        assert_eq!(lab.io_qos_count(), 0);
        assert!(ev.is_empty());
        f.persist_fail = false;
        lab.io_sync(&mut f, &BTreeMap::from([(r.clone(), target(&pids))]), &mut ev);
        assert_eq!(lab.saved_ioprio_pids.len(), IOPRIO_PIDS_PER_SCOPE);
        // A denied pid (EPERM: not ours) is dropped and not retried.
        let mut g = Fake::new();
        g.proc(5, 5, 0);
        g.ioprio_deny.insert(5);
        let mut lab2 = PerfLab::default();
        lab2.io_sync(&mut g, &BTreeMap::from([(r.clone(), target(&[5]))]), &mut ev);
        assert!(lab2.saved_ioprio_pids.is_empty());
        assert!(lab2.ioprio_failed.contains("5:5"));
    }

    #[test]
    fn io_qos_toggle_off_restores_everything() {
        let mut f = Fake::new();
        let (a, b) = (rel("app-a-1.scope"), rel("app-b-2.scope"));
        f.io_class.insert(a.clone(), "restrict-to-be".into());
        f.proc(300, 1, be4());
        f.proc(301, 2, 0);
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        lab.io_sync(
            &mut f,
            &BTreeMap::from([(a.clone(), target(&[300])), (b.clone(), target(&[301]))]),
            &mut ev,
        );
        assert_eq!(lab.io_qos_count(), 2);
        assert_eq!(lab.io_release_all(&mut f), 3);
        assert_eq!(f.io_class[&a], "restrict-to-be");
        assert_eq!((f.ioprio[&300], f.ioprio[&301]), (be4(), 0));
        assert_eq!(lab.io_qos_count(), 0);
        assert!(lab.is_empty() && f.saved().is_empty());
    }

    #[test]
    fn lab_state_round_trips_and_is_validated() {
        let mut lab = PerfLab::default();
        let r = rel("app-x-9.scope");
        lab.saved_io_prio.insert(r.clone(), ("no-change".into(), "idle".into()));
        lab.saved_ioprio_pids.insert("42:777".into(), (be4(), IOPRIO_IDLE));
        lab.saved_hypr_opts.insert(HYPR_BLUR.into(), 1);
        lab.saved_hypr_opts.insert(HYPR_DIRECT_SCANOUT.into(), 2);
        lab.hypr_sig = Some(SIG.into());
        lab.saved_power_profile = Some("balanced".into());
        let mut v = json!({});
        lab.write_into(&mut v);
        let back = PerfLab::load(&crate::json::from_str(&v.to_string()).unwrap());
        assert_eq!(back.saved_io_prio, lab.saved_io_prio);
        assert_eq!(back.saved_ioprio_pids, lab.saved_ioprio_pids);
        assert_eq!(back.saved_hypr_opts, lab.saved_hypr_opts);
        assert_eq!(back.hypr_sig.as_deref(), Some(SIG));
        assert_eq!(back.saved_power_profile.as_deref(), Some("balanced"));
        assert!(back.focus_boost_active);
        let bad = crate::json::from_str(
            r#"{"saved_io_prio": {"/etc": {"orig": "no-change", "wrote": "idle"}},
                "saved_ioprio_pids": {"0:1": {"orig": 0, "wrote": 24576}, "7:x": {"orig": 0, "wrote": 24576},
                                      "8:1": {"orig": 8192, "wrote": 24576}},
                "saved_hypr_opts": {"misc:vfr": 1, "decoration:blur:enabled": 5},
                "saved_hypr_sig": "../../etc",
                "saved_power_profile": "performance"}"#,
        )
        .unwrap();
        let b = PerfLab::load(&bad);
        assert!(b.is_empty(), "{b:?}");
        assert!(b.hypr_sig.is_none() && !b.focus_boost_active);
        // Cross-engine compatibility: Python's {orig, wrote} object shapes.
        let py_fmt = crate::json::from_str(
            r#"{"saved_hypr_opts": {"decoration:blur:enabled": {"orig": "1", "wrote": "0"},
                                    "render:direct_scanout": {"orig": "0", "wrote": "1"}},
                "saved_hypr_sig": "abc_1234",
                "saved_power_profile": {"orig": "balanced", "wrote": "performance"}}"#,
        )
        .unwrap();
        let py = PerfLab::load(&py_fmt);
        assert_eq!(py.saved_hypr_opts.get(HYPR_BLUR), Some(&1));
        assert_eq!(py.saved_hypr_opts.get(HYPR_DIRECT_SCANOUT), Some(&0));
        assert_eq!(py.hypr_sig.as_deref(), Some("abc_1234"));
        assert_eq!(py.saved_power_profile.as_deref(), Some("balanced"));
        assert!(py.focus_boost_active);
    }

    #[test]
    fn focus_boost_persistent_marker_survives_reboot() {
        clear_persistent_power_orig();
        write_persistent_power_orig("balanced");
        let rec = PerfLab::load(&json!({}));
        assert_eq!(rec.saved_power_profile.as_deref(), Some("balanced"));
        assert!(rec.focus_boost_active);
        clear_persistent_power_orig();
        let after = PerfLab::load(&json!({}));
        assert!(after.saved_power_profile.is_none());
        assert!(!after.focus_boost_active);
    }

    #[test]
    fn io_max_periodic_probe_breaks_self_sustaining_cap() {
        let mut f = Fake::new();
        let r = rel("app-writer-99.scope");
        f.io_max.insert(r.clone(), String::new());
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let mut t = target(&[]);
        t.io_max = Some("259:0".into());
        t.io_max_reason = "kyber io psi 6%".into();
        lab.io_sync(&mut f, &BTreeMap::from([(r.clone(), t)]), &mut ev);
        assert_eq!(lab.io_max_count(), 1);
        // Under severe pressure (15%), the cap holds even past 15 ticks.
        for _ in 0..16 {
            assert_eq!(lab.io_max_calm_tick(&mut f, 15.0), 0);
        }
        assert_eq!(lab.io_max_count(), 1);
        // Once below severe (6%), the next tick triggers the probe release
        // and arms the post-probe cooldown (> avg10 10s window).
        assert_eq!(lab.io_max_calm_tick(&mut f, 6.0), 1);
        assert_eq!(lab.io_max_count(), 0);
        assert!(lab.io_max_in_cooldown());
        assert_eq!(f.io_max[&r], "");
        assert_eq!(f.writes.last().map(String::as_str), Some(format!("io.max {r}=259:0 wbps=max").as_str()));
        for _ in 0..(IO_MAX_PROBE_COOLDOWN_TICKS - 1) {
            assert_eq!(lab.io_max_calm_tick(&mut f, 6.0), 0);
            assert!(lab.io_max_in_cooldown());
        }
        assert_eq!(lab.io_max_calm_tick(&mut f, 6.0), 0);
        assert!(!lab.io_max_in_cooldown());
    }

    #[test]
    fn lone_writer_with_calm_desktop_victims_never_caps() {
        // Lone writer pushes system-wide /proc/pressure/io to 25%, while
        // session.slice and focused app io.pressure stay at 0.0%: must NOT cap.
        let v = victim_io_psi(Some(0.0), Some(0.0), 25.0);
        assert_eq!(v, 0.0);
        assert!(!io_max_want("kyber", v, Level::Calm, true));
        assert!(!io_max_want("none", v, Level::Critical, true));
        // Focused app stalls at 6% while session is calm: caps on kyber.
        let v2 = victim_io_psi(Some(0.0), Some(6.0), 25.0);
        assert_eq!(v2, 6.0);
        assert!(io_max_want("kyber", v2, Level::Calm, true));
        // Non-cgroupv2 fallback when neither cgroup io.pressure is readable.
        assert_eq!(victim_io_psi(None, None, 18.0), 18.0);
    }

    #[test]
    fn hypr_runtime_lua_is_built_from_the_key_table_only() {
        assert_eq!(
            hypr_lua(HYPR_DIRECT_SCANOUT, 1).as_deref(),
            Some("hl.config({ render = { direct_scanout = 1 } })")
        );
        assert_eq!(
            hypr_lua(HYPR_BLUR, 0).as_deref(),
            Some("hl.config({ decoration = { blur = { enabled = false } } })")
        );
        assert_eq!(
            hypr_lua(HYPR_SHADOW, 1).as_deref(),
            Some("hl.config({ decoration = { shadow = { enabled = true } } })")
        );
        assert_eq!(hypr_lua("misc:enable_anr_dialog", 0), None);
        assert_eq!(hypr_lua(HYPR_DIRECT_SCANOUT, 99).as_deref(), Some("hl.config({ render = { direct_scanout = 2 } })"));
        for (k, _, _) in HYPR_KEYS {
            assert!(crate::hypr::valid_option(k));
            assert!(crate::hypr::safe_command(&hypr_lua(k, 1).unwrap()));
        }
    }

    #[test]
    fn frame_guard_transitions_and_exact_restore() {
        let mut f = Fake::new();
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // On, calm: only direct scanout.
        lab.frame_guard_tick(&mut f, true, false, true, "", at(0), &mut ev);
        assert_eq!(f.hypr[HYPR_DIRECT_SCANOUT], 1);
        assert_eq!(f.hypr[HYPR_BLUR], 1);
        assert!(!lab.frame_guard_active && ev.is_empty());
        assert_eq!(f.saved().saved_hypr_opts.get(HYPR_DIRECT_SCANOUT), Some(&0));
        assert_eq!(f.saved().hypr_sig.as_deref(), Some(SIG));
        // Load: blur and shadows off, one event.
        lab.frame_guard_tick(&mut f, true, true, false, "cpu pressure 40%", at(2), &mut ev);
        assert_eq!((f.hypr[HYPR_BLUR], f.hypr[HYPR_SHADOW]), (0, 0));
        assert!(lab.frame_guard_active);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].kind, "frame_guard");
        lab.frame_guard_tick(&mut f, true, true, false, "x", at(4), &mut ev);
        assert_eq!(ev.len(), 1);
        // Calm for less than 10 s, interrupted, then 10 s.
        lab.frame_guard_tick(&mut f, true, false, true, "", at(6), &mut ev);
        lab.frame_guard_tick(&mut f, true, false, true, "", at(14), &mut ev);
        assert!(lab.frame_guard_active);
        lab.frame_guard_tick(&mut f, true, false, false, "", at(15), &mut ev); // not calm: timer reset
        lab.frame_guard_tick(&mut f, true, false, true, "", at(16), &mut ev);
        lab.frame_guard_tick(&mut f, true, false, true, "", at(25), &mut ev);
        assert!(lab.frame_guard_active);
        lab.frame_guard_tick(&mut f, true, false, true, "", at(26), &mut ev);
        assert!(!lab.frame_guard_active);
        assert_eq!((f.hypr[HYPR_BLUR], f.hypr[HYPR_SHADOW]), (1, 1));
        assert_eq!(f.hypr[HYPR_DIRECT_SCANOUT], 1, "direct scanout stays while the guard is on");
        // Toggle off: everything back, map cleared.
        lab.frame_guard_tick(&mut f, true, true, false, "x", at(30), &mut ev);
        lab.frame_guard_tick(&mut f, false, true, false, "x", at(32), &mut ev);
        assert_eq!(f.hypr[HYPR_DIRECT_SCANOUT], 0);
        assert_eq!((f.hypr[HYPR_BLUR], f.hypr[HYPR_SHADOW]), (1, 1));
        assert!(lab.saved_hypr_opts.is_empty() && !lab.frame_guard_active);
        assert!(f.saved().saved_hypr_opts.is_empty() && f.saved().hypr_sig.is_none());
    }

    #[test]
    fn frame_guard_respects_user_changes_and_compositor_restarts() {
        let mut f = Fake::new();
        f.hypr.insert(HYPR_SHADOW.into(), 0); // user runs without shadows
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let t0 = Instant::now();
        lab.frame_guard_tick(&mut f, true, true, false, "x", t0, &mut ev);
        assert!(lab.saved_hypr_opts.contains_key(HYPR_BLUR));
        assert!(!lab.saved_hypr_opts.contains_key(HYPR_SHADOW), "already off: nothing to own");
        // The user turns blur back on by hand: theirs, never reverted by release.
        f.hypr.insert(HYPR_BLUR.into(), 1);
        lab.hypr_release_all(&mut f);
        assert_eq!(f.hypr[HYPR_BLUR], 1);
        assert_eq!(f.hypr[HYPR_SHADOW], 0);
        assert_eq!(f.hypr[HYPR_DIRECT_SCANOUT], 0, "ours, restored");
        // A new compositor instance never had our values: forgotten, not written.
        lab.frame_guard_tick(&mut f, true, true, false, "x", t0, &mut ev);
        assert!(!lab.saved_hypr_opts.is_empty());
        f.sig = Some("def456_1700000001_7".into());
        f.hypr.insert(HYPR_DIRECT_SCANOUT.into(), 1);
        let n = f.writes.len();
        lab.hypr_release_all(&mut f);
        assert_eq!(f.writes.len(), n);
        assert!(lab.saved_hypr_opts.is_empty());
        // A failed set leaves no ownership behind.
        let mut g = Fake::new();
        g.hypr_fail = true;
        let mut lab2 = PerfLab::default();
        lab2.frame_guard_tick(&mut g, true, true, false, "x", t0, &mut ev);
        assert!(lab2.saved_hypr_opts.is_empty() && g.saved().saved_hypr_opts.is_empty());
    }

    #[test]
    fn focus_boost_only_on_ac_and_restores_cleanly() {
        let mut f = Fake::new();
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // Off: never touches the profile.
        lab.focus_boost_tick(&mut f, false, true, "firefox", at(0), &mut ev);
        assert_eq!(f.power.as_deref(), Some("balanced"));
        // On battery: never.
        f.ac = false;
        lab.focus_boost_tick(&mut f, true, true, "firefox", at(0), &mut ev);
        assert_eq!(f.power.as_deref(), Some("balanced"));
        assert!(f.writes.is_empty());
        // On AC + busy: balanced -> performance, original recorded first.
        f.ac = true;
        lab.focus_boost_tick(&mut f, true, true, "firefox", at(1), &mut ev);
        assert_eq!(f.power.as_deref(), Some("performance"));
        assert!(lab.focus_boost_active);
        assert_eq!(f.saved().saved_power_profile.as_deref(), Some("balanced"));
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].kind, "focus_boost");
        assert_eq!(ev[0].app, "firefox");
        // 15 s without load (a busy tick in between resets the timer).
        lab.focus_boost_tick(&mut f, true, false, "", at(2), &mut ev);
        lab.focus_boost_tick(&mut f, true, true, "", at(10), &mut ev);
        lab.focus_boost_tick(&mut f, true, false, "", at(11), &mut ev);
        lab.focus_boost_tick(&mut f, true, false, "", at(25), &mut ev);
        assert_eq!(f.power.as_deref(), Some("performance"));
        lab.focus_boost_tick(&mut f, true, false, "", at(26), &mut ev);
        assert_eq!(f.power.as_deref(), Some("balanced"));
        assert!(!lab.focus_boost_active && lab.saved_power_profile.is_none());
        assert!(f.saved().saved_power_profile.is_none());
        // Unplugged while boosted: back at once.
        lab.focus_boost_tick(&mut f, true, true, "", at(100), &mut ev);
        assert_eq!(f.power.as_deref(), Some("performance"));
        f.ac = false;
        lab.focus_boost_tick(&mut f, true, true, "", at(101), &mut ev);
        assert_eq!(f.power.as_deref(), Some("balanced"));
        // Toggle off while boosted: back at once.
        f.ac = true;
        lab.focus_boost_tick(&mut f, true, true, "", at(200), &mut ev);
        assert!(lab.focus_boost_active);
        lab.focus_boost_tick(&mut f, false, true, "", at(201), &mut ev);
        assert_eq!(f.power.as_deref(), Some("balanced"));
        assert!(!lab.focus_boost_active);
    }

    #[test]
    fn focus_boost_leaves_user_profiles_alone() {
        let mut f = Fake::new();
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let t0 = Instant::now();
        // Already performance / power-saver: nothing to own.
        f.power = Some("power-saver".into());
        lab.focus_boost_tick(&mut f, true, true, "", t0, &mut ev);
        assert!(f.writes.is_empty() && !lab.focus_boost_active);
        // Rechecked only after POWER_RECHECK (powerprofilesctl is slow).
        f.power = Some("balanced".into());
        lab.focus_boost_tick(&mut f, true, true, "", t0 + Duration::from_secs(5), &mut ev);
        assert!(f.writes.is_empty());
        lab.focus_boost_tick(&mut f, true, true, "", t0 + POWER_RECHECK, &mut ev);
        assert_eq!(f.power.as_deref(), Some("performance"));
        // The user picks power-saver while boosted: theirs, not overwritten.
        f.power = Some("power-saver".into());
        let n = f.writes.len();
        lab.release_all(&mut f);
        assert_eq!(f.writes.len(), n);
        assert_eq!(f.power.as_deref(), Some("power-saver"));
        assert!(lab.saved_power_profile.is_none());
    }

    /// `user@<uid>.service` -> `app.slice` -> `app-graphical.slice` -> a leaf
    /// with `Delegate=io`: io is in the root's `cgroup.controllers` only.
    fn io_tree(f: &mut Fake) -> (String, String, String, String) {
        let root = user_root();
        let app = format!("{root}/app.slice");
        let gfx = format!("{app}/app-graphical.slice");
        let leaf = format!("{gfx}/app-rsync.scope");
        f.ctrls.insert(root.clone(), "cpu io memory pids".into());
        f.ctrls.insert(app.clone(), "cpu memory pids".into());
        f.ctrls.insert(gfx.clone(), "cpu memory pids".into());
        f.subtree.insert(root.clone(), "cpu memory pids".into());
        f.subtree.insert(app.clone(), "cpu memory pids".into());
        f.subtree.insert(gfx.clone(), "memory pids".into());
        f.io_leaves.insert(leaf.clone());
        (root, app, gfx, leaf)
    }

    fn subtree_writes(f: &Fake) -> Vec<String> {
        f.writes.iter().filter(|w| w.starts_with("subtree ")).cloned().collect()
    }

    #[test]
    fn io_ctrl_chain_walks_from_user_service_to_parent_slice() {
        let root = user_root();
        let app = format!("{root}/app.slice");
        let gfx = format!("{app}/app-graphical.slice");
        assert_eq!(io_ctrl_chain(&root, &format!("{gfx}/app-x.scope")), vec![root.clone(), app.clone(), gfx]);
        assert_eq!(io_ctrl_chain(&root, &format!("{app}/app-x.scope")), vec![root.clone(), app]);
        assert!(io_ctrl_chain(&root, &format!("{root}/session.slice/x.scope")).is_empty());
        assert!(io_ctrl_chain(&root, &format!("{root}/app.slice/../x.scope")).is_empty());
        assert!(io_ctrl_chain(&root, "/system.slice/app.slice/x.scope").is_empty());
    }

    #[test]
    fn io_ctrl_enables_top_down_and_releases_bottom_up() {
        let mut f = Fake::new();
        let (root, app, gfx, leaf) = io_tree(&mut f);
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let t = BTreeMap::from([(leaf.clone(), capped(&[]))]);
        lab.io_sync(&mut f, &t, &mut ev);
        assert_eq!(
            subtree_writes(&f),
            vec![format!("subtree {root}=+io"), format!("subtree {app}=+io"), format!("subtree {gfx}=+io")]
        );
        let all: BTreeSet<String> = [root.clone(), app.clone(), gfx.clone()].into_iter().collect();
        assert_eq!(lab.saved_io_ctrl, all);
        assert_eq!(f.saved().saved_io_ctrl, all);
        // The leaf's io files exist now: demoted and capped in the same tick.
        assert_eq!(f.io_class[&leaf], "idle");
        assert_eq!(io_max_wbps(&f.io_max[&leaf], DEV).as_deref(), Some(IO_MAX_WBPS.to_string().as_str()));
        // Already on everywhere: nothing more is written.
        lab.io_sync(&mut f, &t, &mut ev);
        assert_eq!(subtree_writes(&f).len(), 3);
        // Round trip through governor.json.
        let mut v = json!({});
        lab.write_into(&mut v);
        assert_eq!(PerfLab::load(&v).saved_io_ctrl, all);

        // govIoQos off: the leaf's knobs first, then -io deepest first.
        let first_sub = f.writes.len();
        lab.io_release_all(&mut f);
        let tail: Vec<String> = f.writes[first_sub..].to_vec();
        let pos = |w: &str| tail.iter().position(|x| x == w).unwrap_or_else(|| panic!("{w} missing"));
        let off = [format!("subtree {gfx}=-io"), format!("subtree {app}=-io"), format!("subtree {root}=-io")];
        assert!(pos(&off[0]) < pos(&off[1]) && pos(&off[1]) < pos(&off[2]));
        assert!(pos(&format!("io.prio.class {leaf}=no-change")) < pos(&off[0]));
        assert!(pos(&format!("io.max {leaf}={DEV} wbps=max")) < pos(&off[0]));
        assert!(lab.saved_io_ctrl.is_empty() && f.saved().saved_io_ctrl.is_empty());
        assert_eq!(f.subtree[&root], "cpu memory pids");
        assert_eq!(f.subtree[&gfx], "memory pids");
        assert!(lab.is_empty());
    }

    #[test]
    fn io_ctrl_preserves_preexisting_io_and_needs_delegation() {
        // Not delegated: nothing is touched.
        let mut f = Fake::new();
        let (root, app, gfx, leaf) = io_tree(&mut f);
        f.ctrls.insert(root.clone(), "cpu memory pids".into());
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        lab.io_sync(&mut f, &BTreeMap::from([(leaf.clone(), target(&[]))]), &mut ev);
        assert!(subtree_writes(&f).is_empty() && lab.saved_io_ctrl.is_empty());

        // io already on in user@ and app.slice (systemd's, or the user's):
        // only app-graphical.slice is ours, and only it is switched off.
        let mut f = Fake::new();
        let (root, app2, gfx2, leaf) = io_tree(&mut f);
        assert_eq!((app2.as_str(), gfx2.as_str()), (app.as_str(), gfx.as_str()));
        f.subtree.insert(root.clone(), "cpu io memory pids".into());
        f.subtree.insert(app.clone(), "cpu io memory pids".into());
        f.ctrls.insert(app.clone(), "cpu io memory pids".into());
        f.ctrls.insert(gfx.clone(), "cpu io memory pids".into());
        let mut lab = PerfLab::default();
        lab.io_sync(&mut f, &BTreeMap::from([(leaf.clone(), target(&[]))]), &mut ev);
        assert_eq!(subtree_writes(&f), vec![format!("subtree {gfx}=+io")]);
        assert_eq!(lab.saved_io_ctrl, BTreeSet::from([gfx.clone()]));
        lab.io_release_all(&mut f);
        assert_eq!(subtree_writes(&f), vec![format!("subtree {gfx}=+io"), format!("subtree {gfx}=-io")]);
        assert_eq!(f.subtree[&root], "cpu io memory pids");
        assert_eq!(f.subtree[&app], "cpu io memory pids");

        // Leaf files already there: no walk at all.
        let mut f = Fake::new();
        let (_, _, _, leaf) = io_tree(&mut f);
        f.io_max.insert(leaf.clone(), String::new());
        f.io_class.insert(leaf.clone(), "no-change".into());
        let mut lab = PerfLab::default();
        lab.io_sync(&mut f, &BTreeMap::from([(leaf, target(&[]))]), &mut ev);
        assert!(subtree_writes(&f).is_empty());
    }

    #[test]
    fn io_ctrl_persist_first_failures_and_busy_release() {
        // Ownership cannot be recorded: nothing is written.
        let mut f = Fake::new();
        let (root, app, gfx, leaf) = io_tree(&mut f);
        f.persist_fail = true;
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let t = BTreeMap::from([(leaf.clone(), target(&[]))]);
        lab.io_sync(&mut f, &t, &mut ev);
        assert!(subtree_writes(&f).is_empty() && lab.saved_io_ctrl.is_empty());

        // +io refused in app.slice: user@ stays ours, app.slice is not retried.
        f.persist_fail = false;
        f.subtree_errno.insert(app.clone(), 13);
        lab.io_sync(&mut f, &t, &mut ev);
        lab.io_sync(&mut f, &t, &mut ev);
        assert_eq!(subtree_writes(&f), vec![format!("subtree {root}=+io")]);
        assert_eq!(lab.saved_io_ctrl, BTreeSet::from([root.clone()]));
        f.subtree_errno.clear();
        lab.io_sync(&mut f, &t, &mut ev);
        assert_eq!(subtree_writes(&f).len(), 1, "a refusal is not retried before a release");

        // Release: EBUSY / ENOENT end ownership quietly, EACCES keeps it.
        lab.saved_io_ctrl = [root.clone(), app.clone(), gfx.clone()].into_iter().collect();
        for r in [&root, &app, &gfx] {
            f.subtree.insert(r.to_string(), "io memory pids".into());
        }
        f.subtree_errno.insert(gfx.clone(), EBUSY);
        f.subtree_errno.insert(app.clone(), ENOENT);
        f.subtree_errno.insert(root.clone(), 13);
        assert_eq!(lab.io_ctrl_release(&mut f), 0);
        assert_eq!(lab.saved_io_ctrl, BTreeSet::from([root.clone()]));
        f.subtree_errno.clear();
        assert_eq!(lab.io_ctrl_release(&mut f), 1);
        assert!(lab.saved_io_ctrl.is_empty());
        // Already off (someone else switched it off): forgotten, not written.
        lab.saved_io_ctrl.insert(gfx.clone());
        f.subtree.insert(gfx.clone(), "memory pids".into());
        let before = subtree_writes(&f).len();
        assert_eq!(lab.io_ctrl_release(&mut f), 0);
        assert_eq!(subtree_writes(&f).len(), before);
        assert!(lab.saved_io_ctrl.is_empty());
    }

    #[test]
    fn io_ctrl_load_is_backwards_compatible_and_validated() {
        let root = user_root();
        assert!(PerfLab::load(&json!({})).saved_io_ctrl.is_empty());
        let arr = vec![
            Value::from(root.as_str()),
            Value::from(format!("{root}/app.slice").as_str()),
            Value::from("/system.slice"),
            Value::from(format!("{root}/../x").as_str()),
            Value::from(7u64),
        ];
        let v = json!({"saved_io_ctrl": Value::from(arr)});
        assert_eq!(
            PerfLab::load(&v).saved_io_ctrl,
            BTreeSet::from([root.clone(), format!("{root}/app.slice")])
        );
        assert!(!PerfLab::load(&v).is_empty());
    }

    #[test]
    fn release_all_restores_every_lab_knob() {
        let mut f = Fake::new();
        let r = rel("app-hog-5.scope");
        f.proc(400, 1, 0);
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let t0 = Instant::now();
        lab.io_sync(&mut f, &BTreeMap::from([(r, target(&[400]))]), &mut ev);
        lab.frame_guard_tick(&mut f, true, true, false, "x", t0, &mut ev);
        lab.focus_boost_tick(&mut f, true, true, "", t0, &mut ev);
        assert!(!lab.is_empty());
        // 1 ioprio + 3 hypr options + 1 power profile.
        assert_eq!(lab.release_all(&mut f), 5);
        assert!(lab.is_empty());
        assert_eq!(f.ioprio[&400], 0);
        assert_eq!(
            (f.hypr[HYPR_DIRECT_SCANOUT], f.hypr[HYPR_BLUR], f.hypr[HYPR_SHADOW]),
            (0, 1, 1)
        );
        assert_eq!(f.power.as_deref(), Some("balanced"));
        assert!(!lab.frame_guard_active && !lab.focus_boost_active);
        assert_eq!(lab.io_qos_count(), 0);
    }

    #[test]
    fn timerslack_pref_gates_coalescing_and_off_restores_all() {
        let p = MemProfile::for_total_mb(16 * 1024);
        assert_eq!(timerslack_want(true, true, false, Level::Calm, 0, &p), Some(TIMERSLACK_NAPPED_NS));
        assert_eq!(timerslack_want(true, false, true, Level::Critical, 0, &p), Some(TIMERSLACK_NAPPED_NS));
        assert_eq!(timerslack_want(true, false, true, Level::Elevated, 3600, &p), Some(TIMERSLACK_ELEVATED_NS));
        assert_eq!(timerslack_want(true, false, false, Level::Critical, 3600, &p), None);
        for lvl in [Level::Calm, Level::Elevated, Level::Critical] {
            for napped in [false, true] {
                assert_eq!(timerslack_want(false, napped, true, lvl, 3600, &p), None);
            }
        }
        // Off = no targets: every owned thread goes back (apply_timerslack
        // releases all non-targeted entries through this path).
        let saved: OwnedSlack = BTreeMap::from([
            ("10:10:100".to_string(), (50_000, TIMERSLACK_NAPPED_NS)),
            ("11:11:110".to_string(), (60_000, TIMERSLACK_ELEVATED_NS)),
        ]);
        let live = std::cell::RefCell::new(BTreeMap::from([(10u32, TIMERSLACK_NAPPED_NS), (11, TIMERSLACK_ELEVATED_NS)]));
        let (n, rem) = release_timerslack_tids_with(
            &saved,
            |p, _| Some(p as u64 * 10),
            |p, _| live.borrow().get(&p).copied(),
            |p, _, v| {
                live.borrow_mut().insert(p, v);
                true
            },
        );
        assert_eq!((n, rem.len()), (2, 0));
        let live = live.into_inner();
        assert_eq!((live[&10], live[&11]), (50_000, 60_000));
    }

    #[test]
    fn focus_weight_and_lab_defaults() {
        assert_eq!(focus_weight(false), CPU_WEIGHT_FOREGROUND);
        assert_eq!(focus_weight(true), 500);
        let d = LabPrefs::DEFAULT;
        assert!(d.io_qos && d.timerslack && !d.frame_guard && !d.focus_boost);
    }

    #[test]
    fn status_json_exposes_lab_fields() {
        // Field names the UI reads; values re-validated by status_json.
        let v = crate::json::from_str(&status_json()).unwrap();
        for k in [
            "io_qos_count",
            "io_psi_some10",
            "frame_guard_active",
            "focus_boost_active",
            "io_delegated",
            "btrfs_root",
            "root_io_sched",
            "io_max_count",
            "sched_ext_ops",
            "frame_guard_reason",
        ] {
            assert!(v.get(k).is_some(), "{k} missing");
        }
    }

    #[test]
    fn io_max_parsing_and_decision() {
        let t = "259:0 rbps=max wbps=33554432 riops=max wiops=max\n8:0 rbps=1000 wbps=max riops=max wiops=max";
        assert_eq!(io_max_wbps(t, "259:0").as_deref(), Some("33554432"));
        assert_eq!(io_max_wbps(t, "8:0").as_deref(), Some("max"));
        assert_eq!(io_max_wbps(t, "8:16"), None);
        assert_eq!(io_max_wbps(t, "259:"), None);
        assert_eq!(io_max_wbps("", DEV), None);
        assert_eq!(IO_MAX_WBPS, 33_554_432);
        assert_eq!(io_max_cap_line(DEV), "259:0 wbps=33554432");
        assert_eq!(io_max_release_line(DEV), "259:0 wbps=max");
        // `none`, `kyber`, and `mq-deadline` do not reliably isolate idle
        // background writeback: cap once contended. Only `bfq` waits for 15%.
        assert!(!io_max_want("none", 50.0, Level::Critical, false), "not writing: nothing to cap");
        assert!(io_max_want("none", 5.0, Level::Calm, true));
        assert!(!io_max_want("none", 4.9, Level::Calm, true));
        assert!(io_max_want("none", 2.0, Level::Elevated, true));
        assert!(!io_max_want("none", 1.9, Level::Critical, true), "under IO_PSI_QOS the calm tick lifts caps");
        assert!(io_max_want("kyber", 5.0, Level::Calm, true));
        assert!(!io_max_want("kyber", 4.9, Level::Calm, true));
        assert!(io_max_want("kyber", 2.0, Level::Elevated, true));
        assert!(io_max_want("mq-deadline", 5.0, Level::Calm, true));
        assert!(!io_max_want("mq-deadline", 4.9, Level::Calm, true));
        assert!(io_max_want("mq-deadline", 2.0, Level::Elevated, true));
        // bfq honours idle write priority: only severe pressure caps.
        assert!(!io_max_want("bfq", 14.9, Level::Critical, true));
        assert!(io_max_want("bfq", 15.0, Level::Calm, true));
        assert!(io_max_want("", 15.0, Level::Calm, true));
        // Write counters.
        assert_eq!(parse_io_stat_wbytes("8:0 rbytes=10 wbytes=20 rios=1\n259:0 rbytes=1 wbytes=5"), Some(25));
        assert_eq!(parse_io_stat_wbytes("8:0 rios=1"), None);
        assert_eq!(
            parse_proc_io_wbytes("rchar: 1\nread_bytes: 100\nwrite_bytes: 4096\ncancelled_write_bytes: 7"),
            Some(4096)
        );
        assert_eq!(parse_proc_io_wbytes("read_bytes: 100"), None);
        // Write-rate streaks.
        let t0 = Instant::now();
        let mut tr = IoTrack::default();
        tr.observe_writes(BTreeMap::from([(0, 0)]), t0);
        tr.observe_writes(BTreeMap::from([(0, 20 * MIB)]), t0 + Duration::from_secs(2));
        assert!((tr.wrate_bps - 10.0 * MIB as f64).abs() < 1.0);
        assert!(!tr.writes_hammering());
        tr.observe_writes(BTreeMap::from([(0, 40 * MIB)]), t0 + Duration::from_secs(4));
        assert!(tr.writes_hammering());
        tr.observe_writes(BTreeMap::from([(0, 40 * MIB)]), t0 + Duration::from_secs(6));
        assert!(!tr.writes_hammering());
    }

    #[test]
    fn io_max_caps_records_first_and_lifts_on_focus() {
        let mut f = Fake::new();
        let r = rel("app-rsync-1.scope");
        f.io_class.insert(r.clone(), "no-change".into());
        f.io_max.insert(r.clone(), String::new());
        f.proc(100, 5000, 0);
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        lab.io_sync(&mut f, &BTreeMap::from([(r.clone(), capped(&[100]))]), &mut ev);
        assert_eq!(lab.io_max_count(), 1);
        assert_eq!(lab.saved_io_max[&r], DEV);
        assert_eq!(f.saved().saved_io_max[&r], DEV, "ownership persisted");
        assert_eq!(io_max_wbps(&f.io_max[&r], DEV).as_deref(), Some("33554432"));
        assert!(lab.io_held(&r));
        // The idle class and per-process ioprio still apply alongside.
        assert_eq!(f.io_class[&r], "idle");
        assert_eq!(f.ioprio[&100], IOPRIO_IDLE);
        assert_eq!(io_max_events(&ev), 1);
        let e = ev.iter().find(|e| e.kind == "io_max").unwrap();
        assert_eq!((e.app.as_str(), e.mb, e.reason.as_str()), ("rsync", 32, "none io psi 17%"));
        // Held across ticks: no rewrite, no second event.
        let writes = f.writes.len();
        lab.io_sync(&mut f, &BTreeMap::from([(r.clone(), capped(&[100]))]), &mut ev);
        assert_eq!(f.writes.len(), writes);
        assert_eq!(io_max_events(&ev), 1);
        // Still a target but under the trigger: the cap is kept (hysteresis).
        lab.io_sync(&mut f, &BTreeMap::from([(r.clone(), target(&[100]))]), &mut ev);
        assert_eq!(lab.io_max_count(), 1);
        // Focus: lifted at once with `<dev> wbps=max`.
        assert!(lab.io_release_scope(&mut f, &r, Some(&BTreeSet::from([100]))));
        assert!(f.writes.iter().any(|w| w == &format!("io.max {r}=259:0 wbps=max")));
        assert_eq!(io_max_wbps(&f.io_max[&r], DEV), None);
        assert_eq!(lab.io_max_count(), 0);
        assert!(!lab.io_held(&r));
        assert!(lab.is_empty() && f.saved().saved_io_max.is_empty());
        // A scope that stops being a target is lifted too.
        lab.io_sync(&mut f, &BTreeMap::from([(r.clone(), capped(&[100]))]), &mut ev);
        assert_eq!(lab.io_max_count(), 1);
        lab.io_sync(&mut f, &BTreeMap::new(), &mut ev);
        assert_eq!(lab.io_max_count(), 0);
        assert_eq!(io_max_wbps(&f.io_max[&r], DEV), None);
    }

    #[test]
    fn io_max_lifts_on_toggle_off_and_governor_release() {
        let mut f = Fake::new();
        let (a, b) = (rel("app-a-1.scope"), rel("app-b-2.scope"));
        for r in [&a, &b] {
            f.io_class.insert(r.clone(), "no-change".into());
            f.io_max.insert(r.clone(), "8:0 rbps=max wbps=1048576 riops=max wiops=max".into());
        }
        f.proc(300, 1, 0);
        f.proc(301, 2, 0);
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let both = BTreeMap::from([(a.clone(), capped(&[300])), (b.clone(), capped(&[301]))]);
        lab.io_sync(&mut f, &both, &mut ev);
        assert_eq!(lab.io_max_count(), 2);
        // govIoQos off: io_release_all lifts the caps with everything else.
        assert_eq!(lab.io_release_all(&mut f), 6);
        assert_eq!(lab.io_max_count(), 0);
        for r in [&a, &b] {
            assert_eq!(io_max_wbps(&f.io_max[r], DEV), None);
            // Another device's limit (not ours) is untouched.
            assert_eq!(io_max_wbps(&f.io_max[r], "8:0").as_deref(), Some("1048576"));
        }
        assert!(lab.is_empty() && f.saved().is_empty());
        // governor-release from a fresh process: loaded from governor.json.
        lab.io_sync(&mut f, &both, &mut ev);
        assert_eq!(lab.io_max_count(), 2);
        let mut v = json!({});
        lab.write_into(&mut v);
        let mut fresh = PerfLab::load(&crate::json::from_str(&v.to_string()).unwrap());
        assert_eq!(fresh.io_max_count(), 2);
        assert!(!fresh.is_empty());
        fresh.release_all(&mut f);
        assert_eq!(fresh.io_max_count(), 0);
        for r in [&a, &b] {
            assert_eq!(io_max_wbps(&f.io_max[r], DEV), None);
        }
    }

    #[test]
    fn io_max_lifts_after_two_calm_ticks() {
        let mut f = Fake::new();
        let r = rel("app-dd-1.scope");
        f.io_class.insert(r.clone(), "no-change".into());
        f.io_max.insert(r.clone(), String::new());
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        // Nothing held: the counter never runs.
        assert_eq!(lab.io_max_calm_tick(&mut f, 0.0), 0);
        lab.io_sync(&mut f, &BTreeMap::from([(r.clone(), capped(&[]))]), &mut ev);
        assert_eq!(lab.io_max_count(), 1);
        assert_eq!(lab.io_max_calm_tick(&mut f, 3.0), 0, "still contended");
        assert_eq!(lab.io_max_calm_tick(&mut f, 1.0), 0, "one calm tick");
        assert_eq!(lab.io_max_calm_tick(&mut f, 2.5), 0, "pressure back: streak reset");
        assert_eq!(lab.io_max_calm_tick(&mut f, 1.9), 0);
        assert_eq!(lab.io_max_count(), 1);
        assert_eq!(lab.io_max_calm_tick(&mut f, 0.0), 1);
        assert_eq!(lab.io_max_count(), 0);
        assert_eq!(io_max_wbps(&f.io_max[&r], DEV), None);
        assert!(f.saved().saved_io_max.is_empty());
        // The idle I/O class stays until the scope stops being a target.
        assert!(lab.io_held(&r) && f.io_class[&r] == "idle");
    }

    #[test]
    fn io_max_never_takes_foreign_limits() {
        let mut f = Fake::new();
        let mut ev = VecDeque::new();
        // Someone else's write limit on the root disk: never overwritten.
        let user = rel("app-user-1.scope");
        f.io_max.insert(user.clone(), "259:0 rbps=max wbps=1048576 riops=max wiops=max".into());
        // No io.max file (io controller not enabled there): nothing.
        let none = rel("app-none-2.scope");
        // Our cap, then changed by the user: forgotten and not taken again.
        let changed = rel("app-changed-3.scope");
        f.io_max.insert(changed.clone(), String::new());
        let mut lab = PerfLab::default();
        let all = BTreeMap::from([
            (user.clone(), capped(&[])),
            (none.clone(), capped(&[])),
            (changed.clone(), capped(&[])),
        ]);
        lab.io_sync(&mut f, &all, &mut ev);
        assert_eq!(lab.io_max_count(), 1);
        assert!(lab.saved_io_max.contains_key(&changed));
        assert_eq!(io_max_wbps(&f.io_max[&user], DEV).as_deref(), Some("1048576"));
        f.io_max.insert(changed.clone(), "259:0 rbps=max wbps=2097152 riops=max wiops=max".into());
        let before = f.writes.len();
        lab.io_sync(&mut f, &all, &mut ev);
        lab.io_sync(&mut f, &all, &mut ev);
        assert_eq!(lab.io_max_count(), 0);
        assert_eq!(f.writes.len(), before, "nothing written over the user's values");
        assert_eq!(lab.io_release_all(&mut f), 0);
        assert_eq!(io_max_wbps(&f.io_max[&changed], DEV).as_deref(), Some("2097152"));
        // Ownership not persisted -> no write at all.
        let mut g = Fake::new();
        g.persist_fail = true;
        let r = rel("app-p-4.scope");
        g.io_max.insert(r.clone(), String::new());
        let mut lab2 = PerfLab::default();
        lab2.io_sync(&mut g, &BTreeMap::from([(r.clone(), capped(&[]))]), &mut ev);
        assert_eq!(lab2.io_max_count(), 0);
        assert!(g.writes.is_empty());
        // A failing write is rolled back and not retried.
        let mut h = Fake::new();
        h.io_max_fail = true;
        h.io_max.insert(r.clone(), String::new());
        let mut lab3 = PerfLab::default();
        lab3.io_sync(&mut h, &BTreeMap::from([(r.clone(), capped(&[]))]), &mut ev);
        assert_eq!(lab3.io_max_count(), 0);
        assert!(h.saved().saved_io_max.is_empty());
        // A malformed device is refused before anything is read.
        let mut bad = capped(&[]);
        bad.io_max = Some("259:0 wbps=1".into());
        let mut lab4 = PerfLab::default();
        let mut k = Fake::new();
        k.io_max.insert(r.clone(), String::new());
        lab4.io_sync(&mut k, &BTreeMap::from([(r.clone(), bad)]), &mut ev);
        assert_eq!(lab4.io_max_count(), 0);
    }

    #[test]
    fn io_max_state_round_trips_and_is_validated() {
        let r = rel("app-x-9.scope");
        let mut lab = PerfLab::default();
        lab.saved_io_max.insert(r.clone(), DEV.into());
        let mut v = json!({});
        lab.write_into(&mut v);
        let back = PerfLab::load(&crate::json::from_str(&v.to_string()).unwrap());
        assert_eq!(back.saved_io_max, lab.saved_io_max);
        assert_eq!(back.io_max_count(), 1);
        let text = format!(
            r#"{{"saved_io_max": {{"/etc": "259:0", "{r}": "259:0 wbps=max", "{r}/x": 5, "{r}/y": "../1"}}}}"#
        );
        let bad = PerfLab::load(&crate::json::from_str(&text).unwrap());
        assert!(bad.saved_io_max.is_empty());
    }

    #[test]
    fn frame_guard_gpu_cpu_streaks_and_reasons() {
        let mut fg = FgLoad::default();
        // GPU: 2 ticks >= 80%.
        fg.observe(Some(86.0), Some(10.0));
        assert!(fg.trigger().is_none());
        let (load, calm, _) = frame_guard_inputs(false, 0.0, Level::Calm, 0.0, &fg);
        assert!(!load && !calm, "one hot tick: neither armed nor calm");
        fg.observe(Some(86.4), Some(10.0));
        assert_eq!(fg.trigger().as_deref(), Some("gpu 86%"));
        let (load, calm, reason) = frame_guard_inputs(false, 0.0, Level::Calm, 0.0, &fg);
        assert!(load && !calm);
        assert_eq!(reason, "gpu 86%");
        fg.observe(Some(79.9), Some(10.0));
        assert!(fg.trigger().is_none() && fg.quiet());
        // CPU: 3 ticks >= 85%; an unavailable GPU reading ends its streak.
        fg.observe(None, Some(91.0));
        fg.observe(None, Some(90.0));
        assert!(fg.trigger().is_none());
        fg.observe(None, Some(91.2));
        assert_eq!(fg.trigger().as_deref(), Some("cpu 91%"));
        fg.observe(None, Some(84.9));
        assert!(fg.quiet());
        // Other reasons, by priority.
        let q = FgLoad::default();
        assert_eq!(frame_guard_inputs(false, 0.0, Level::Critical, 30.0, &q), (true, false, "critical".to_string()));
        assert_eq!(frame_guard_inputs(false, 0.0, Level::Calm, 17.2, &q), (true, false, "io psi 17%".to_string()));
        assert_eq!(frame_guard_inputs(true, 40.0, Level::Calm, 0.0, &q), (true, false, "cpu pressure 40%".to_string()));
        let (load, calm, _) = frame_guard_inputs(false, 0.0, Level::Calm, 1.0, &q);
        assert!(!load && calm);
        let (load, calm, _) = frame_guard_inputs(false, 0.0, Level::Calm, 3.0, &q);
        assert!(!load && !calm, "between IO_PSI_QOS and IO_PSI_FRAME_GUARD: hold");
        // Readers.
        assert_eq!(cpu_util_pct((100, 1000), (190, 1100)), Some(90.0));
        assert_eq!(cpu_util_pct((100, 1000), (100, 1000)), None);
        assert_eq!(cpu_util_pct((100, 1000), (50, 900)), None);
        assert_eq!(parse_agx_util_pct("busy_ns 1\nutil1 75\nutil2 86\nutil3 0\nutil4 12\n"), Some(86.0));
        assert_eq!(parse_agx_util_pct("util1 250"), Some(100.0));
        assert_eq!(parse_agx_util_pct("busy_ns 1\njobs 2"), None);
        fg.observe(Some(90.0), Some(90.0));
        fg.reset();
        assert_eq!(fg, FgLoad::default());
    }

    #[test]
    fn frame_guard_gpu_trigger_keeps_exact_restore_and_clears_reason() {
        let mut f = Fake::new();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut lab = PerfLab::default();
        let mut ev = VecDeque::new();
        let mut fg = FgLoad::default();
        let step = |lab: &mut PerfLab, f: &mut Fake, fg: &mut FgLoad, gpu: f64, s: u64, ev: &mut VecDeque<GovEvent>| {
            fg.observe(Some(gpu), Some(5.0));
            let (l, c, r) = frame_guard_inputs(false, 0.0, Level::Calm, 0.0, fg);
            lab.frame_guard_tick(f, true, l, c, &r, at(s), ev);
        };
        step(&mut lab, &mut f, &mut fg, 86.0, 0, &mut ev);
        assert!(!lab.frame_guard_active && lab.frame_guard_reason.is_none());
        step(&mut lab, &mut f, &mut fg, 88.0, 2, &mut ev);
        assert!(lab.frame_guard_active);
        assert_eq!(lab.frame_guard_reason.as_deref(), Some("gpu 88%"));
        assert_eq!((f.hypr[HYPR_BLUR], f.hypr[HYPR_SHADOW]), (0, 0));
        assert_eq!(ev.back().map(|e| (e.kind.as_str(), e.reason.as_str())), Some(("frame_guard", "gpu 88%")));
        // GPU quiet: exactly FRAME_GUARD_CALM (10 s) before blur/shadows return.
        for s in [4, 6, 8, 10, 12] {
            step(&mut lab, &mut f, &mut fg, 10.0, s, &mut ev);
            assert!(lab.frame_guard_active, "t={s}");
            assert_eq!(lab.frame_guard_reason.as_deref(), Some("gpu 88%"));
        }
        step(&mut lab, &mut f, &mut fg, 10.0, 14, &mut ev);
        assert!(!lab.frame_guard_active);
        assert!(lab.frame_guard_reason.is_none(), "reason cleared on release");
        assert_eq!((f.hypr[HYPR_BLUR], f.hypr[HYPR_SHADOW]), (1, 1), "exact values back");
        // Toggle off while active: everything back, reason cleared.
        lab.frame_guard_tick(&mut f, true, true, false, "io psi 17%", at(20), &mut ev);
        assert_eq!(lab.frame_guard_reason.as_deref(), Some("io psi 17%"));
        lab.frame_guard_tick(&mut f, false, true, false, "io psi 17%", at(22), &mut ev);
        assert!(!lab.frame_guard_active && lab.frame_guard_reason.is_none());
        assert_eq!((f.hypr[HYPR_BLUR], f.hypr[HYPR_SHADOW]), (1, 1));
        // governor-release path clears it as well.
        lab.frame_guard_tick(&mut f, true, true, false, "critical", at(30), &mut ev);
        assert!(lab.frame_guard_reason.is_some());
        lab.release_all(&mut f);
        assert!(lab.frame_guard_reason.is_none());
    }

    #[test]
    fn status_json_validates_v07_fields() {
        let v = crate::json::from_str(&status_json()).unwrap();
        assert_eq!(v["root_io_sched"].as_str(), Some(""));
        assert_eq!(v["io_max_count"].as_u64(), Some(0));
        assert!(v["sched_ext_ops"].is_null() && v["frame_guard_reason"].is_null());
        assert!(write_state(&json!({
            "root_io_sched": "none",
            "io_max_count": 2,
            "sched_ext_ops": "lavd",
            "frame_guard_reason": "gpu 86%"
        })));
        let v = crate::json::from_str(&status_json()).unwrap();
        assert_eq!(v["root_io_sched"].as_str(), Some("none"));
        assert_eq!(v["io_max_count"].as_u64(), Some(2));
        assert_eq!(v["sched_ext_ops"].as_str(), Some("lavd"));
        assert_eq!(v["frame_guard_reason"].as_str(), Some("gpu 86%"));
        assert!(write_state(&json!({
            "root_io_sched": "bad/sched",
            "io_max_count": 99999,
            "sched_ext_ops": "bad name",
            "frame_guard_reason": 5
        })));
        let v = crate::json::from_str(&status_json()).unwrap();
        assert_eq!(v["root_io_sched"].as_str(), Some(""));
        assert_eq!(v["io_max_count"].as_u64(), Some(4096));
        assert!(v["sched_ext_ops"].is_null() && v["frame_guard_reason"].is_null());
    }

    #[test]
    fn calm_skip_allows_bg_renderer_timerslack_only() {
        let mut g = Governor::new();
        g.saved_timerslack_tids.clear();
        g.last_bg_renderer_pids.clear();
        assert!(g.only_bg_renderer_timerslack());

        // Background Chromium renderer PID in last_bg_renderer_pids -> calm skip allowed.
        g.last_bg_renderer_pids.insert(4242);
        g.saved_timerslack_tids.insert("4242:4243:100".into(), (50_000, 100_000_000));
        assert!(g.only_bg_renderer_timerslack());

        // Adding a non-bg-renderer napped scope PID -> calm skip MUST be blocked.
        g.saved_timerslack_tids.insert("9999:9999:200".into(), (50_000, 100_000_000));
        assert!(!g.only_bg_renderer_timerslack());

        // Removing the napped scope PID restores calm skip eligibility.
        g.saved_timerslack_tids.remove("9999:9999:200");
        assert!(g.only_bg_renderer_timerslack());
    }
}
