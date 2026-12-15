//! Hyprland "Application Not Responding" guard.
//!
//! A frozen app cannot answer xdg-shell pings, and Omarchy runs Hyprland with
//! `misc.anr_missed_pings = 3` and `misc.enable_anr_dialog = true`: every app
//! we pause (and, during OOM thrashing, every app still paging back in from
//! swap) gets a `hyprland-dialog` popup, which itself allocates EGL memory on
//! unified-memory machines and can cascade. The engine therefore switches the
//! dialog off at runtime (`eval hl.config(...)`: nothing is written to the
//! user's files and it dies with the compositor) BEFORE it freezes anything,
//! keeps it off while pressure is high, something is frozen, or for a grace
//! period after the last thaw, and restores the user's own value afterwards.
//!
//! The original values are persisted in the private runtime dir (anr.json)
//! before the first change, tagged with the compositor instance signature,
//! so a crash or restart can never mistake our `false`/99999 for the user's
//! setting, and a new session never inherits a previous session's values.
//! anr.json is only the saved original, never proof that the option is off
//! right now: every suppression re-checks the live option (a failed `eval`
//! or a config reload mid-freeze is re-suppressed at once). Every
//! read-save-eval / restore transition runs under the runtime `state.lock`
//! shared with frozen.json and with the Python engine.

use crate::governor::Level;
use crate::json::Value;
use crate::{hypr, runtime, sys};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Keep the dialog off this long after the last reason to (apps that were
/// just thawed are still faulting their pages back in from zram/swap).
pub const GRACE: Duration = Duration::from_secs(30);
const STATE: &str = "anr.json";
const OPT_DIALOG: &str = "misc:enable_anr_dialog";
const OPT_PINGS: &str = "misc:anr_missed_pings";
/// Fallback when the build has no enable_anr_dialog option.
pub const PINGS_SUPPRESSED: i64 = 99999;

/// The user's values before we changed anything, and the compositor
/// instance they belong to.
#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub sig: Option<String>,
    pub dialog: Option<bool>,
    pub pings: Option<i64>,
}

impl Saved {
    pub fn to_json(&self) -> Value {
        json!({"sig": self.sig.clone(), "dialog": self.dialog, "pings": self.pings})
    }

    /// Re-validated: a pings value of ours (or out of range) is not the
    /// user's and is dropped; a malformed signature is ignored.
    pub fn from_json(v: &Value) -> Option<Saved> {
        if !v.is_object() {
            return None;
        }
        let sig = v.get("sig").and_then(Value::as_str).filter(|s| hypr::valid_signature(s)).map(str::to_string);
        let dialog = v.get("dialog").and_then(Value::as_bool);
        let pings = v.get("pings").and_then(Value::as_i64).filter(|n| valid_pings(*n));
        (dialog.is_some() || pings.is_some()).then_some(Saved { sig, dialog, pings })
    }
}

fn valid_pings(n: i64) -> bool {
    (1..PINGS_SUPPRESSED).contains(&n)
}

pub fn dialog_lua(on: bool) -> String {
    format!("hl.config({{ misc = {{ enable_anr_dialog = {on} }} }})")
}

pub fn pings_lua(n: i64) -> String {
    format!("hl.config({{ misc = {{ anr_missed_pings = {} }} }})", n.clamp(1, PINGS_SUPPRESSED))
}

/// Where the guard reads/writes (the compositor, anr.json and the shared
/// state lock); faked in tests.
pub trait Backend {
    fn get_bool(&mut self, opt: &str) -> Option<bool>;
    fn get_int(&mut self, opt: &str) -> Option<i64>;
    fn eval(&mut self, lua: &str) -> bool;
    fn load(&mut self) -> Option<Saved>;
    fn save(&mut self, s: &Saved) -> bool;
    fn clear(&mut self);
    /// The live compositor instance signature.
    fn sig(&mut self) -> Option<String>;
    /// Hold the shared state lock for one transition (re-entrant):
    /// Ok(guard) (Ok(None) in tests that need no lock), Err when it could
    /// not be taken: the transition is then aborted, never run unlocked.
    fn lock(&mut self) -> Result<Option<crate::StateGuard>, ()>;
}

pub struct Live;

impl Backend for Live {
    fn get_bool(&mut self, opt: &str) -> Option<bool> {
        hypr::get_option_bool(opt)
    }
    fn get_int(&mut self, opt: &str) -> Option<i64> {
        hypr::get_option_int(opt)
    }
    fn eval(&mut self, lua: &str) -> bool {
        hypr::eval(lua)
    }
    fn load(&mut self) -> Option<Saved> {
        let t = runtime()?.read_string(STATE)?;
        Saved::from_json(&crate::json::from_str(&t).ok()?)
    }
    fn save(&mut self, s: &Saved) -> bool {
        runtime().is_some_and(|d| d.write_atomic(STATE, s.to_json().to_string().as_bytes()).is_ok())
    }
    fn clear(&mut self) {
        if let Some(d) = runtime() {
            let _ = d.remove(STATE);
        }
    }
    fn sig(&mut self) -> Option<String> {
        hypr::instance_signature()
    }
    fn lock(&mut self) -> Result<Option<crate::StateGuard>, ()> {
        crate::state_lock().map(Some).ok_or(())
    }
}

/// File identity `(ino, mtime_s, mtime_ns, len)` matching `RuntimeDir::meta_key`.
pub type MetaKey = (u64, i64, i64, u64);

/// Cache-validation token for `AnrGuard::tolerate_cached`: invalidates on any
/// Hyprland config reload / socket2 reconnect, or external mutation of
/// `anr.json` / `frozen.json` (e.g. CLI `freeze` + `thaw` within one 2 s tick).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TolerateToken {
    pub hypr_gen: u64,
    pub anr_meta: Option<MetaKey>,
    pub frozen_meta: Option<MetaKey>,
}

/// Safety re-verification ceiling for `tolerate_cached` (covers manual `hyprctl eval`).
pub const TOLERATE_CACHE_TTL: Duration = Duration::from_secs(30);

pub struct AnrGuard<B: Backend> {
    b: B,
    /// Last VERIFIED state of the live option (not just "anr.json exists").
    suppressed: bool,
    /// Verified calm-tolerant cache `(min_pings, token, verified_at)`.
    tolerant_ok: Option<(i64, TolerateToken, Instant)>,
}

impl<B: Backend> AnrGuard<B> {
    pub fn new(b: B) -> Self {
        AnrGuard { b, suppressed: false, tolerant_ok: None }
    }

    /// Clear cached tolerant verification (called when leaving the tolerant branch).
    pub fn clear_tolerant_cache(&mut self) {
        self.tolerant_ok = None;
    }

    /// The live option was last seen switched off by us.
    pub fn suppressed(&self) -> bool {
        self.suppressed
    }

    /// anr.json holds this session's originals (someone has to put them back).
    pub fn has_saved(&mut self) -> bool {
        self.load_current().is_some()
    }

    /// anr.json for THIS compositor instance; one from a previous session
    /// (different signature) is stale and discarded, never restored.
    fn load_current(&mut self) -> Option<Saved> {
        let s = self.b.load()?;
        match (&s.sig, self.b.sig()) {
            (Some(old), Some(cur)) if *old != cur => {
                self.b.clear();
                None
            }
            _ => Some(s),
        }
    }

    /// Is the live option off right now? None when the compositor does not
    /// answer.
    pub fn is_live_suppressed(&mut self, saved: &Saved) -> Option<bool> {
        if saved.dialog.is_some() {
            self.b.get_bool(OPT_DIALOG).map(|on| !on)
        } else if saved.pings.is_some() {
            self.b.get_int(OPT_PINGS).map(|n| n >= PINGS_SUPPRESSED)
        } else {
            None
        }
    }

    /// Pick up a suppression done by another process (`task-manager freeze`)
    /// from the live option, not from the mere presence of anr.json.
    pub fn resync(&mut self) {
        self.tolerant_ok = None;
        match self.load_current() {
            None => self.suppressed = false,
            Some(s) => {
                if let Some(off) = self.is_live_suppressed(&s) {
                    self.suppressed = off;
                }
            }
        }
    }

    /// Make sure the dialog is off. The originals are saved first (or reused
    /// from this session's anr.json); the live option is checked every time,
    /// so a failed eval or a compositor config reload is corrected here.
    pub fn suppress(&mut self) -> bool {
        self.tolerant_ok = None;
        let Ok(_lock) = self.b.lock() else {
            return false;
        };
        let saved = match self.load_current() {
            Some(s) => {
                if self.is_live_suppressed(&s) == Some(true) {
                    self.suppressed = true;
                    return true;
                }
                s
            }
            None => {
                let s = Saved {
                    sig: self.b.sig(),
                    dialog: self.b.get_bool(OPT_DIALOG),
                    pings: self.b.get_int(OPT_PINGS).filter(|n| valid_pings(*n)),
                };
                if s.dialog.is_none() && s.pings.is_none() {
                    self.suppressed = false;
                    return false; // no compositor answer: nothing to save
                }
                if !self.b.save(&s) {
                    self.suppressed = false;
                    return false; // never change what we could not record
                }
                s
            }
        };
        let ok = match (saved.dialog, saved.pings) {
            (Some(_), _) => self.b.eval(&dialog_lua(false)),
            (None, Some(_)) => self.b.eval(&pings_lua(PINGS_SUPPRESSED)),
            (None, None) => false,
        };
        // Only an affirmative live read counts: an "ok" that did not take (a
        // racing reload) or a compositor that does not answer afterwards is
        // not success.
        self.suppressed = ok && self.is_live_suppressed(&saved) == Some(true);
        self.suppressed
    }

    /// Put the user's values back and forget them.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn restore(&mut self) -> bool {
        self.tolerant_ok = None;
        let Ok(_lock) = self.b.lock() else {
            return false;
        };
        self.restore_locked()
    }

    /// Restore only when `idle()` (checked while holding the state lock)
    /// says nothing is frozen any more: a CLI freeze that suppressed the
    /// dialog and wrote its marker in one locked step can never be undone
    /// halfway by a calm watch.
    pub fn restore_if(&mut self, idle: impl FnOnce() -> bool) -> bool {
        self.tolerant_ok = None;
        let Ok(_lock) = self.b.lock() else {
            return false;
        };
        if !idle() {
            return false;
        }
        self.restore_locked()
    }

    /// Raise `anr_missed_pings` to `min_pings` in calm state (keeping the
    /// user's original `dialog` and `pings` safely persisted in `anr.json`
    /// first so shutdown or mode changes restore the true originals).
    /// Checks `idle()` under the lock before re-enabling `enable_anr_dialog`,
    /// so an active freeze is never uncovered.
    pub fn tolerate_if(&mut self, min_pings: i64, idle: impl FnOnce() -> bool) -> bool {
        let Ok(_lock) = self.b.lock() else {
            return false;
        };
        if !idle() {
            return false;
        }
        let saved = match self.load_current() {
            Some(s) => {
                if s.dialog == Some(false) || s.pings.is_none_or(|n| n >= min_pings) {
                    return self.restore_locked();
                }
                s
            }
            None => {
                let dialog = self.b.get_bool(OPT_DIALOG);
                let pings = self.b.get_int(OPT_PINGS).filter(|n| valid_pings(*n));
                if dialog == Some(false) || pings.is_none_or(|n| n >= min_pings) {
                    self.suppressed = false;
                    return true;
                }
                let s = Saved { sig: self.b.sig(), dialog, pings };
                if !self.b.save(&s) {
                    return false;
                }
                s
            }
        };
        let live_d = self.b.get_bool(OPT_DIALOG);
        let live_p = self.b.get_int(OPT_PINGS);
        if live_d == saved.dialog && live_p == Some(min_pings) {
            self.suppressed = false;
            return true;
        }
        let mut ok = true;
        if live_p != Some(min_pings) {
            ok = self.b.eval(&pings_lua(min_pings));
        }
        if ok {
            if let Some(d) = saved.dialog {
                if live_d != Some(d) {
                    ok = self.b.eval(&dialog_lua(d));
                }
            }
        }
        let verified = ok
            && self.b.get_int(OPT_PINGS) == Some(min_pings)
            && (saved.dialog.is_none() || self.b.get_bool(OPT_DIALOG) == saved.dialog);
        if verified {
            self.suppressed = false;
        }
        verified
    }

    /// Cached wrapper around `tolerate_if` for the steady-state 2 s watch loop on
    /// `<= 16 GB` hosts: skips `state.lock`, `anr.json`, and 2 Hyprland `getoption`
    /// IPCs per tick when tolerant mode was already verified within `TOLERATE_CACHE_TTL`
    /// and neither `hypr_gen` nor the `anr.json`/`frozen.json` stat keys changed.
    pub fn tolerate_cached(
        &mut self,
        min_pings: i64,
        token: TolerateToken,
        now: Instant,
        idle: impl FnOnce() -> bool,
    ) -> bool {
        if !self.suppressed {
            if let Some((cached_pings, cached_tok, at)) = self.tolerant_ok {
                if cached_pings == min_pings
                    && cached_tok == token
                    && now.saturating_duration_since(at) < TOLERATE_CACHE_TTL
                {
                    return true;
                }
            }
        }
        let ok = self.tolerate_if(min_pings, idle);
        if ok && !self.suppressed {
            self.tolerant_ok = Some((min_pings, token, now));
        } else {
            self.tolerant_ok = None;
        }
        ok
    }

    fn restore_locked(&mut self) -> bool {
        self.tolerant_ok = None;
        let Some(saved) = self.load_current() else {
            self.suppressed = false;
            return true;
        };
        let mut ok = true;
        if let Some(d) = saved.dialog {
            ok = self.b.eval(&dialog_lua(d));
        }
        if ok {
            if let Some(n) = saved.pings {
                if saved.dialog.is_none() || self.b.get_int(OPT_PINGS) != Some(n) {
                    ok = self.b.eval(&pings_lua(n));
                }
            }
        }
        let verified = ok
            && saved.dialog.is_none_or(|d| self.b.get_bool(OPT_DIALOG) == Some(d))
            && saved.pings.is_none_or(|n| self.b.get_int(OPT_PINGS) == Some(n));
        if verified {
            self.b.clear();
            self.suppressed = false;
        }
        verified
    }
}

/// Idle tolerance target (`anr_missed_pings`) for the selected `anrMode`
/// and machine RAM: in `"auto"`, <= 16 GB machines use 6 pings in calm
/// state to absorb brief unified-memory/zram stalls without false ANRs.
pub const IDLE_TOLERANT_PINGS: i64 = 6;

pub fn idle_pings(mode: &str, total_mb: u64) -> Option<i64> {
    if mode == "auto" && total_mb > 0 && total_mb <= 20480 {
        Some(IDLE_TOLERANT_PINGS)
    } else {
        None
    }
}

/// Whether the ANR dialog should be fully suppressed right now.
pub fn want_suppress(mode: &str, policy_want: bool) -> bool {
    mode == "off" || policy_want
}

/// Synchronously switch the ANR dialog off before freezing anything.
/// False when it could not be verified off (the caller logs it; a watch
/// daemon keeps retrying every tick).
pub fn suppress_once() -> bool {
    AnrGuard::new(Live).suppress()
}

/// Restore now when no watch daemon will do it later (it holds watch.lock)
/// and nothing is left frozen (re-checked under the state lock).
pub fn restore_if_unwatched() {
    let Some(rt) = runtime() else { return };
    // Getting the lock means no daemon; it is released when `_lock` drops.
    if let Ok(Some(_lock)) = rt.try_lock("watch.lock") {
        AnrGuard::new(Live).restore_if(crate::nothing_frozen);
    }
}

/// Any reason to keep the dialog off right now.
pub fn busy(level: Level, crit: bool, frozen_any: bool) -> bool {
    level != Level::Calm || crit || frozen_any
}

/// Busy now, or busy within the last GRACE.
#[derive(Default)]
pub struct AnrPolicy {
    last_busy: Option<Instant>,
}

impl AnrPolicy {
    pub fn want(&mut self, busy: bool, now: Instant) -> bool {
        if busy {
            self.last_busy = Some(now);
            return true;
        }
        self.last_busy.is_some_and(|t| now.duration_since(t) < GRACE)
    }
}

// ---------- stale hyprland-dialog cleanup ----------

pub const DIALOG_COMM: &str = "hyprland-dialog";
/// A dialog this big is leaking EGL memory: no grace.
pub const DIALOG_RSS_KILL_KB: u64 = 128 * 1024;
/// SIGTERM, then SIGKILL if it is still there this much later.
pub const DIALOG_TERM_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dialog {
    pub pid: u64,
    pub start: u64,
    pub rss_kb: u64,
}

/// Our own `hyprland-dialog` processes among (pid, start, comm, uid, rss_kb).
pub fn select_dialogs(procs: &[(u64, u64, &str, u32, u64)], uid: u32) -> Vec<Dialog> {
    procs
        .iter()
        .filter(|(pid, start, c, u, _)| *pid > 1 && *start > 0 && *c == DIALOG_COMM && *u == uid)
        .map(|(pid, start, _, _, rss_kb)| Dialog { pid: *pid, start: *start, rss_kb: *rss_kb })
        .collect()
}

#[derive(Default)]
pub struct DialogReaper {
    termed: BTreeMap<(u64, u64), Instant>,
}

impl DialogReaper {
    /// Signals to send now: TERM first, KILL once TERM was ignored for
    /// DIALOG_TERM_GRACE or right away for a dialog over the RSS limit.
    pub fn plan(&mut self, dialogs: &[Dialog], now: Instant) -> Vec<(Dialog, i32)> {
        self.termed.retain(|k, _| dialogs.iter().any(|d| (d.pid, d.start) == *k));
        let mut out = Vec::new();
        for d in dialogs {
            let key = (d.pid, d.start);
            if d.rss_kb > DIALOG_RSS_KILL_KB {
                out.push((*d, sys::SIGKILL));
                continue;
            }
            match self.termed.get(&key) {
                None => {
                    self.termed.insert(key, now);
                    out.push((*d, sys::SIGTERM));
                }
                Some(t) if now.duration_since(*t) >= DIALOG_TERM_GRACE => out.push((*d, sys::SIGKILL)),
                Some(_) => {}
            }
        }
        out
    }

    /// Scan /proc and dismiss what `plan` says. Returns signals sent. Only
    /// positively identified ANR dialogs of this compositor session are
    /// candidates: a permission prompt or any other hyprland-dialog is left
    /// alone whatever its size.
    pub fn sweep(&mut self) -> usize {
        let uid = sys::uid();
        let pids = crate::user_comms().remove(DIALOG_COMM).unwrap_or_default();
        let rows: Vec<(u64, u64, &str, u32, u64)> = pids
            .iter()
            .filter(|p| is_anr_dialog(**p))
            .filter_map(|p| Some((*p, crate::start_time(*p)?, DIALOG_COMM, uid, crate::rss_kb(*p))))
            .collect();
        let dialogs = select_dialogs(&rows, uid);
        let mut n = 0;
        for (d, sig) in self.plan(&dialogs, Instant::now()) {
            if signal_dialog(&d, sig) {
                n += 1;
                eprintln!(
                    "watch: dismissed hyprland-dialog {} ({} MB) with {}",
                    d.pid,
                    d.rss_kb / 1024,
                    if sig == sys::SIGKILL { "SIGKILL" } else { "SIGTERM" }
                );
            }
        }
        n
    }
}

/// argv as the kernel stores it (NUL-separated).
pub fn parse_cmdline(raw: &[u8]) -> Vec<String> {
    let mut v: Vec<String> = raw.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    if v.last().is_some_and(|a| a.is_empty()) {
        v.pop();
    }
    v
}

pub const ANR_TITLE: &str = "Application Not Responding";

/// Extract every value given for `flag`, in both `--flag value` and
/// `--flag=value` forms. Returns Err(()) if a bare trailing `flag` lacks a
/// value (ambiguous).
fn flag_values<'a>(args: &'a [String], flag: &str) -> Result<Vec<&'a str>, ()> {
    let prefix = format!("{flag}=");
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            let Some(v) = args.get(i + 1) else { return Err(()) };
            out.push(v.as_str());
            i += 2;
        } else if let Some(v) = args[i].strip_prefix(&prefix) {
            out.push(v);
            i += 1;
        } else {
            i += 1;
        }
    }
    Ok(out)
}

/// Hyprland's ANR dialog, exactly as the compositor launches it:
/// `--title "Application Not Responding" --text "... is not responding. ..."
/// --buttons "Terminate;Wait"` (strings from the Hyprland binary). Every
/// supplied title (`--title` / `--apptitle`), text and buttons flag must
/// unambiguously match (a conflicting second `--buttons Cancel` or `--title`
/// rejects the dialog). Anything else (permission prompts, arbitrary
/// hyprland-dialog uses) is not ours.
pub fn is_anr_dialog_cmdline(args: &[String]) -> bool {
    let (Ok(mut titles), Ok(app_titles), Ok(texts), Ok(buttons)) = (
        flag_values(args, "--title"),
        flag_values(args, "--apptitle"),
        flag_values(args, "--text"),
        flag_values(args, "--buttons"),
    ) else {
        return false;
    };
    titles.extend(app_titles);
    let title_ok = !titles.is_empty() && titles.iter().all(|t| *t == ANR_TITLE);
    let text_ok = !texts.is_empty()
        && texts.iter().all(|t| t.contains("is not responding.") && *t == texts[0]);
    let buttons_ok = !buttons.is_empty()
        && buttons.iter().all(|b| {
            let mut v: Vec<&str> = b.split(';').collect();
            v.sort_unstable();
            v == ["Terminate", "Wait"]
        });
    title_ok && text_ok && buttons_ok
}

/// `HYPRLAND_INSTANCE_SIGNATURE=<sig>` among NUL-separated environ entries.
pub fn environ_has_sig(environ: &[u8], sig: &str) -> bool {
    let want = format!("HYPRLAND_INSTANCE_SIGNATURE={sig}");
    environ.split(|b| *b == 0).any(|kv| kv == want.as_bytes())
}

fn proc_args(pid: u64) -> Option<Vec<String>> {
    crate::safefs::read_kernel_exact(&format!("/proc/{pid}/cmdline"), crate::CAP_CMDLINE).map(|b| parse_cmdline(&b))
}

/// The session proof for a dialog: its environment (None: unreadable)
/// must carry the signature of the compositor we talk to (None: no live
/// compositor). A parent named Hyprland proves nothing (two compositors of
/// the same user would collide), and an unreadable environment is never
/// enough.
pub fn dialog_session_ok(environ: Option<&[u8]>, cur_sig: Option<&str>) -> bool {
    match (environ, cur_sig) {
        (Some(e), Some(sig)) => hypr::valid_signature(sig) && environ_has_sig(e, sig),
        _ => false,
    }
}

/// Spawned by the compositor we talk to: it carries this instance's
/// HYPRLAND_INSTANCE_SIGNATURE in its environment.
fn dialog_in_session(pid: u64) -> bool {
    let sig = hypr::instance_signature();
    let env = crate::safefs::read_kernel(&format!("/proc/{pid}/environ"), crate::CAP_CMDLINE);
    dialog_session_ok(env.as_deref(), sig.as_deref())
}

/// A hyprland-dialog of ours that is positively this session's ANR dialog.
pub fn is_anr_dialog(pid: u64) -> bool {
    crate::read_trim(&format!("/proc/{pid}/comm")).as_deref() == Some(DIALOG_COMM)
        && crate::owned_by_us(pid)
        && proc_args(pid).is_some_and(|a| is_anr_dialog_cmdline(&a))
        && dialog_in_session(pid)
}

/// Pin with a pidfd, then re-verify start time, comm, owner, the ANR
/// command line and the session on the pinned process before signalling.
pub fn signal_dialog(d: &Dialog, sig: i32) -> bool {
    let Ok(fd) = sys::Pidfd::open(d.pid) else {
        return false;
    };
    if crate::start_time(d.pid) != Some(d.start) || !is_anr_dialog(d.pid) {
        return false;
    }
    fd.signal(sig)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        dialog: Option<bool>,
        pings: Option<i64>,
        file: Option<Saved>,
        evals: Vec<String>,
        eval_ok: bool,
        /// eval answers "ok" but the value does not take (racing reload).
        eval_noop: bool,
        save_ok: bool,
        cur_sig: Option<String>,
        locks: usize,
        lock_fail: bool,
        /// The compositor stops answering right after the eval.
        mute_after_eval: bool,
    }

    impl Backend for &mut Fake {
        fn get_bool(&mut self, _: &str) -> Option<bool> {
            if self.mute_after_eval && !self.evals.is_empty() {
                return None;
            }
            self.dialog
        }
        fn get_int(&mut self, _: &str) -> Option<i64> {
            if self.mute_after_eval && !self.evals.is_empty() {
                return None;
            }
            self.pings
        }
        fn eval(&mut self, lua: &str) -> bool {
            self.evals.push(lua.to_string());
            if self.eval_ok && !self.eval_noop {
                if lua.contains("enable_anr_dialog = false") {
                    self.dialog = Some(false);
                } else if lua.contains("enable_anr_dialog = true") {
                    self.dialog = Some(true);
                } else if lua.contains("anr_missed_pings") {
                    let n: i64 = lua.split('=').nth(2).unwrap().trim().trim_end_matches(['}', ')', ' ']).trim().parse().unwrap();
                    self.pings = Some(n);
                }
            }
            self.eval_ok
        }
        fn load(&mut self) -> Option<Saved> {
            self.file.clone()
        }
        fn save(&mut self, s: &Saved) -> bool {
            if self.save_ok {
                self.file = Some(s.clone());
            }
            self.save_ok
        }
        fn clear(&mut self) {
            self.file = None;
        }
        fn sig(&mut self) -> Option<String> {
            self.cur_sig.clone()
        }
        fn lock(&mut self) -> Result<Option<crate::StateGuard>, ()> {
            self.locks += 1;
            if self.lock_fail {
                Err(())
            } else {
                Ok(None)
            }
        }
    }

    fn fake() -> Fake {
        Fake {
            dialog: Some(true),
            pings: Some(3),
            eval_ok: true,
            save_ok: true,
            cur_sig: Some("sigA".into()),
            ..Default::default()
        }
    }

    fn saved(sig: &str, dialog: Option<bool>, pings: Option<i64>) -> Saved {
        Saved { sig: Some(sig.into()), dialog, pings }
    }

    #[test]
    fn suppress_saves_originals_first_and_restores_them() {
        let mut f = fake();
        let mut g = AnrGuard::new(&mut f);
        assert!(!g.suppressed());
        assert!(g.suppress());
        assert!(g.suppressed());
        assert!(g.suppress()); // live option already off: no second eval
        assert!(g.restore());
        assert!(!g.suppressed());
        drop(g);
        assert_eq!(f.evals, vec![dialog_lua(false), dialog_lua(true)]);
        assert_eq!(f.dialog, Some(true));
        assert_eq!(f.file, None);
        assert_eq!(f.locks, 3, "every transition runs under the state lock");
    }

    #[test]
    fn restart_never_saves_our_own_values() {
        let mut f = fake();
        AnrGuard::new(&mut f).suppress();
        assert_eq!(f.dialog, Some(false));
        assert_eq!(f.file, Some(saved("sigA", Some(true), Some(3))));
        // The daemon dies; a new one starts with anr.json still there.
        let mut g = AnrGuard::new(&mut f);
        assert!(g.has_saved());
        g.resync();
        assert!(g.suppressed(), "verified from the live option");
        assert!(g.restore());
        drop(g);
        assert_eq!(f.dialog, Some(true), "the user's value, not our false");
        // A fresh suppress after a crash reuses the saved original.
        let mut f = fake();
        f.file = Some(saved("sigA", Some(true), Some(3)));
        f.dialog = Some(true);
        assert!(AnrGuard::new(&mut f).suppress());
        assert_eq!(f.file, Some(saved("sigA", Some(true), Some(3))));
        assert_eq!(f.dialog, Some(false));
    }

    #[test]
    fn failed_eval_after_save_is_not_suppressed_and_retries() {
        let mut f = fake();
        f.eval_ok = false;
        let mut g = AnrGuard::new(&mut f);
        assert!(!g.suppress());
        assert!(!g.suppressed());
        g.b.eval_ok = true;
        // The original saved before the failed eval is reused, not re-read.
        assert!(g.suppress());
        assert!(g.suppressed());
        drop(g);
        assert_eq!(f.file, Some(saved("sigA", Some(true), Some(3))));
        assert_eq!(f.evals, vec![dialog_lua(false), dialog_lua(false)]);
        // "ok" that did not take is not success either.
        let mut f = fake();
        f.eval_noop = true;
        let mut g = AnrGuard::new(&mut f);
        assert!(!g.suppress());
        assert!(!g.suppressed());
    }

    #[test]
    fn unverified_eval_is_not_suppressed() {
        // The eval answered "ok" but the follow-up live read gets no answer:
        // only an affirmative read counts.
        let mut f = fake();
        f.mute_after_eval = true;
        let mut g = AnrGuard::new(&mut f);
        assert!(!g.suppress());
        assert!(!g.suppressed());
        drop(g);
        assert_eq!(f.evals, vec![dialog_lua(false)]);
        // Same on the pings fallback.
        let mut f = fake();
        f.dialog = None;
        f.mute_after_eval = true;
        assert!(!AnrGuard::new(&mut f).suppress());
    }

    #[test]
    fn lock_failure_changes_nothing() {
        let mut f = fake();
        f.lock_fail = true;
        let mut g = AnrGuard::new(&mut f);
        assert!(!g.suppress());
        assert!(!g.restore());
        assert!(!g.restore_if(|| panic!("idle() must not run unlocked")));
        drop(g);
        assert!(f.evals.is_empty() && f.file.is_none(), "no save, no eval without the lock");
    }

    #[test]
    fn config_reload_mid_freeze_is_resuppressed() {
        let mut f = fake();
        let mut g = AnrGuard::new(&mut f);
        assert!(g.suppress());
        // Hyprland reloads its config: the user's true comes back.
        g.b.dialog = Some(true);
        g.resync();
        assert!(!g.suppressed(), "anr.json alone is not proof");
        assert!(g.suppress());
        assert!(g.suppressed());
        drop(g);
        assert_eq!(f.evals, vec![dialog_lua(false), dialog_lua(false)]);
        assert_eq!(f.file, Some(saved("sigA", Some(true), Some(3))), "original kept, not our false");
    }

    #[test]
    fn previous_session_state_is_discarded() {
        // anr.json from another compositor instance: never restored here.
        let mut f = fake();
        f.file = Some(saved("sigOLD", Some(false), None));
        let mut g = AnrGuard::new(&mut f);
        assert!(!g.has_saved());
        assert!(g.restore());
        drop(g);
        assert!(f.evals.is_empty() && f.file.is_none());
        // ...and a suppression saves this session's own originals instead.
        let mut f = fake();
        f.file = Some(saved("sigOLD", Some(false), None));
        assert!(AnrGuard::new(&mut f).suppress());
        assert_eq!(f.file, Some(saved("sigA", Some(true), Some(3))));
        // A legacy file without a signature is kept (same session).
        let mut f = fake();
        f.file = Some(Saved { sig: None, dialog: Some(true), pings: None });
        assert!(AnrGuard::new(&mut f).has_saved());
    }

    #[test]
    fn restore_if_rechecks_idleness_under_the_lock() {
        let mut f = fake();
        let mut g = AnrGuard::new(&mut f);
        assert!(g.suppress());
        assert!(!g.restore_if(|| false), "something frozen meanwhile: keep it off");
        assert!(g.suppressed());
        assert!(g.restore_if(|| true));
        drop(g);
        assert_eq!(f.dialog, Some(true));
    }

    #[test]
    fn falls_back_to_pings_without_the_dialog_option() {
        let mut f = fake();
        f.dialog = None;
        let mut g = AnrGuard::new(&mut f);
        assert!(g.suppress());
        assert!(g.suppress()); // 99999 already live
        assert!(g.restore());
        drop(g);
        assert_eq!(f.evals, vec![pings_lua(PINGS_SUPPRESSED), pings_lua(3)]);
        assert_eq!(f.pings, Some(3));
    }

    #[test]
    fn failures_change_nothing_unrecorded() {
        // Cannot save the originals: no eval at all.
        let mut f = fake();
        f.save_ok = false;
        assert!(!AnrGuard::new(&mut f).suppress());
        assert!(f.evals.is_empty());
        // No compositor: nothing saved, nothing sent.
        let mut f = fake();
        f.dialog = None;
        f.pings = None;
        assert!(!AnrGuard::new(&mut f).suppress());
        assert!(f.evals.is_empty() && f.file.is_none());
        // Restore failing keeps anr.json for the next attempt.
        let mut f = fake();
        let mut g = AnrGuard::new(&mut f);
        g.suppress();
        g.b.eval_ok = false;
        assert!(!g.restore());
        assert!(g.suppressed());
        drop(g);
        assert!(f.file.is_some());
    }

    #[test]
    fn resync_picks_up_cli_suppression() {
        let mut f = fake();
        let mut g = AnrGuard::new(&mut f);
        g.b.file = Some(saved("sigA", Some(true), None));
        g.b.dialog = Some(false);
        assert!(!g.suppressed());
        g.resync();
        assert!(g.suppressed());
        g.b.file = None;
        g.resync();
        assert!(!g.suppressed());
    }

    #[test]
    fn saved_state_is_validated() {
        let v = crate::json::from_str(r#"{"dialog": true, "pings": 99999, "sig": "a/b"}"#).unwrap();
        assert_eq!(Saved::from_json(&v), Some(Saved { sig: None, dialog: Some(true), pings: None }));
        let v = crate::json::from_str(r#"{"dialog": "x", "pings": 0}"#).unwrap();
        assert_eq!(Saved::from_json(&v), None);
        let v = crate::json::from_str(r#"{"pings": 5, "sig": "abc_1"}"#).unwrap();
        assert_eq!(Saved::from_json(&v), Some(saved("abc_1", None, Some(5))));
        let s = saved("abc_1", Some(false), Some(3));
        assert_eq!(Saved::from_json(&s.to_json()), Some(s));
        assert_eq!(pings_lua(-4), "hl.config({ misc = { anr_missed_pings = 1 } })");
        assert_eq!(dialog_lua(false), "hl.config({ misc = { enable_anr_dialog = false } })");
        assert!(hypr::safe_command(&dialog_lua(true)));
    }

    #[test]
    fn only_real_anr_dialogs_are_identified() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        let anr = a(&[
            "hyprland-dialog",
            "--title",
            "Application Not Responding",
            "--text",
            "An application Chrome - google-chrome is not responding.\nWhat do you want to do with it?",
            "--buttons",
            "Terminate;Wait",
        ]);
        assert!(is_anr_dialog_cmdline(&anr));
        let perm = a(&[
            "hyprland-dialog",
            "--title",
            "Permission request",
            "--text",
            "An application <b>obs</b> is trying to capture your screen.",
            "--buttons",
            "Deny;Allow once;Allow",
        ]);
        assert!(!is_anr_dialog_cmdline(&perm));
        // Pieces in the wrong flags, or a missing button, are not enough.
        assert!(!is_anr_dialog_cmdline(&a(&["hyprland-dialog", "Application Not Responding is not responding", "--buttons", "Wait;Terminate"])));
        assert!(!is_anr_dialog_cmdline(&a(&["hyprland-dialog", "--title", "Application Not Responding", "--text", "x is not responding.", "--buttons", "Wait"])));
        assert!(!is_anr_dialog_cmdline(&a(&["hyprland-dialog"])));
        assert!(!is_anr_dialog_cmdline(&a(&["hyprland-dialog", "--title", "Application Not Responding", "--text", "x is not responding.", "--buttons"])));
        // Exact title (or --apptitle), "is not responding." text, and
        // exactly the Wait and Terminate buttons.
        let with = |title_flag: &str, title: &str, text: &str, buttons: &str| {
            is_anr_dialog_cmdline(&a(&["hyprland-dialog", title_flag, title, "--text", text, "--buttons", buttons]))
        };
        let txt = "An application x is not responding.\nWhat do you want to do with it?";
        assert!(with("--title", "Application Not Responding", txt, "Wait;Terminate"));
        assert!(with("--apptitle", "Application Not Responding", txt, "Terminate;Wait"));
        assert!(!with("--title", "Application Not Responding (fake)", txt, "Terminate;Wait"));
        assert!(!with("--title", "x Application Not Responding", txt, "Terminate;Wait"));
        assert!(!with("--title", "Application Not Responding", "x is not responding", "Terminate;Wait"));
        assert!(!with("--title", "Application Not Responding", txt, "Terminate;Wait;Delete files"));
        assert!(!with("--title", "Application Not Responding", txt, "Terminate now;Wait"));
        assert!(!with("--title", "Application Not Responding", txt, "Wait;Wait"));
        assert!(!with("--text", "Application Not Responding", txt, "Terminate;Wait"));
        // Conflicting second --buttons / --title / --text must be rejected.
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        assert!(!is_anr_dialog_cmdline(&s(&[
            "hyprland-dialog", "--title", ANR_TITLE, "--text", txt, "--buttons", "Wait;Terminate", "--buttons", "Cancel",
        ])));
        assert!(!is_anr_dialog_cmdline(&s(&[
            "hyprland-dialog", "--title", ANR_TITLE, "--apptitle", "Permission", "--text", txt, "--buttons", "Wait;Terminate",
        ])));
        assert!(!is_anr_dialog_cmdline(&s(&[
            "hyprland-dialog", "--title", ANR_TITLE,
            "--text", "An application A - a is not responding.",
            "--text", "An application B - b is not responding.",
            "--buttons", "Wait;Terminate",
        ])));
        assert!(is_anr_dialog_cmdline(&s(&[
            "hyprland-dialog", "--title=Application Not Responding", "--text=An application x is not responding.", "--buttons=Terminate;Wait",
        ])));
        assert_eq!(parse_cmdline(b"a\0b c\0\0"), vec!["a".to_string(), "b c".to_string(), String::new()]);
        assert_eq!(parse_cmdline(b"a\0b\0"), vec!["a".to_string(), "b".to_string()]);
        assert!(environ_has_sig(b"PATH=/bin\0HYPRLAND_INSTANCE_SIGNATURE=abc\0", "abc"));
        assert!(!environ_has_sig(b"HYPRLAND_INSTANCE_SIGNATURE=abcd\0", "abc"));
        assert!(!environ_has_sig(b"XHYPRLAND_INSTANCE_SIGNATURE=abc\0", "abc"));
    }

    #[test]
    fn dialogs_of_another_compositor_session_are_never_ours() {
        // Two Hyprland sessions of the same user: a dialog spawned by the
        // OTHER compositor (its child, but a different signature) is left
        // alone; an unreadable environment or no live compositor is never
        // proof either.
        let env_a = b"PATH=/bin\0HYPRLAND_INSTANCE_SIGNATURE=sigA_1\0".as_slice();
        let env_b = b"PATH=/bin\0HYPRLAND_INSTANCE_SIGNATURE=sigB_2\0".as_slice();
        assert!(dialog_session_ok(Some(env_a), Some("sigA_1")));
        assert!(!dialog_session_ok(Some(env_b), Some("sigA_1")));
        assert!(!dialog_session_ok(Some(b"PATH=/bin\0".as_slice()), Some("sigA_1")));
        assert!(!dialog_session_ok(None, Some("sigA_1")), "unreadable environ: never killed");
        assert!(!dialog_session_ok(Some(env_a), None));
        assert!(!dialog_session_ok(Some(b"HYPRLAND_INSTANCE_SIGNATURE=\0".as_slice()), Some("")));
    }

    #[test]
    fn grace_window_after_the_last_busy_tick() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let mut p = AnrPolicy::default();
        assert!(!p.want(false, at(0)));
        assert!(busy(Level::Elevated, false, false));
        assert!(busy(Level::Calm, true, false));
        assert!(busy(Level::Calm, false, true));
        assert!(!busy(Level::Calm, false, false));
        assert!(p.want(true, at(1))); // frozen
        assert!(p.want(false, at(2))); // thawed: grace
        assert!(p.want(false, at(30)));
        assert!(!p.want(false, at(31)));
        assert!(p.want(true, at(40)));
        assert!(p.want(false, at(69)));
        assert!(!p.want(false, at(71)));
    }

    #[test]
    fn dialog_selection_and_escalation() {
        let rows = [
            (100, 7, "hyprland-dialog", 1000, 20 * 1024),
            (101, 8, "hyprland-dialog", 0, 20 * 1024), // not ours
            (102, 9, "chrome", 1000, 20 * 1024),
            (103, 0, "hyprland-dialog", 1000, 20 * 1024), // no start time
            (104, 9, "hyprland-dialog", 1000, 300 * 1024), // leaking
        ];
        let ds = select_dialogs(&rows, 1000);
        assert_eq!(ds.iter().map(|d| d.pid).collect::<Vec<_>>(), vec![100, 104]);
        let mut r = DialogReaper::default();
        let t0 = Instant::now();
        let sigs = |v: Vec<(Dialog, i32)>| v.iter().map(|(d, s)| (d.pid, *s)).collect::<Vec<_>>();
        assert_eq!(sigs(r.plan(&ds, t0)), vec![(100, sys::SIGTERM), (104, sys::SIGKILL)]);
        assert_eq!(sigs(r.plan(&ds[..1], t0 + Duration::from_secs(1))), vec![]);
        assert_eq!(sigs(r.plan(&ds[..1], t0 + Duration::from_secs(2))), vec![(100, sys::SIGKILL)]);
        // A new process reusing the pid starts over with TERM.
        let reused = [Dialog { pid: 100, start: 99, rss_kb: 1 }];
        assert_eq!(sigs(r.plan(&reused, t0 + Duration::from_secs(3))), vec![(100, sys::SIGTERM)]);
    }

    #[test]
    fn anr_mode_tolerance_and_exact_restore() {
        assert_eq!(idle_pings("auto", 16384), Some(IDLE_TOLERANT_PINGS));
        assert_eq!(idle_pings("auto", 32768), None);
        assert_eq!(idle_pings("freeze", 16384), None);
        assert_eq!(idle_pings("off", 16384), None);
        assert!(want_suppress("off", false));
        assert!(!want_suppress("auto", false));
        assert!(want_suppress("auto", true));

        // 1. In calm on <=16 GB, tolerate_if raises pings 3 -> 6 while saving
        //    the true original (dialog=true, pings=3).
        let mut fake = Fake {
            dialog: Some(true),
            pings: Some(3),
            eval_ok: true,
            save_ok: true,
            cur_sig: Some("sigA".into()),
            ..Default::default()
        };
        let mut g = AnrGuard::new(&mut fake);
        assert!(g.tolerate_if(6, || true));
        assert_eq!(g.b.dialog, Some(true));
        assert_eq!(g.b.pings, Some(6));
        assert_eq!(g.b.file.as_ref().and_then(|s| s.pings), Some(3));
        // 2. Suppressing from tolerant preserves the saved original (pings=3, NOT 6!).
        assert!(g.suppress());
        assert_eq!(g.b.dialog, Some(false));
        assert_eq!(g.b.file.as_ref().and_then(|s| s.pings), Some(3));
        // 3. While something is frozen (idle=false), tolerate_if refuses to re-enable dialog!
        assert!(!g.tolerate_if(6, || false));
        assert_eq!(g.b.dialog, Some(false));
        // 4. Once thawed (idle=true), tolerate_if re-enables dialog at 6 pings.
        assert!(g.tolerate_if(6, || true));
        assert_eq!(g.b.dialog, Some(true));
        assert_eq!(g.b.pings, Some(6));
        // 5. If eval acknowledges "ok" without taking effect (racing reload),
        //    restore_if must NOT clear anr.json or lose the original pings=3!
        g.b.eval_noop = true;
        assert!(!g.restore_if(|| true));
        assert_eq!(g.b.pings, Some(6));
        assert_eq!(g.b.file.as_ref().and_then(|s| s.pings), Some(3));
        g.b.eval_noop = false;
        // 6. Full restore (shutdown or switching to "freeze") restores BOTH dialog=true AND pings=3!
        assert!(g.restore_if(|| true));
        assert_eq!(g.b.dialog, Some(true));
        assert_eq!(g.b.pings, Some(3));
        assert!(g.b.file.is_none());
    }

    #[test]
    fn tolerate_cached_skips_ipc_until_reload_mutation_or_ttl() {
        let mut fake = Fake {
            dialog: Some(true),
            pings: Some(3),
            eval_ok: true,
            save_ok: true,
            cur_sig: Some("sigA".into()),
            ..Default::default()
        };
        let mut g = AnrGuard::new(&mut fake);
        let t0 = Instant::now();
        let tok0 = TolerateToken { hypr_gen: 0, anr_meta: Some((1, 10, 0, 42)), frozen_meta: None };

        // First call performs full lock + verify + eval.
        assert!(g.tolerate_cached(6, tok0, t0, || true));
        assert_eq!(g.b.locks, 1);
        assert_eq!(g.b.pings, Some(6));

        // Second call within TTL with identical token: 0 locks, 0 IPCs!
        assert!(g.tolerate_cached(6, tok0, t0 + Duration::from_secs(2), || true));
        assert_eq!(g.b.locks, 1);

        // Hyprland config reload (`hypr_gen` bump) invalidates cache immediately and re-applies.
        g.b.pings = Some(3);
        let tok1 = TolerateToken { hypr_gen: 1, ..tok0 };
        assert!(g.tolerate_cached(6, tok1, t0 + Duration::from_secs(4), || true));
        assert_eq!(g.b.locks, 2);
        assert_eq!(g.b.pings, Some(6));

        // External CLI freeze+thaw mutating frozen_meta invalidates cache even within 2 s.
        g.b.dialog = Some(false);
        let tok2 = TolerateToken { frozen_meta: Some((99, 20, 0, 2)), ..tok1 };
        assert!(g.tolerate_cached(6, tok2, t0 + Duration::from_secs(6), || true));
        assert_eq!(g.b.locks, 3);
        assert_eq!(g.b.dialog, Some(true));

        // 30 s TTL expiry forces safety re-verification.
        assert!(g.tolerate_cached(6, tok2, t0 + Duration::from_secs(36), || true));
        assert_eq!(g.b.locks, 4);

        // suppress() invalidates cache so next calm tolerate_cached re-enables dialog.
        assert!(g.suppress());
        assert_eq!(g.b.dialog, Some(false));
        assert!(g.tolerate_cached(6, tok2, t0 + Duration::from_secs(38), || true));
        assert_eq!(g.b.dialog, Some(true));
    }
}
