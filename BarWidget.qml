// Omarchy Task Manager: freeze/resume memory-hogging apps.
// - Pill: tasks glyph + red badge (or live CPU/MEM stats, eye toggle).
// - Popup: native movable window, including across monitors.
// - Frozen apps get a grey veil exactly over their windows.
// - Process tree per app, per-row sparklines, historical CPU/RAM graph.
import QtQuick 6.11
import QtQuick.Layouts
import Quickshell
import Quickshell.Hyprland
import Quickshell.Io
import Quickshell.Wayland
import qs.Ui
import qs.Commons
import "Shared.js" as Shared
import "UiSafety.js" as UiSafety

BarWidget {
  id: root
  moduleName: "io.github.avillagran.omarchy-task-manager"

  Typo {
    id: typo
    family: Style.font.family
    dpr: Screen.devicePixelRatio || 1
  }

  property var apps: []
  // Foreign (system) daemons: informational section, no actions.
  property var system: []

  // The row list renders from a ListModel reconciled in place: assigning a
  // fresh array to a Repeater destroys and recreates every delegate on each
  // poll (the visible "jumps"). set()/move() keep delegates alive — CPU%
  // text and sparklines update without any re-layout flash.
  ListModel { id: appsModel }

  function reconcileApps(arr) {
    var i, j, k
    for (i = appsModel.count - 1; i >= 0; i--) {
      var pid = appsModel.get(i).pid
      var found = false
      for (k = 0; k < arr.length; k++) if (arr[k].pid === pid) { found = true; break }
      if (!found) appsModel.remove(i)
    }
    for (j = 0; j < arr.length; j++) {
      var a = arr[j]
      var idx = -1
      for (i = 0; i < appsModel.count; i++) if (appsModel.get(i).pid === a.pid) { idx = i; break }
      var roles = {
        "pid": a.pid, "name": a.name, "title": a.title || "",
        "rss_mb": a.rss_mb, "swap_mb": a.swap_mb || 0, "gpu_mb": a.gpu_mb || 0,
        "frozen": !!a.frozen, "procs": a.procs || 1,
        "windows": a.windows || 0, "unit": a.unit || ""
      }
      if (idx === -1) appsModel.append(roles)
      else {
        // Diff-first: ListModel.set() emits dataChanged even for identical
        // values, which repaints rows and can shift heights (wintitles).
        var cur = appsModel.get(idx)
        var diff = {}
        var changed = false
        for (var key in roles) {
          if (cur[key] !== roles[key]) { diff[key] = roles[key]; changed = true }
        }
        if (changed) appsModel.set(idx, diff)
      }
    }
    // Order to match arr via move() (delegate reuse, no rebuild flash).
    for (i = 0; i < arr.length && i < appsModel.count; i++) {
      if (appsModel.get(i).pid !== arr[i].pid) {
        for (j = i + 1; j < appsModel.count; j++) {
          if (appsModel.get(j).pid === arr[i].pid) { appsModel.move(j, i, 1); break }
        }
      }
    }
  }
  property var frozenWins: []
  // Veil model: the ADDRESS list (stable strings, so Variants keeps each
  // delegate across scans) plus addr -> window rect for the delegates.
  property var frozenWinAddrs: []
  property var frozenWinMap: ({})
  // Persistent App Shelf ("Aparcar / Shelve") + optional Hyprland Ghost Windows.
  property var shelfEntries: []
  property var shelfGhostIds: []
  property var shelfGhostMap: ({})
  property string _lastShelfJson: ""
  property bool parkGhostMode: false
  property bool shelfCollapsed: false
  property bool parkBusy: false
  property var parkNotice: null
  property var _wakeQueue: []
  // pressure.default_max_ram from the engine: the RAM-adaptive watchdog
  // threshold used while the user has not set one.
  property int defaultMaxRam: 94
  property var monitors: []
  property int frozenCount: 0
  property int memAvailMb: 0
  property int memTotalMb: 0
  property int memFileCacheMb: 0
  property real memEffectiveAvailPct: 0.0
  property int memSwappiness: -1
  property real psiSome10: 0.0
  property int swapUsedMb: 0
  property int swapDiskUsedMb: 0
  property int umaGpuMb: 0
  property var compStats: null
  property bool zswapAvailable: true
  property bool zswapEnabled: true
  property bool zramBacked: false
  property var background: []
  property bool pressureCritical: false
  property string governorLevel: "calm"
  property bool govEnabled: true
  property bool govFilecacheGuard: false
  // MB/s of evicted file cache the kernel is reading back (the guard's signal).
  property real govRefaultMbS: 0
  // CPU QoS is on because the CPUs are contended (no memory pressure needed).
  property bool govCpuBusy: false
  property int govReclaimedMb: 0
  property var govLimited: []
  property var govNapped: []
  property var govEvents: []
  property int govStallSomeMs: 0
  property int govStallFullMs: 0
  property var govNudge: null
  property int govTimerslackCount: 0
  property int govCpuIdleCount: 0
  property bool govSchedExt: false
  property int govIoQosCount: 0
  property real govIoPsiSome10: 0.0
  property bool govFrameGuardActive: false
  property bool govFocusBoostActive: false
  property bool govBtrfsRoot: false
  // v0.7 runtime stack detail (all optional in older state payloads).
  property string govRootIoSched: ""
  property string govSchedExtOps: ""
  property string govFrameGuardReason: ""
  property var govLimitedByUnit: ({})
  property var govNappedByUnit: ({})
  property bool govHasEcoNap: false

  function compSavedMb() {
    var c = root.compStats
    if (!c || !(c.orig_mb > c.used_mb)) return 0
    return Math.max(0, (c.orig_mb || 0) - (c.used_mb || 0))
  }

  function compRatio() {
    var c = root.compStats
    if (!c || !(c.used_mb > 0) || !(c.orig_mb > 0)) return 0.0
    return c.orig_mb / c.used_mb
  }

  function memRuleFor(name) {
    if (!name || !root.prefs || !root.prefs.memRules) return ""
    var r = root.prefs.memRules[name]
    return (r === "pin" || r === "eager") ? r : ""
  }

  function cycleMemRule(name) {
    if (!name || !root.engineReady) return
    var cur = root.memRuleFor(name)
    var next = (cur === "") ? "pin" : (cur === "pin" ? "eager" : "smart")
    var p = Object.assign({}, root.prefs || {})
    var rules = Object.assign({}, p.memRules || {})
    if (next === "smart") delete rules[name]
    else rules[name] = next
    p.memRules = rules
    root.prefs = p
    root._lastPrefsJson = ""
    Quickshell.execDetached([root.binPath, "rule", name, next])
  }

  // Bounded, printable-only copy of a short engine-provided label
  // (scheduler names, Frame-Guard reasons). Non-strings become "".
  function govShortStr(v, maxLen) {
    if (typeof v !== "string") return ""
    var t = v.replace(/[^A-Za-z0-9 ._%:+\/-]/g, "").trim()
    return t.length > maxLen ? t.slice(0, maxLen) : t
  }

  function formatGovEvent(ev) {
    if (!ev || !ev.kind) return ""
    var app = ev.app || ""
    var body = ""
    if (ev.kind === "compress") body = root.trFmt("govEvCompress", root.fmtMem(ev.mb || 0))
    else if (ev.kind === "throttle") body = root.trFmt("govEvThrottle", root.fmtMem(ev.mb || 0))
    else if (ev.kind === "filecache") body = root.trFmt("govEvFilecache", root.fmtMem(ev.mb || 0))
    else if (ev.kind === "unnap") body = root.tr("govEvUnnap")
    else if (ev.kind === "io_idle") body = root.tr("govEvIoIdle")
    else if (ev.kind === "frame_guard") body = root.tr("govEvFrameGuard")
    else if (ev.kind === "focus_boost") body = root.tr("govEvFocusBoost")
    else body = String(ev.kind)
    var r = ev.reason ? (" (" + ev.reason + ")") : ""
    return (app ? (app + " · ") : "") + body + r
  }

  function govNudgeAppObj() {
    var n = root.govNudge
    if (!n || !n.app) return null
    for (var i = 0; i < root.allApps.length; i++) {
      var a = root.allApps[i]
      if (a && a.name === n.app && !a.frozen) return a
    }
    return null
  }

  function govNudgeText() {
    var n = root.govNudge
    if (!n || !n.kind) return ""
    if (n.kind === "zram_full") return root.trFmt("nudgeZramFull", root.fmtMem(n.mb || 0))
    if (n.kind === "runway") return root.trFmt("nudgeRunway", n.secs || 1)
    return ""
  }

  // Theme-safe alpha dimming (works on both dark and light Omarchy themes).
  function dimText(alpha) {
    return Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, alpha)
  }

  readonly property color govTint: (root.disableOptimizations || !root.govEnabled || root.governorProfile === "off")
                                   ? Color.muted
                                   : (root.governorLevel === "critical" ? Color.urgent
                                      : (root.governorLevel === "elevated" ? Color.warning : Color.accent))

  function govStatusSummary() {
    // 1. Live Smart Nudge takes priority when zram is full or runway is short.
    var nudge = root.govNudgeText()
    if (nudge !== "") return nudge
    // 2. 8-second live Explain flash of the newest governor action.
    if (root.govEvents.length > 0) {
      var newest = root.govEvents[root.govEvents.length - 1]
      var nowS = Math.floor(Date.now() / 1000)
      if (newest && newest.ts > 0 && Math.abs(nowS - newest.ts) <= 8) {
        return root.formatGovEvent(newest)
      }
    }
    var parts = []
    if (root.govLimited.length > 0) {
      var limNames = []
      for (var i = 0; i < Math.min(root.govLimited.length, 2); i++) {
        var e = root.govLimited[i]
        limNames.push((e.name || e.unit) + " ≤" + root.fmtMem(e.high_mb || 0))
      }
      if (root.govLimited.length > 2) limNames.push("+" + (root.govLimited.length - 2))
      parts.push(root.tr("govLimiting") + ": " + limNames.join(", "))
    }
    if (root.govNapped.length > 0) {
      parts.push(root.trFmt(root.govHasEcoNap ? "govNapCountEco" : "govNapCount", root.govNapped.length))
    }
    if (root.govCpuBusy) {
      parts.push(root.tr("govCpuBusy"))
    }
    if (root.govFilecacheGuard) {
      parts.push(root.tr("govCacheGuard") + " (" + root.govRefaultMbS.toFixed(1) + " MB/s)")
    }
    if (root.govFrameGuardActive) {
      parts.push(root.tr("govFrameGuardActive"))
    }
    if (root.govFocusBoostActive) {
      parts.push(root.tr("govFocusBoostActive"))
    }
    if (root.govIoQosCount > 0) {
      parts.push(root.trFmt("stackIoQos", root.govIoQosCount))
    }
    if (parts.length > 0) {
      var savedMb = root.compSavedMb()
      if (savedMb >= 64) parts.push(root.trFmt("memSaved", root.fmtMem(savedMb), root.compRatio().toFixed(1)))
      return parts.join("  ·  ")
    }
    // Calm idle summary: clean file cache, live stall proof, and effective headroom.
    var calm = []
    if (root.memFileCacheMb > 0) {
      calm.push(root.tr("govCache") + " " + root.fmtMem(root.memFileCacheMb)
                + (root.govRefaultMbS >= 0.5 ? " ↻" + root.govRefaultMbS.toFixed(1) + " MB/s" : ""))
    }
    if (root.govStallFullMs === 0 && root.govStallSomeMs < 50) {
      calm.push(root.tr("govNoStalls5m"))
    } else if (root.govStallSomeMs >= 50) {
      calm.push(root.trFmt("govStalls5m", root.govStallSomeMs))
    }
    if (root.zramBacked && root.memEffectiveAvailPct > (100 - root.memUsedPct + 3)) {
      calm.push(root.trFmt("govEffFree", Math.round(root.memEffectiveAvailPct)))
    }
    return calm.join("  ·  ")
  }

  function govHoverDetail() {
    var lines = []
    var stallStr = (root.govStallSomeMs === 0 && root.govStallFullMs === 0)
                   ? root.tr("govNoStalls5m")
                   : root.trFmt("govStalls5m", root.govStallSomeMs)
                     + (root.govStallFullMs > 0 ? " (full " + root.govStallFullMs + " ms)" : "")
    lines.push("PSI " + root.psiSome10.toFixed(1) + "  ·  " + stallStr
               + (root.memSwappiness >= 0 ? "  ·  swappiness " + root.memSwappiness : ""))
    if (root.compStats && root.compStats.orig_mb > 0) {
      var c = root.compStats
      var saved = root.compSavedMb()
      lines.push((c.kind || "zram") + (c.algo ? (" " + c.algo) : "") + ": "
                 + root.fmtMem(c.orig_mb) + " → " + root.fmtMem(c.used_mb)
                 + (saved > 0 ? (" (" + root.trFmt("memSaved", root.fmtMem(saved), root.compRatio().toFixed(1)) + ")") : "")
                 + (root.swapDiskUsedMb > 0 ? ("  ·  " + root.trFmt("memOnDisk", root.fmtMem(root.swapDiskUsedMb))) : ""))
    }
    var aux = []
    aux.push(root.tr("govCache") + " " + root.fmtMem(root.memFileCacheMb)
             + " (↻ " + root.govRefaultMbS.toFixed(1) + " MB/s)")
    if (root.umaGpuMb >= 64) aux.push("UMA GPU " + root.fmtMem(root.umaGpuMb))
    if (root.govTimerslackCount > 0) aux.push("timerslack: " + root.govTimerslackCount + " threads")
    if (root.govCpuIdleCount > 0) aux.push("SCHED_IDLE: " + root.govCpuIdleCount)
    if (root.govIoQosCount > 0) aux.push("I/O QoS: " + root.govIoQosCount)
    if (root.govIoPsiSome10 >= 0.5) aux.push("I/O PSI " + root.govIoPsiSome10.toFixed(1))
    if (root.govRootIoSched !== "") aux.push("io: " + root.govRootIoSched)
    if (root.govFrameGuardActive) aux.push(root.govFrameGuardReason !== ""
                                           ? root.trFmt("stackFrameGuardReason", root.govFrameGuardReason)
                                           : "Frame-Guard")
    if (root.govFocusBoostActive) aux.push("Focus Boost")
    if (root.govBtrfsRoot) aux.push("btrfs")
    if (root.govSchedExt) aux.push(root.govSchedExtOps !== "" ? ("sched_ext: " + root.govSchedExtOps) : "sched_ext active")
    lines.push(aux.join("  ·  "))
    if (root.govLimited.length > 0) {
      var lim = []
      for (var i = 0; i < Math.min(root.govLimited.length, 6); i++) {
        var e = root.govLimited[i]
        lim.push((e.name || e.unit) + " ≤" + root.fmtMem(e.high_mb || 0))
      }
      lines.push(root.tr("govLimiting") + ": " + lim.join(", "))
    }
    if (root.govNapped.length > 0) {
      var nap = []
      for (var j = 0; j < Math.min(root.govNapped.length, 6); j++) {
        var n = root.govNapped[j]
        nap.push(n.name || n.unit)
      }
      lines.push(root.tr("govNapping") + ": " + nap.join(", "))
    }
    if (root.govFilecacheGuard) {
      lines.push(root.trFmt("govCacheGuardDesc", root.govRefaultMbS.toFixed(1)))
    }
    if (root.govEvents.length > 0) {
      var start = Math.max(0, root.govEvents.length - 5)
      for (var k = root.govEvents.length - 1; k >= start; k--) {
        var line = root.formatGovEvent(root.govEvents[k])
        if (line) lines.push("• " + line)
      }
    }
    return lines.join("\n")
  }
  property var openMonitors: []
  property bool monitorsDrawerOpen: false
  readonly property bool monitorsOpen: root.openMonitors.length > 0
  readonly property var monitorModes: ["rings", "pulse", "cores", "horizon", "dial", "matrix", "orbit", "strata"]
  function toggleMonitor(style) {
    var m = (root.monitorModes.indexOf(style) >= 0) ? style : "rings"
    var cur = root.openMonitors.slice()
    var idx = cur.indexOf(m)
    if (idx >= 0) cur.splice(idx, 1)
    else cur.push(m)
    Shared.setMonitors(cur)
  }
  function closeMonitor(style) {
    var idx = root.openMonitors.indexOf(style)
    if (idx < 0) return
    var cur = root.openMonitors.slice()
    cur.splice(idx, 1)
    Shared.setMonitors(cur)
  }
  onOpenMonitorsChanged: {
    root.syncWatchHints()
    if (root.veilOwner && root.monitorsOpen) {
      root.refreshHistory()
      root.refresh()
    }
  }
  property real dismissedAt: 0
  // Popup visibility is SHARED across instances in memory (Shared.js). The
  // shell preloads a ghost BarWidget instance and its IpcHandler/open()
  // calls can land on the ghost (whose popup would be invisible); only the
  // owner instance renders the card.
  property bool popupOpen: false
  function writePopupState(opened) {
    Shared.setPopup(opened)
    // Skip redundant `popup 0|1` subprocess fork while the owner's Rust NDJSON stream
    // is alive (p1/p0 reaches the daemon in <1 ms via stdin).
    if (!Shared.ownerStreamAlive()) {
      Quickshell.execDetached([root.binPath, "popup", opened ? "1" : "0"])
    }
  }
  property bool pinned: false
  property var prefs: ({})
  property var hist: ({})
  property real cpuNow: 0.0
  property real memNow: 0.0
  property var expandedProcs: ({})
  property var suggestions: []
  property var procsRaw: ({})
  property var procsData: ({})
  property var procsQueue: []
  property int pendingProcsPid: 0
  readonly property string binDir: (typeof manifest !== 'undefined' && manifest.__sourceDir)
                                   ? manifest.__sourceDir.replace(/\/$/, '') + '/bin'
                                   : Qt.resolvedUrl("bin").toString().replace("file://", "")
  readonly property string rustPath: root.binDir + "/task-manager-launch.sh"
  readonly property string lightPath: root.binDir + "/task-manager-light.sh"
  readonly property string buildPath: root.binDir + "/task-manager-build.sh"
  readonly property string updateCheckPath: root.binDir + "/task-manager-update-check.py"

  // --- engines --------------------------------------------------------------
  // Light: bin/task-manager.py on the stock Python, nothing to build; it runs
  // every command from the first second. Full: the Rust engine built locally
  // from bin/task-manager-rs (offline, locked; a no-op when the binary already
  // matches the source), which adds the low-overhead memory governor and keeps
  // global CPU/memory history while the card is closed. Both speak the same commands and JSON.
  // engineState: "checking" → "ready" (Rust built) | "nocargo" | "failed" |
  // "skipped" (the user keeps the light engine).
  property string engineState: "checking"
  property bool buildAsked: false
  readonly property bool lightChosen: root.pref("engine", "auto") === "light"
  readonly property bool engineFull: root.engineState === "ready" && !root.lightChosen
  readonly property bool engineReady: true
  // Long-running helpers (watch, follow) wait until the engine is settled so
  // they start once, on the engine that stays.
  readonly property bool engineSettled: root.engineState !== "checking"
  readonly property string binPath: root.engineFull ? root.rustPath : root.lightPath
  property string engineError: ""
  Process {
    id: engineBuild
    command: root.capped(16384, 900, [root.buildPath])
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.engineError = (text || "").slice(0, 16384).trim().slice(-600)
    }
    onExited: function(code) {
      root.engineState = code === 0 ? "ready" : (code === 127 ? "nocargo" : "failed")
      root.refresh()
    }
  }
  function buildEngine() {
    if (engineBuild.running) return
    root.engineState = "checking"
    root.engineError = ""
    engineBuild.running = true
  }
  // Called once the first state (and with it the saved prefs) is known: a
  // user who keeps the light engine never pays for a cargo build.
  function settleEngine() {
    if (root.buildAsked) return
    root.buildAsked = true
    if (root.lightChosen) root.engineState = "skipped"
    else root.buildEngine()
  }
  function chooseEngine(light) {
    root.setPref("engine", light ? "light" : "auto")
    if (!light && root.engineState !== "ready") root.buildEngine()
  }
  // Switching engines restarts the long-running helpers on the new one.
  onBinPathChanged: {
    if (watchProc.running) root.watchDead = true
    if (veilEventsProc.running) root.veilEventsDead = true
  }

  // --- bounded subprocess output -------------------------------------------
  // Every collected command runs under a timeout and a byte ceiling: argv
  // is passed as positional parameters (never spliced into the shell
  // program), stderr is discarded, the exit status survives the pipe, and
  // output that reaches the ceiling is rejected by clip().
  function capped(bytes, seconds, argv) {
    return ["sh", "-c", "set -o pipefail; timeout -k 1 " + seconds + " \"$@\" 2>/dev/null | head -c " + (bytes + 1),
            "sh"].concat(argv)
  }
  function clip(text, bytes) {
    var t = text || ""
    return t.length > bytes ? "" : t
  }
  readonly property int capSmall: 65536
  readonly property int capJson: 4194304

  // Process identity for every action: pid plus its kernel start time, so a
  // recycled pid can never receive a signal meant for an exited process.
  function tok(p) {
    if (!p || !(p.pid > 0)) return "0"
    return (p.start > 0) ? (p.pid + ":" + p.start) : String(p.pid)
  }

  // Values spliced into Hyprland Lua dispatch strings: only plain integers
  // and window addresses, so compositor data can never inject Lua.
  function luaInt(v) {
    var n = Math.round(Number(v))
    return isFinite(n) ? String(Math.max(-1000000, Math.min(1000000, n))) : "0"
  }
  function safeAddr(a) {
    return (/^0x[0-9a-fA-F]{1,16}$/.test(a || "")) ? a : ""
  }

  // Icon font: an EXPLICIT Nerd Font family. Qt's "monospace" alias lets
  // fontconfig hand PUA codepoints to random fallback fonts (F0EE0 rendered
  // as a cloud-upload glyph); both FiraCode NF and JetBrainsMono NF on this
  // system cover every glyph we use, but only when named explicitly.
  property string iconFont: "JetBrainsMono Nerd Font"
  // Font Awesome glyphs (F0AE/F2DB/F1B3/F013/F161...) live in FiraCode NF,
  // not JetBrainsMono — the bar pill icons use it directly, no fallback.
  property string faFont: "FiraCode Nerd Font"

  // Bar pill display mode: "off" (icon only) / "numbers" / "numbers+graph".
  // Legacy boolean barStats maps to off/numbers.
  property string barMode: {
    var m = root.prefs["barMode"]
    if (m === "off" || m === "numbers" || m === "graph") return m
    return root.pref("barStats", false) ? "numbers" : "off"
  }
  function cycleBarMode() {
    var next = barMode === "off" ? "numbers" : (barMode === "numbers" ? "graph" : "off")
    setPref("barMode", next)
  }

  // Memory governor profile: auto (RAM-adaptive) / proactive / conservative / off.
  readonly property string governorProfile: {
    var p = root.prefs["governorProfile"]
    return (p === "proactive" || p === "conservative" || p === "off") ? p : "auto"
  }
  function cycleGovernorProfile() {
    var order = ["auto", "proactive", "conservative", "off"]
    setPref("governorProfile", order[(order.indexOf(root.governorProfile) + 1) % order.length])
  }
  // Fine-grained governor & low-power toggles (useful on 8 GB / fanless / <=2 P-core laptops).
  readonly property bool govReclaim: root.pref("govReclaim", true) === true
  readonly property bool govAppNap: root.pref("govAppNap", true) === true
  readonly property string govSessionBoost: {
    var m = root.prefs["govSessionBoost"]
    return (m === "on" || m === "off") ? m : "auto"
  }
  function cycleSessionBoost() {
    var order = ["auto", "on", "off"]
    setPref("govSessionBoost", order[(order.indexOf(root.govSessionBoost) + 1) % order.length])
  }
  readonly property bool govIoQos: root.pref("govIoQos", false) === true
  readonly property bool govTimerslack: root.pref("govTimerslack", true) === true
  readonly property bool govFrameGuard: root.pref("govFrameGuard", false) === true
  readonly property bool govFocusBoost: root.pref("govFocusBoost", false) === true
  readonly property bool disableOptimizations: root.pref("disableOptimizations", false) === true
  readonly property bool smoothGraphs: root.pref("smoothGraphs", true) === true
  onSmoothGraphsChanged: root.syncWatchHints()
  readonly property string graphStyle: {
    var s = root.prefs["graphStyle"]
    return (s === "clean" || s === "border" || s === "fill" || s === "both") ? s : "border"
  }
  readonly property bool graphHasBorder: root.graphStyle === "border" || root.graphStyle === "both"
  readonly property bool graphHasFill: root.graphStyle === "fill" || root.graphStyle === "both"

  // ANR dialog guard mode: auto (RAM-adaptive) / freeze (only while frozen/pressured) / off.
  readonly property string anrMode: {
    var m = root.prefs["anrMode"]
    return (m === "freeze" || m === "off") ? m : "auto"
  }
  function cycleAnrMode() {
    var order = ["auto", "freeze", "off"]
    setPref("anrMode", order[(order.indexOf(root.anrMode) + 1) % order.length])
  }

  // Visual monitor window appearance (shared across all visual monitor windows).
  readonly property string monitorSurface: {
    var s = root.prefs["monitorSurface"]
    return (s === "solid" || s === "clear") ? s : "glass"
  }
  function cycleMonitorSurface() {
    var order = ["glass", "solid", "clear"]
    setPref("monitorSurface", order[(order.indexOf(root.monitorSurface) + 1) % order.length])
  }
  readonly property bool monitorLabels: root.pref("monitorLabels", true) === true
  readonly property bool checkUpdates: root.pref("checkUpdates", true) !== false

  // --- 4-hour release update checker (opt-out in Settings) -----------------
  // Queries raw.githubusercontent.com manifest.json with ETag/304 every 4h,
  // caches under ~/.cache/omarchy-task-manager/update-check.json, notifies
  // once per new version, and delegates upgrades to `omarchy plugin update`.
  property bool updateAvailable: false
  property string updateCurrent: ""
  property string updateLatest: ""
  property bool canOmarchyUpdate: false
  property bool updateChecking: false
  property bool updateCheckedOnce: false
  property bool updateCheckForce: false
  property bool updateRunning: false
  property string updateError: ""
  function safeSemver(s) {
    return (typeof s === "string" && /^\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(s)) ? s : ""
  }
  function runUpdateCheck(force) {
    if (updateCheckProc.running) return
    if (!force && !root.checkUpdates) return
    root.updateCheckForce = !!force
    root.updateChecking = true
    var argv = ["/usr/bin/python3", "-I", "-S", root.updateCheckPath]
    if (force) argv.push("--force")
    if (root.checkUpdates && root.i18n && root.i18n["en"]) {
      argv.push("--notify-title", root.tr("updateNotifyTitle"))
      argv.push("--notify-body", root.tr("updateNotifyBody"))
    }
    updateCheckProc.command = root.capped(8192, 10, argv)
    updateCheckProc.running = true
  }
  function runPluginUpdate() {
    if (!root.canOmarchyUpdate || pluginUpdateProc.running) return
    root.updateRunning = true
    root.updateError = ""
    pluginUpdateProc.running = true
  }
  Process {
    id: pluginUpdateProc
    // Official Omarchy plugin updater in non-interactive --yes mode:
    // no raw git diff pager, validates manifest with rollback, reloads shell.
    command: ["sh", "-c", "set -o pipefail; timeout -k 1 60 omarchy-plugin-update io.github.avillagran.omarchy-task-manager --yes 2>&1 | head -c 4096"]
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var msg = (text || "").trim().split("\n").pop() || ""
        root.updateError = msg.slice(0, 160)
      }
    }
    onExited: function(code) {
      root.updateRunning = false
      if (code === 0) {
        root.updateError = ""
        root.runUpdateCheck(true)
        // Quickshell caches compiled QML across in-process reloadPlugins;
        // trigger a detached shell restart so updated QML loads cleanly.
        root.shellReset(0)
      }
    }
  }
  Process {
    id: updateCheckProc
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        try {
          var u = JSON.parse(root.clip(text, 8192) || "{}")
          var cur = root.safeSemver(u.current)
          var lat = root.safeSemver(u.latest)
          if (cur !== "") root.updateCurrent = cur
          if (lat !== "") root.updateLatest = lat
          root.canOmarchyUpdate = u.can_update === true
          root.updateAvailable = u.update_available === true && cur !== "" && lat !== ""
          root.updateCheckedOnce = true
        } catch (e) {}
      }
    }
    onExited: root.updateChecking = false
  }
  // Wait 30 s after shell start so startup pays zero network cost; then poll every 4h.
  Timer {
    id: updateInitTimer
    interval: 30000
    repeat: false
    running: root.checkUpdates
    onTriggered: root.runUpdateCheck(false)
  }
  Timer {
    id: updatePollTimer
    interval: 14400000
    repeat: true
    running: root.checkUpdates
    onTriggered: root.runUpdateCheck(false)
  }

  // Card geometry, persisted across sessions.
  property int cardW: parseInt(root.prefs["cardW"] || "560") || 560
  property int cardH: parseInt(root.prefs["cardH"] || "640") || 640

  // Width per mode, FIXED within each mode (digits are fixed-width, so 9→10
  // never jitters). "off" shrinks to the icon so the bar packs it naturally.
  implicitWidth: barMode === "off" ? 30 : (barMode === "graph" ? 184 : 108)
  implicitHeight: barSize

  // --- i18n (same self-contained pattern as omarchy-x-panel) ---------------
  property var i18n: ({})
  property string lang: {
    var l = Quickshell.env("LANGUAGE") || Quickshell.env("LANG") || "en"
    l = l.split(":")[0].split(".")[0].split("_")[0]
    return l || "en"
  }
  function tr(k) {
    if (root.i18n[root.lang] && root.i18n[root.lang][k] !== undefined) return root.i18n[root.lang][k]
    if (root.i18n["en"] && root.i18n["en"][k] !== undefined) return root.i18n["en"][k]
    return k
  }
  function trFmt(k, a, b) {
    var s = root.tr(k)
    if (a !== undefined && s.indexOf("%1") >= 0) s = s.replace("%1", String(a))
    if (b !== undefined && s.indexOf("%2") >= 0) s = s.replace("%2", String(b))
    return s
  }
  Process {
    id: i18nLoader
    command: root.capped(262144, 5, ["head", "-c", "262145", "--", Qt.resolvedUrl("i18n.json").toString().replace("file://", "")])
    running: true
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: { try { root.i18n = JSON.parse(root.clip(text, 262144) || "{}") } catch (e) {} }
    }
  }

  // --- lazy in-app changelog (0 forks at startup; loaded on first open) ----
  property var changelogEntries: []
  property bool changelogLoaded: false
  property bool changelogLoading: false
  function loadChangelog() {
    if (root.changelogLoaded || root.changelogLoading) return
    root.changelogLoading = true
    changelogLoader.running = true
  }
  function clText(obj) {
    if (!obj || typeof obj !== "object") return ""
    var s = obj[root.lang]
    if (typeof s === "string" && s.length > 0) return s
    return (typeof obj["en"] === "string") ? obj["en"] : ""
  }
  function clItems(obj) {
    if (!obj || typeof obj !== "object") return []
    if (Array.isArray(obj[root.lang])) return obj[root.lang]
    if (Array.isArray(obj["en"])) return obj["en"]
    return []
  }
  Process {
    id: changelogLoader
    command: root.capped(262144, 5, ["head", "-c", "262145", "--", Qt.resolvedUrl("changelog.json").toString().replace("file://", "")])
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        try {
          var parsed = JSON.parse(root.clip(text, 262144) || "[]")
          if (Array.isArray(parsed)) root.changelogEntries = parsed
        } catch (e) {}
        root.changelogLoaded = true
      }
    }
    onExited: root.changelogLoading = false
  }

  // Icon toggle button with an explicit monospace (Nerd Font) glyph —
  // qs.Ui Button's font has no MDI private-use glyphs (renders tofu).
  component IconBtn: Rectangle {
    id: ib
    property string glyph: ""
    property bool active: false
    property bool danger: false
    // Shown under the button on hover (right-aligned: buttons sit at the
    // card's right edge).
    property string hint: ""
    // Keyboard modifiers of the last click (SUPER+click = forced reset).
    property int mods: 0
    signal clicked()
    implicitWidth: 26
    implicitHeight: 26
    radius: 6
    z: ibMa.containsMouse ? 10 : 0
    color: danger ? Qt.rgba(Color.urgent.r, Color.urgent.g, Color.urgent.b, ibMa.containsMouse ? 0.24 : 0.16)
                  : active ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.16)
                           : ibMa.containsMouse ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.08)
                                                : "transparent"
    border.color: danger ? Color.urgent
                         : active ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.75)
                                  : ibMa.containsMouse ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.22)
                                                       : "transparent"
    border.width: 1
    Text {
      id: ibGlyph
      textFormat: Text.PlainText
      x: typo.glyphX(ib.width, ibGlyph)
      y: typo.glyphY(ib.height, ibGlyph)
      text: ib.glyph
      color: ib.danger ? Color.urgent : ib.active ? Color.accent : root.dimText(ibMa.containsMouse ? 1.0 : 0.78)
      font.family: root.iconFont
      font.pixelSize: Style.font.body
    }
    MouseArea {
      id: ibMa
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: function(mouse) { ib.mods = mouse.modifiers; ib.clicked() }
    }
    Rectangle {
      visible: ibMa.containsMouse && ib.hint !== ""
      anchors.right: parent.right
      anchors.top: parent.bottom
      anchors.topMargin: 4
      width: Math.min(hintText.implicitWidth, 280) + 12
      height: hintText.implicitHeight + 8
      radius: 4
      color: Color.popups.background
      border.color: ib.danger ? Color.urgent : Color.popups.border
      border.width: 1
      Text {
        textFormat: Text.PlainText
        id: hintText
        anchors.centerIn: parent
        width: Math.min(implicitWidth, 280)
        text: ib.hint
        color: Color.popups.text
        font.family: Style.font.family
        font.pixelSize: Style.font.caption
        wrapMode: Text.WordWrap
      }
    }
  }

  // Compact row action button (pause/resume/kill): neutral at rest, lights up
  // on hover or when active (resume), keeping rows visually calm.
  component RowBtn: Rectangle {
    id: rb
    property string glyph: ""
    property bool danger: false
    property bool accent: false
    signal clicked()
    implicitWidth: 22
    implicitHeight: 22
    radius: 5
    Layout.alignment: Qt.AlignVCenter
    color: rbMa.containsMouse
           ? (danger ? Qt.rgba(Color.urgent.r, Color.urgent.g, Color.urgent.b, 0.18)
                     : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.10))
           : (accent ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.16) : "transparent")
    border.color: rbMa.containsMouse
                  ? (danger ? Qt.rgba(Color.urgent.r, Color.urgent.g, Color.urgent.b, 0.75)
                            : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.40))
                  : (accent ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.75) : "transparent")
    border.width: 1
    Text {
      id: rbGlyph
      textFormat: Text.PlainText
      x: typo.glyphX(rb.width, rbGlyph)
      y: typo.glyphY(rb.height, rbGlyph)
      text: rb.glyph
      color: (rb.danger && rbMa.containsMouse) ? Color.urgent
             : rb.accent ? Color.accent
             : root.dimText(rbMa.containsMouse ? 0.95 : 0.55)
      font.family: root.iconFont
      font.pixelSize: 10
    }
    MouseArea {
      id: rbMa
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: parent.clicked()
    }
  }

  // App icon from its desktop entry; a lettered tile when there is none.
  component AppIcon: Item {
    id: ai
    property string cls: ""
    property string name: ""
    property bool dim: false
    property int size: 20
    implicitWidth: size
    implicitHeight: size
    Layout.alignment: Qt.AlignVCenter
    readonly property string src: { root.iconEpoch; return root.iconFor(ai.cls, ai.name) }
    Image {
      id: aiImg
      anchors.fill: parent
      source: ai.src
      sourceSize.width: ai.size * 2
      sourceSize.height: ai.size * 2
      asynchronous: true
      smooth: true
      visible: status === Image.Ready
      opacity: ai.dim ? 0.45 : 1
    }
    Rectangle {
      anchors.fill: parent
      visible: aiImg.status !== Image.Ready
      radius: 5
      color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, ai.dim ? 0.10 : 0.22)
      Text {
        id: aiLetter
        textFormat: Text.PlainText
        x: 0
        width: parent.width
        y: typo.capY(parent.height, aiLetter)
        horizontalAlignment: Text.AlignHCenter
        text: (ai.name || "?").charAt(0).toUpperCase()
        color: Color.popups.text
        font.family: Style.font.family
        font.pixelSize: Math.round(ai.size * 0.55)
        font.bold: true
      }
    }
  }

  // Right-aligned number column: one width in the header and every row, so
  // the CPU and RAM figures line up.
  component ValueCell: Text {
    property int cellWidth: 56
    Layout.preferredWidth: cellWidth
    Layout.minimumWidth: cellWidth
    Layout.alignment: Qt.AlignVCenter
    horizontalAlignment: Text.AlignRight
    textFormat: Text.PlainText
    font.family: Style.font.family
    font.pixelSize: Style.font.caption
    elide: Text.ElideLeft
  }

  // Small rounded verdict tag ("PAUSED", "≤1.2G", "ECO").
  component Pill: Rectangle {
    id: pill
    property string label: ""
    property color tint: Color.accent
    readonly property int padX: 6
    implicitWidth: Math.ceil(pillText.implicitWidth) + padX * 2
    implicitHeight: Math.max(16, Math.round(pillText.font.pixelSize * 1.65))
    radius: height / 2
    baselineOffset: pillText.y + pillText.baselineOffset
    color: Qt.rgba(tint.r, tint.g, tint.b, 0.18)
    Text {
      id: pillText
      textFormat: Text.PlainText
      x: pill.padX
      width: Math.max(0, pill.width - pill.padX * 2)
      y: typo.capY(pill.height, pillText)
      elide: Text.ElideRight
      horizontalAlignment: Text.AlignHCenter
      text: pill.label
      color: pill.tint
      font.family: Style.font.family
      font.pixelSize: Style.font.caption - 1
      font.bold: true
    }
  }
  component Chip: Rectangle {
    id: chip
    property string label: ""
    property bool active: false
    property bool focused: false
    signal clicked()
    readonly property int padX: 9
    implicitWidth: Math.ceil(chipText.implicitWidth) + padX * 2
    implicitHeight: Math.max(22, Math.round(chipText.font.pixelSize * 2.0))
    radius: height / 2
    baselineOffset: chipText.y + chipText.baselineOffset
    color: active ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, focused ? 0.28 : 0.18)
                  : (chipMa.containsMouse || focused) ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.12)
                                                      : "transparent"
    border.color: (active || focused) ? Color.accent : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.25)
    border.width: focused ? 2 : 1
    Text {
      id: chipText
      textFormat: Text.PlainText
      x: chip.padX
      width: Math.max(0, chip.width - chip.padX * 2)
      y: typo.capY(chip.height, chipText)
      horizontalAlignment: Text.AlignHCenter
      text: chip.label
      color: chip.active ? Color.accent : Color.popups.text
      font.family: Style.font.family
      font.pixelSize: Style.font.caption
    }
    MouseArea {
      id: chipMa
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: chip.clicked()
    }
  }
  // Smooth animated boolean switch (cloned locally so older shells without
  // qs.Ui.ToggleSwitch never fail to load). Sharp-theme safe.
  component PrefSwitch: Rectangle {
    id: psw
    property bool checked: false
    signal toggled()
    implicitWidth: 30
    implicitHeight: 16
    radius: Style.cornerRadius > 0 ? height / 2 : 0
    color: checked ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.18)
                   : root.dimText(pswMa.containsMouse ? 0.14 : 0.08)
    border.color: checked ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.75)
                          : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.25)
    border.width: 1
    Rectangle {
      width: 10
      height: 10
      y: 3
      x: psw.checked ? psw.width - width - 3 : 3
      radius: Style.cornerRadius > 0 ? height / 2 : 0
      color: psw.checked ? Color.accent : root.dimText(0.55)
      Behavior on x {
        NumberAnimation { duration: Style.duration(120); easing.type: Easing.OutCubic }
      }
    }
    MouseArea {
      id: pswMa
      anchors.fill: parent
      anchors.margins: -3
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: psw.toggled()
    }
  }

  // Segmented enum selector / sub-tab bar with a zero-shader soft-glow sliding
  // active pill and fixed-slot geometry (zero deformation on tab switches).
  // Constant implicitWidth when fill=true prevents QML layout binding loops.
  component Seg: Rectangle {
    id: seg
    property var options: []
    property string current: ""
    property bool fill: false
    property bool tabBar: false
    signal picked(string key)
    readonly property int itemH: tabBar ? 24 : 20
    readonly property int optCount: Math.max(1, options ? options.length : 1)
    readonly property int fillSlotW: Math.max(24, Math.floor((width - 4 - (optCount - 1) * 2) / optCount))
    readonly property int activeIndex: {
      if (!options) return -1
      for (var i = 0; i < options.length; i++) {
        if (options[i] && options[i].key === current) return i
      }
      return -1
    }
    readonly property Item activeItem: (!fill && activeIndex >= 0 && activeIndex < segRep.count)
                                       ? segRep.itemAt(activeIndex) : null
    readonly property real indX: fill
                                 ? (2 + Math.max(0, activeIndex) * (fillSlotW + 2))
                                 : (activeItem ? (2 + activeItem.x) : 2)
    readonly property real indW: fill
                                 ? fillSlotW
                                 : (activeItem ? activeItem.width : 0)
    implicitWidth: fill ? 120 : (segRow.implicitWidth + 4)
    implicitHeight: itemH + 4
    radius: Math.max(0, Style.cornerRadius - 2)
    color: root.dimText(0.05)
    border.color: root.dimText(0.13)
    border.width: 1

    // Soft-glow sliding indicator (pure Rectangles + Gradient; 0 shaders/FBOs).
    Rectangle {
      id: segGlow
      visible: seg.activeIndex >= 0 && seg.indW > 0
      x: seg.indX
      y: 2
      width: seg.indW
      height: seg.itemH
      radius: Math.max(0, Style.cornerRadius - 3)
      border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.58)
      border.width: 1
      gradient: Gradient {
        GradientStop { position: 0.0; color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.22) }
        GradientStop { position: 1.0; color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.10) }
      }
      Behavior on x {
        enabled: root.smoothGraphs && seg.visible
        NumberAnimation { duration: Style.duration(200); easing.type: Easing.OutCubic }
      }
      Behavior on width {
        enabled: root.smoothGraphs && seg.visible && !seg.fill
        NumberAnimation { duration: Style.duration(180); easing.type: Easing.OutCubic }
      }
      // Subtle ambient outer halo
      Rectangle {
        z: -1
        anchors.fill: parent
        anchors.margins: -2
        radius: parent.radius > 0 ? parent.radius + 2 : 0
        color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.10)
      }
      // Soft 1px bottom glow sheen
      Rectangle {
        anchors.horizontalCenter: parent.horizontalCenter
        anchors.bottom: parent.bottom
        anchors.bottomMargin: 1
        width: Math.max(8, parent.width - 12)
        height: 1
        radius: 0.5
        color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.68)
      }
    }

    Row {
      id: segRow
      x: 2
      y: 2
      spacing: 2
      Repeater {
        id: segRep
        model: seg.options
        delegate: Rectangle {
          id: segItem
          required property var modelData
          readonly property bool active: modelData.key === seg.current
          TextMetrics {
            id: tmSeg
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true
            text: segItem.modelData.label
          }
          width: seg.fill ? seg.fillSlotW : (Math.ceil(tmSeg.advanceWidth) + 18)
          height: seg.itemH
          radius: Math.max(0, Style.cornerRadius - 3)
          color: (!active && segMa.containsMouse) ? root.dimText(0.08) : "transparent"
          border.color: "transparent"
          border.width: 0
          Text {
            id: segLbl
            textFormat: Text.PlainText
            x: seg.fill ? 4 : 9
            width: Math.max(0, parent.width - (seg.fill ? 8 : 18))
            y: typo.capY(parent.height, segLbl)
            horizontalAlignment: Text.AlignHCenter
            elide: Text.ElideRight
            text: segItem.modelData.label
            color: segItem.active ? Color.accent : root.dimText(segMa.containsMouse ? 0.95 : 0.72)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: segItem.active
            Behavior on color {
              enabled: root.smoothGraphs && seg.visible
              ColorAnimation { duration: Style.duration(150); easing.type: Easing.OutCubic }
            }
          }
          MouseArea {
            id: segMa
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: if (!segItem.active) seg.picked(segItem.modelData.key)
          }
        }
      }
    }
  }

  // Value-left numeric stepper (`value [−][+]`) so buttons stay stationary when
  // the label width changes (e.g. `50%` ↔ `Desactivado`).
  component Stepper: Row {
    id: stp
    property string valueText: ""
    property bool canDec: true
    property bool canInc: true
    signal decremented()
    signal incremented()
    spacing: Style.space(6)
    Text {
      textFormat: Text.PlainText
      anchors.verticalCenter: parent.verticalCenter
      text: stp.valueText
      color: Color.accent
      font.family: Style.font.family
      font.pixelSize: Style.font.caption
      font.bold: true
    }
    Rectangle {
      implicitWidth: 48
      implicitHeight: 24
      radius: Math.max(0, Style.cornerRadius - 2)
      color: root.dimText(0.05)
      border.color: root.dimText(0.13)
      border.width: 1
      Row {
        x: 2
        y: 2
        spacing: 0
        Rectangle {
          width: 22
          height: 20
          radius: Math.max(0, Style.cornerRadius - 3)
          color: (stp.canDec && decMa.containsMouse) ? root.dimText(0.10) : "transparent"
          Text {
            id: decLbl
            textFormat: Text.PlainText
            x: 0
            width: parent.width
            y: typo.capY(parent.height, decLbl)
            horizontalAlignment: Text.AlignHCenter
            text: "−"
            color: Color.popups.text
            opacity: stp.canDec ? 0.9 : 0.35
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true
          }
          MouseArea {
            id: decMa
            anchors.fill: parent
            enabled: stp.canDec
            hoverEnabled: true
            cursorShape: stp.canDec ? Qt.PointingHandCursor : Qt.ArrowCursor
            onClicked: stp.decremented()
          }
        }
        Rectangle {
          width: 22
          height: 20
          radius: Math.max(0, Style.cornerRadius - 3)
          color: (stp.canInc && incMa.containsMouse) ? root.dimText(0.10) : "transparent"
          Text {
            id: incLbl
            textFormat: Text.PlainText
            x: 0
            width: parent.width
            y: typo.capY(parent.height, incLbl)
            horizontalAlignment: Text.AlignHCenter
            text: "+"
            color: Color.popups.text
            opacity: stp.canInc ? 0.9 : 0.35
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true
          }
          MouseArea {
            id: incMa
            anchors.fill: parent
            enabled: stp.canInc
            hoverEnabled: true
            cursorShape: stp.canInc ? Qt.PointingHandCursor : Qt.ArrowCursor
            onClicked: stp.incremented()
          }
        }
      }
    }
  }

  // Unified setting row (title + optional description + right-aligned control slot).
  component PrefRow: RowLayout {
    id: prow
    property string title: ""
    property string desc: ""
    property color descColor: root.dimText(0.60)
    property bool boldTitle: false
    default property alias trailing: trailRow.data
    width: parent ? parent.width : 0
    implicitHeight: Math.max(24, Math.max(prowText.implicitHeight, trailRow.implicitHeight))
    spacing: Style.space(8)
    ColumnLayout {
      id: prowText
      Layout.fillWidth: true
      Layout.alignment: Qt.AlignVCenter
      spacing: 1
      Text {
        textFormat: Text.PlainText
        Layout.fillWidth: true
        text: prow.title
        color: Color.popups.text
        font.family: Style.font.family
        font.pixelSize: Style.font.caption
        font.bold: prow.boldTitle
        wrapMode: Text.WordWrap
      }
      Text {
        textFormat: Text.PlainText
        visible: prow.desc !== ""
        Layout.fillWidth: true
        text: prow.desc
        color: prow.descColor
        font.family: Style.font.family
        font.pixelSize: Style.font.caption - 1
        wrapMode: Text.WordWrap
      }
    }
    Row {
      id: trailRow
      Layout.alignment: Qt.AlignVCenter
      spacing: Style.space(6)
    }
  }

  // Subtle grouped settings card reusing the Performance Lab surface language.
  component PrefCard: Rectangle {
    id: pcard
    property string title: ""
    property string hint: ""
    property bool accentTitle: false
    default property alias content: pcardCol.data
    width: parent ? parent.width : 0
    implicitHeight: pcardWrap.implicitHeight + Style.space(16)
    radius: Math.max(0, Style.cornerRadius - 2)
    color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.04)
    border.color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.14)
    border.width: 1
    Column {
      id: pcardWrap
      width: parent.width - Style.space(16)
      anchors.centerIn: parent
      spacing: Style.space(6)
      RowLayout {
        visible: pcard.title !== "" || pcard.hint !== ""
        width: parent.width
        spacing: Style.space(6)
        Text {
          textFormat: Text.PlainText
          Layout.fillWidth: true
          text: pcard.title
          color: pcard.accentTitle ? Color.accent : Qt.darker(Color.popups.text, 1.4)
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
          font.bold: true
        }
        Text {
          textFormat: Text.PlainText
          visible: pcard.hint !== ""
          text: pcard.hint
          color: root.dimText(0.55)
          font.family: Style.font.family
          font.pixelSize: Style.font.caption - 1
        }
      }
      Column {
        id: pcardCol
        width: parent.width
        spacing: Style.space(6)
      }
    }
  }

  // Two-line setting row (title + subtle description) with a PrefSwitch toggle.
  component ToggleRow: PrefRow {
    id: trRow
    property bool checked: false
    signal toggled()
    boldTitle: true
    PrefSwitch {
      checked: trRow.checked
      onToggled: trRow.toggled()
    }
  }
  // Clickable column title: right-aligned headers pin the label flush to the
  // right edge (directly over the digits in ValueCell) with the sort arrow
  // hanging on the left so labels never shift when sort order changes.
  component ColHead: Item {
    id: ch
    property string key: ""
    property int cellWidth: 56
    property bool alignEnd: true
    Layout.preferredWidth: cellWidth
    Layout.minimumWidth: cellWidth
    implicitHeight: chLabel.implicitHeight
    Text {
      id: chLabel
      textFormat: Text.PlainText
      anchors.verticalCenter: parent.verticalCenter
      anchors.right: ch.alignEnd ? parent.right : undefined
      anchors.left: ch.alignEnd ? undefined : parent.left
      text: root.tr("col_" + ch.key)
      color: root.sortBy === ch.key ? Color.accent : root.dimText(0.58)
      font.family: Style.font.family
      font.pixelSize: Style.font.caption - 1
      font.bold: true
    }
    Text {
      textFormat: Text.PlainText
      visible: root.sortBy === ch.key
      anchors.verticalCenter: chLabel.verticalCenter
      anchors.right: ch.alignEnd ? chLabel.left : undefined
      anchors.rightMargin: ch.alignEnd ? 3 : 0
      anchors.left: ch.alignEnd ? undefined : chLabel.right
      anchors.leftMargin: ch.alignEnd ? 0 : 3
      text: root.sortFlipped !== (ch.key === "name") ? "▴" : "▾"
      color: Color.accent
      font.family: Style.font.family
      font.pixelSize: Style.font.caption - 1
      font.bold: true
    }
    MouseArea {
      anchors.fill: parent
      cursorShape: Qt.PointingHandCursor
      onClicked: root.setSort(ch.key)
    }
  }

  // Smooth GPU-style Monotone Cubic Hermite sparkline for process rows.
  // The curve is painted once per sample into a canvas padded on the left
  // and only translated by the shared `root.sparkSlideT` glide, so gliding
  // costs a GPU composite, not a repaint per row per frame.
  component RowSparkline: Item {
    id: rs
    width: 54
    height: 16
    Layout.preferredWidth: 54
    Layout.preferredHeight: 16
    visible: !!root && root.pref("sparklines", false)
    Layout.alignment: Qt.AlignVCenter
    property var sd: []
    property bool muted: false
    property bool _flatZero: true
    readonly property real xr: width - 3.0
    readonly property real xstep: xr / 23
    readonly property real padX: Math.ceil(xstep * 3) + 2
    // {ys, m, last, peak} of the last paint, for the tip dot.
    property var _tip: null
    function requestPaint() { rsCanvas.requestPaint() }
    signal clicked()
    signal popOutClicked()

    HoverHandler { id: rsHover }

    Rectangle {
      anchors.fill: parent
      anchors.margins: -2
      radius: 4
      color: rsHover.hovered
             ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.14)
             : "transparent"
      border.color: rsHover.hovered
                    ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.50)
                    : "transparent"
      border.width: 1
    }
    MouseArea {
      id: rsMa
      anchors.fill: parent
      anchors.margins: -2
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: function(me) {
        me.accepted = true
        rs.clicked()
      }
    }
    // Pop-out ("sacar") button shown over the right edge of the sparkline on hover
    Rectangle {
      visible: rsHover.hovered || rsPopMa.containsMouse
      z: 2
      anchors.right: parent.right
      anchors.verticalCenter: parent.verticalCenter
      anchors.rightMargin: -2
      width: 18
      height: 18
      radius: 4
      color: rsPopMa.containsMouse
             ? Color.accent
             : Qt.rgba(Color.popups.background.r, Color.popups.background.g, Color.popups.background.b, 0.92)
      border.color: Color.accent
      border.width: 1
      Text {
        textFormat: Text.PlainText
        anchors.centerIn: parent
        text: "\uDB80\uDFCC"
        color: rsPopMa.containsMouse ? Color.popups.background : Color.accent
        font.family: root.iconFont
        font.pixelSize: 11
      }
      MouseArea {
        id: rsPopMa
        anchors.fill: parent
        hoverEnabled: true
        cursorShape: Qt.PointingHandCursor
        onClicked: function(me) {
          me.accepted = true
          rs.popOutClicked()
        }
      }
    }

    onSdChanged: {
      var flat = !!(sd && sd.length >= 24)
      if (flat) {
        for (var i = 0; i < sd.length; i++) {
          if (sd[i] > 0.005) { flat = false; break }
        }
      }
      _flatZero = flat
      if (visible) requestPaint()
    }
    onMutedChanged: if (visible) requestPaint()
    onVisibleChanged: if (visible) requestPaint()

    // Subtle 0% baseline
    Rectangle {
      x: 0
      y: Math.round(rs.height - 2.0)
      width: rs.width
      height: 1
      color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, rs.muted ? 0.08 : 0.14)
    }

    Item {
      width: Math.max(0, rs.xr + 0.5)
      height: rs.height
      clip: true
      Canvas {
        id: rsCanvas
        x: -rs.padX + (1.0 - root.sparkSlideT) * rs.xstep * root.sparkShiftSteps
        width: rs.width + rs.padX
        height: rs.height
        onPaint: {
          var ctx = getContext("2d")
          ctx.reset()
          var h = height
          if (rs.width <= 6 || h <= 6) { rs._tip = null; return }
          var y0 = 2.0, y1 = h - 2.0
          var xr = rs.padX + rs.xr

          var arr = rs.sd
          var n = arr ? arr.length : 0
          if (n < 2) { rs._tip = null; return }

          var xstep = rs.xstep
          var xAt = function(i) { return xr - (n - 1 - i) * xstep }

          var ys = new Array(n)
          var peak = 0
          for (var i = 0; i < n; i++) {
            var v = Math.max(0, Math.min(1, arr[i] || 0))
            if (v > peak) peak = v
            ys[i] = y1 - v * (y1 - y0)
          }
          var col = root.sparkColor(Math.max(arr[n - 1] || 0, peak * 0.85), rs.muted)

          // Fritsch-Carlson monotone cubic Hermite tangents (no overshoot)
          var m = new Array(n)
          var d = new Array(n - 1)
          for (var j = 0; j < n - 1; j++) d[j] = ys[j + 1] - ys[j]
          m[0] = d[0]
          m[n - 1] = d[n - 2]
          for (var k = 1; k < n - 1; k++) {
            if (d[k - 1] * d[k] <= 0) m[k] = 0
            else m[k] = (2 * d[k - 1] * d[k]) / (d[k - 1] + d[k])
          }
          for (var p = 0; p < n - 1; p++) {
            if (Math.abs(d[p]) < 1e-6) {
              m[p] = 0; m[p + 1] = 0
            } else {
              var a = m[p] / d[p], b = m[p + 1] / d[p], s = a * a + b * b
              if (s > 9) {
                var tau = 3 / Math.sqrt(s)
                m[p] = tau * a * d[p]
                m[p + 1] = tau * b * d[p]
              }
            }
          }

          var trace = function() {
            ctx.moveTo(xAt(0), ys[0])
            for (var q = 0; q < n - 1; q++) {
              var x0 = xAt(q), x1 = xAt(q + 1), dx3 = (x1 - x0) / 3
              ctx.bezierCurveTo(x0 + dx3, ys[q] + m[q] / 3, x1 - dx3, ys[q + 1] - m[q + 1] / 3, x1, ys[q + 1])
            }
          }

          var ac = Color.accent, wn = Color.warning, cr = Color.urgent
          var strokeAlpha = peak > 0.005 ? (rs.muted ? 0.55 : 0.94) : (rs.muted ? 0.25 : 0.38)
          var areaTop = rs.muted ? 0.18 : 0.34

          if (peak > 0.005) {
            var grad = ctx.createLinearGradient(0, y0, 0, y1)
            grad.addColorStop(0.00, Qt.rgba(cr.r, cr.g, cr.b, areaTop))
            grad.addColorStop(0.18, Qt.rgba(cr.r, cr.g, cr.b, areaTop * 0.85))
            grad.addColorStop(0.32, Qt.rgba(wn.r, wn.g, wn.b, areaTop * 0.78))
            grad.addColorStop(0.48, Qt.rgba(ac.r, ac.g, ac.b, areaTop * 0.65))
            grad.addColorStop(1.00, Qt.rgba(ac.r, ac.g, ac.b, 0.01))
            ctx.beginPath()
            trace()
            ctx.lineTo(xAt(n - 1), y1)
            ctx.lineTo(xAt(0), y1)
            ctx.closePath()
            ctx.fillStyle = grad
            ctx.fill()
          }

          var sGrad = ctx.createLinearGradient(0, y0, 0, y1)
          sGrad.addColorStop(0.00, Qt.rgba(cr.r, cr.g, cr.b, strokeAlpha))
          sGrad.addColorStop(0.16, Qt.rgba(cr.r, cr.g, cr.b, strokeAlpha))
          sGrad.addColorStop(0.24, Qt.rgba(wn.r, wn.g, wn.b, strokeAlpha))
          sGrad.addColorStop(0.38, Qt.rgba(wn.r, wn.g, wn.b, strokeAlpha))
          sGrad.addColorStop(0.46, Qt.rgba(ac.r, ac.g, ac.b, strokeAlpha))
          sGrad.addColorStop(1.00, Qt.rgba(ac.r, ac.g, ac.b, strokeAlpha))
          ctx.strokeStyle = sGrad
          ctx.lineWidth = peak > 0.005 ? 1.5 : 1.0
          ctx.lineJoin = "round"
          ctx.beginPath()
          trace()
          ctx.stroke()
          rs._tip = { ys: ys, m: m, last: arr[n - 1] || 0, peak: peak }
        }
      }
    }

    // Live glowing tip dot pinned at x = xr, riding the Hermite curve.
    Item {
      id: rsTip
      readonly property var t: rs._tip
      readonly property real lastV: t ? t.last : 0
      readonly property bool live: !!t && t.peak > 0.005
      readonly property color tipC: lastV >= 0.82 ? Color.urgent : (lastV >= 0.58 ? Color.warning : Color.accent)
      visible: !!t
      x: rs.xr
      y: {
        if (!t || !t.ys || t.ys.length < 2) return 0
        var ys = t.ys, m = t.m, n = ys.length
        var tipIdx = Math.max(0, Math.min(n - 1, (n - 1) - (1.0 - root.sparkSlideT) * root.sparkShiftSteps))
        var seg = Math.min(n - 2, Math.floor(tipIdx))
        var u = tipIdx - seg, mt = 1 - u
        var yA = ys[seg], yB = ys[seg + 1]
        var c1 = yA + m[seg] / 3, c2 = yB - m[seg + 1] / 3
        return mt * mt * mt * yA + 3 * mt * mt * u * c1 + 3 * mt * u * u * c2 + u * u * u * yB
      }
      Rectangle {
        visible: rsTip.live
        width: 6.4; height: 6.4; radius: 3.2; x: -3.2; y: -3.2
        color: Qt.rgba(rsTip.tipC.r, rsTip.tipC.g, rsTip.tipC.b, rs.muted ? 0.14 : 0.24)
      }
      Rectangle {
        width: 3; height: 3; radius: 1.5; x: -1.5; y: -1.5
        color: Qt.rgba(rsTip.tipC.r, rsTip.tipC.g, rsTip.tipC.b, rsTip.live ? (rs.muted ? 0.65 : 1.0) : 0.45)
      }
    }
  }

  // --- prefs (persisted via helper) ----------------------------------------
  function pref(k, dflt) {
    return root.prefs[k] !== undefined ? root.prefs[k] : dflt
  }
  function setPref(k, v) {
    var p = root.prefs
    p[k] = v
    root.prefs = Object.assign({}, p)  // reassign to trigger bindings
    root._lastPrefsJson = ""
    var s = (typeof v === "string") ? v : (typeof v === "number") ? String(v) : (v ? "1" : "0")
    Quickshell.execDetached([root.binPath, "pref", k, s])
  }

  // Fast poll fallback: ONLY runs on the single owner instance AND only when
  // the zero-fork NDJSON stream from `watch --lifeline --stream` is not active
  // (e.g. startup before Rust settles, Light/Python engine, or watchdog disabled).
  property bool streamAlive: false
  property string _lastPrefsJson: ""
  property string _lastGovEventsJson: ""
  property string _lastMonitorsJson: ""
  Timer {
    interval: (root.popupOpen || root.frozenCount > 0 || root.monitorsOpen) ? 2000 : 3000
    repeat: true
    running: root.veilOwner && !root.streamAlive
    onTriggered: root.refresh()
  }

  // History poll fallback: owner-only, disabled while NDJSON stream is active.
  Timer {
    interval: root.monitorsOpen ? 1500 : 2000
    repeat: true
    running: root.veilOwner && !root.streamAlive && (root.popupOpen || root.barMode === "graph" || root.monitorsOpen)
    onTriggered: root.refreshHistory()
  }

  // --- GPUs tab state & zero-fork stream (with fallback timer when stream is off) ---
  property string activeTab: "processes"   // "processes" | "gpus" | "fps"
  property var gpusData: []
  property var gpuProcsData: []
  property var gpuHistory: ({})
  property string selectedGpuId: ""
  property bool gpuLoading: false
  property int gpuSampleSeq: 0
  property bool gpuStreamAlive: false
  property bool fpsStreamAlive: false
  property real gpuStreamIntervalSec: 1.0

  function applyGpusObj(d) {
    if (!d || typeof d !== "object") return
    root.gpuLoading = false
    var gs = Array.isArray(d.gpus) ? d.gpus : []
    var ps = Array.isArray(d.procs) ? d.procs : []
    root.gpusData = gs
    root.gpuProcsData = ps
    if (gs.length > 0) {
      var found = false
      for (var i = 0; i < gs.length; i++) {
        if (gs[i].id === root.selectedGpuId) { found = true; break }
      }
      if (!found) root.selectedGpuId = gs[0].id
      var histCopy = Object.assign({}, root.gpuHistory)
      for (var j = 0; j < gs.length; j++) {
        var g = gs[j]
        // Do not push fake zero samples into history when a hybrid dGPU is suspended in D3cold.
        if (g.power_state === "suspended") continue
        var prev = histCopy[g.id] || {}
        var mp = (g.mem_total_mb > 0) ? Math.min(100, (g.mem_used_mb || 0) * 100 / g.mem_total_mb) : 0
        histCopy[g.id] = {
          util: root.gpuHistPush(prev.util, g.util_pct),
          mem: root.gpuHistPush(prev.mem, mp),
          power: root.gpuHistPush(prev.power, g.power_w),
          temp: root.gpuHistPush(prev.temp, g.temp_c),
          fan: root.gpuHistPush(prev.fan, g.fan_pct),
          jobs: root.gpuHistPush(prev.jobs, g.jobs_per_s),
          clock: root.gpuHistPush(prev.clock, g.clock_mhz)
        }
      }
      root.gpuHistory = histCopy
      Shared.saveGpuHistory(histCopy, root.selectedGpuId)
      root.gpuSampleSeq = root.gpuSampleSeq + 1
    }
  }

  Timer {
    id: gpuTimer
    interval: root.smoothGraphs ? 1000 : 2000
    repeat: true
    running: root.veilOwner && root.popupOpen && !root.prefsOpen && root.activeTab === "gpus" && !root.gpuStreamAlive
    onTriggered: root.refreshGpus()
  }

  Process {
    id: gpuProc
    command: root.capped(root.capJson, 6, [root.binPath, "gpus"])
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.gpuLoading = false
        if (root.gpuStreamAlive) return
        try {
          root.applyGpusObj(JSON.parse(root.clip(text, root.capJson) || "{}"))
        } catch (e) {}
      }
    }
    onExited: root.gpuLoading = false
  }

  // Ring buffer behind the GPU graphs and KPI sparklines (+1 extra sample so
  // the oldest point scrolls cleanly off the left edge during conveyor glide).
  readonly property int gpuHistSlots: 60
  function gpuHistPush(arr, v) {
    var out = arr ? arr.slice() : []
    out.push(v || 0)
    if (out.length > root.gpuHistSlots + 1) out.shift()
    return out
  }
  // Busiest GPU of the last poll (live badge on the GPUs tab).
  readonly property real gpuPeakPct: {
    var m = 0
    for (var i = 0; i < root.gpusData.length; i++) m = Math.max(m, root.gpusData[i].util_pct || 0)
    return m
  }
  // Step the selected GPU with the arrow keys (2+ GPUs).
  function cycleGpu(step) {
    var n = root.gpusData.length
    if (n < 2) return
    var idx = 0
    for (var i = 0; i < n; i++) if (root.gpusData[i].id === root.selectedGpuId) { idx = i; break }
    root.selectedGpuId = root.gpusData[(idx + step + n) % n].id
  }

  function refreshGpus() {
    if (!root.veilOwner || !root.engineReady) return
    if (root.gpuStreamAlive) {
      root.sendWatchHint(root.smoothGraphs ? "g1" : "g2")
      return
    }
    if (gpuProc.running) return
    if (root.gpusData.length === 0) root.gpuLoading = true
    gpuProc.running = true
  }

  onActiveTabChanged: {
    root.syncWatchHints()
    if (root.veilOwner && root.popupOpen && !root.prefsOpen && root.activeTab === "gpus" && !root.gpuStreamAlive) {
      if (root.gpusData.length === 0) root.gpuLoading = true
      if (!root.streamAlive) root.refreshGpus()
    }
  }

  // Delayed refresh after an action so cgroup/compositor state settles.
  Timer {
    id: settleTimer
    interval: 700
    repeat: false
    onTriggered: root.refresh()
  }

  Process {
    id: scanProc
    // Card closed: `--brief` skips the background/system scans nobody sees
    // (the veils and the badge only need the windowed apps).
    command: root.capped(root.capJson, 10, [root.binPath, "state"].concat(root.popupOpen ? [] : ["--brief"]))
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.parseState(root.clip(text, root.capJson))
        root.settleEngine()
        if (root.rescanWanted) {
          root.rescanWanted = false
          Qt.callLater(root.refresh)
        }
      }
    }
  }

  // Shared smooth glide clock for all per-row CPU sparklines (0 cost when hidden or non-owner).
  readonly property bool sparkGlideActive: root.veilOwner && root.popupOpen && !root.prefsOpen
      && root.activeTab === "processes" && root.smoothGraphs && root.pref("sparklines", false)
  property real sparkSlideT: 1.0
  property int sparkPaintTick: 0
  property int sparkShiftSteps: 1
  property double _sparkLastTs: 0
  property double _sparkLastPaintMs: 0

  // Glide stepped by a ~10 fps Timer instead of a vsync-driven animation:
  // the curve moves about one sample width per second, so higher rates
  // only re-rasterize the Canvas (software, at the output scale) for no
  // visible gain. On a 120 Hz HiDPI panel the animation cost ~90% CPU.
  Timer {
    id: sparkSlideAnim
    interval: 100
    repeat: true
    property double t0: 0
    function begin() { t0 = Date.now(); restart() }
    onTriggered: {
      let f = Math.min(1, (Date.now() - t0) / Math.max(250, 2000))
      root.sparkSlideT = f
      if (f >= 1) stop()
    }
  }
  onSparkGlideActiveChanged: {
    if (!root.sparkGlideActive) {
      sparkSlideAnim.stop()
      root.sparkSlideT = 1.0
      root.sparkShiftSteps = 1
      root.sparkPaintTick += 1
    }
  }
  onSparkSlideTChanged: {
    if (!root.sparkGlideActive) return
    var now = Date.now()
    if (root.sparkSlideT <= 0.001 || root.sparkSlideT >= 0.999 || (now - root._sparkLastPaintMs) >= 60) {
      root._sparkLastPaintMs = now
      root.sparkPaintTick += 1
    }
  }

  Process {
    id: histProc
    command: root.capped(root.capJson, 10, [root.binPath, "history"])
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        try {
          var nextHist = JSON.parse(root.clip(text, root.capJson) || "{}")
          Shared.publishHistory(nextHist)
        } catch (e) {}
      }
    }
  }

  function applyHistObj(nextHist) {
    if (!nextHist || typeof nextHist !== "object") return
    var ts = nextHist.ts ? nextHist.ts : null
    var delta = 0
    if (ts && ts.length > 0) {
      var prevTs = root._sparkLastTs
      var newest = ts[ts.length - 1]
      if (prevTs > 0 && newest > prevTs) {
        for (var i = ts.length - 1; i >= 0 && ts[i] > prevTs; i--) delta++
      }
      root._sparkLastTs = newest
    }
    root.hist = nextHist
    if (root.sparkGlideActive && delta > 0) {
      root.sparkShiftSteps = Math.min(3, delta)
      root.sparkSlideT = 0.0
      root._sparkLastPaintMs = 0
      sparkSlideAnim.begin()
    }
  }

  Process {
    id: procsProc
    command: root.capped(root.capJson, 10, [root.binPath, "procs", "0"])
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        // Only touch the model when the data actually changed: assigning a
        // fresh array on every fetch rebuilds every expanded row, which
        // redraws the list and resets the scroll position.
        var pid = root.pendingProcsPid
        var raw = (root.clip(text, root.capJson) || "[]").trim()
        if (raw !== (root.procsRaw[pid] || "")) {
          var pr = root.procsRaw
          pr[pid] = raw
          root.procsRaw = pr
          var pd = root.procsData
          try {
            pd[pid] = JSON.parse(raw)
          } catch (e) {
            pd[pid] = []
          }
          root.procsData = Object.assign({}, pd)
        }
        if (root.procsQueue.length > 0) {
          var next = root.procsQueue.shift()
          root.runProcs(next)
        }
      }
    }
  }

  function runProcs(pid) {
    root.pendingProcsPid = pid
    procsProc.command = root.capped(root.capJson, 10, [root.binPath, "procs", root.tok(root.appByPid(pid))])
    procsProc.running = true
  }
  function appByPid(pid) {
    for (var i = 0; i < root.allApps.length; i++) if (root.allApps[i].pid === pid) return root.allApps[i]
    return { "pid": pid }
  }

  function fetchProcs(pid) {
    if (procsProc.running) {
      if (root.procsQueue.indexOf(pid) < 0) root.procsQueue.push(pid)
      return
    }
    root.runProcs(pid)
  }

  function toggleExpand(pid) {
    var e = root.expandedProcs
    e[pid] = !e[pid]
    root.expandedProcs = Object.assign({}, e)
    if (e[pid]) root.fetchProcs(pid)
  }

  function subRows(pid) {
    if (!root.expandedProcs[pid]) return []
    return root.procsData[pid] || []
  }

  // Latest CPU% of an app from the daemon history (top-style, can exceed
  // 100% on multicore). "" when the daemon has no series for it yet.
  function cpuFor(unit, pid) {
    var key = (unit && unit.length > 0) ? unit : ("pid" + pid)
    var h = root.hist
    if (!h || !h.apps || !h.apps[key] || !h.apps[key].cpu || h.apps[key].cpu.length === 0) return ""
    return Math.round(h.apps[key].cpu[h.apps[key].cpu.length - 1]) + "%"
  }

  // Numeric CPU for sorting (0 when no series yet).
  function cpuVal(unit, pid) {
    var key = (unit && unit.length > 0) ? unit : ("pid" + pid)
    var h = root.hist
    if (!h || !h.apps || !h.apps[key] || !h.apps[key].cpu || h.apps[key].cpu.length === 0) return 0
    return h.apps[key].cpu[h.apps[key].cpu.length - 1]
  }

  // List sort order: "ram" (default) / "cpu" / "name". Clicking the active
  // column header again flips the direction (session only).
  property string sortBy: {
    var s = root.prefs["sortBy"]
    return (s === "cpu" || s === "name") ? s : "ram"
  }
  property bool sortFlipped: false
  function cycleSort() {
    setSort(sortBy === "ram" ? "cpu" : (sortBy === "cpu" ? "name" : "ram"))
  }
  function setSort(by) {
    if (by === root.sortBy) {
      root.sortFlipped = !root.sortFlipped
    } else {
      root.sortFlipped = false
      setPref("sortBy", by)
    }
    root.applyView()
  }
  function sortRows(arr) {
    var sb = root.sortBy, flip = root.sortFlipped ? -1 : 1
    return arr.slice().sort(function(a, b) {
      var d = sb === "name" ? a.name.localeCompare(b.name)
            : sb === "cpu" ? cpuVal(b.hkey || b.unit, b.pid) - cpuVal(a.hkey || a.unit, a.pid)
            : (b.rss_mb + (b.gpu_mb || 0) + (b.swap_mb || 0)) - (a.rss_mb + (a.gpu_mb || 0) + (a.swap_mb || 0))
      return d * flip
    })
  }

  // Search box + quick filters ("all" | "paused" | "cpu" | "ram"), applied
  // to every list on the client side.
  readonly property int cpuColW: 48
  readonly property int ramColW: 66
  property string filterText: ""
  property string quickFilter: "all"
  property var searchBg: []
  property var searchSys: []
  property string _lastSearchQ: ""
  onFilterTextChanged: {
    var q = root.filterText.trim()
    if (q === "") {
      searchDebounce.stop()
      root.searchBg = []
      root.searchSys = []
      root._lastSearchQ = ""
    } else {
      searchDebounce.restart()
    }
    root.applyView()
  }
  onQuickFilterChanged: root.applyView()
  function searchTerms() {
    var parts = root.filterText.split("+")
    var out = []
    for (var i = 0; i < parts.length && out.length < 8; i++) {
      var t = parts[i].trim().toLowerCase()
      if (t !== "") out.push(t)
    }
    return out
  }
  function rowMatches(r) {
    var terms = root.searchTerms()
    if (terms.length > 0) {
      var hay = (r.name + " " + (r.title || "") + " " + (r.unit || "") + " " + (r.cmdline || "") + " " + r.pid).toLowerCase()
      var hit = false
      for (var i = 0; i < terms.length; i++) {
        if (hay.indexOf(terms[i]) >= 0) { hit = true; break }
      }
      if (!hit) return false
    }
    if (root.quickFilter === "paused") return !!r.frozen
    if (root.quickFilter === "cpu") return cpuVal(r.hkey || r.unit, r.pid) >= 5
    if (root.quickFilter === "ram") return ((r.rss_mb || 0) + (r.gpu_mb || 0)) >= 500
    return true
  }
  property var allApps: []
  property var allBackground: []
  property var allSystem: []
  function fmtMemRow(row) {
    var gpu = Number(row.gpu_mb) || 0
    var kb = Number(row.rss_kb) || 0
    if (kb > 0 && gpu === 0 && kb < 10240) {
      return kb < 1024 ? (Math.round(kb) + "K") : ((kb / 1024).toFixed(1) + "M")
    }
    return root.fmtMem((row.rss_mb || 0) + gpu)
  }
  function applyView() {
    root.apps = root.sortRows(root.allApps.filter(root.rowMatches))
    root.reconcileApps(root.apps)
    var q = root.filterText.trim()
    var bgPool = root.allBackground
    var sysPool = root.allSystem
    if (q !== "") {
      var seenBg = {}
      var mergedBg = []
      for (var i = 0; i < bgPool.length; i++) {
        seenBg[bgPool[i].name] = true
        mergedBg.push(bgPool[i])
      }
      for (var j = 0; j < root.searchBg.length; j++) {
        var sb = root.searchBg[j]
        if (sb && !seenBg[sb.name]) { seenBg[sb.name] = true; mergedBg.push(sb) }
      }
      bgPool = mergedBg
      var seenSys = {}
      var mergedSys = []
      for (var k = 0; k < sysPool.length; k++) {
        seenSys[sysPool[k].name] = true
        mergedSys.push(sysPool[k])
      }
      for (var m = 0; m < root.searchSys.length; m++) {
        var ss = root.searchSys[m]
        if (ss && !seenSys[ss.name]) { seenSys[ss.name] = true; mergedSys.push(ss) }
      }
      sysPool = mergedSys
    }
    root.background = root.sortRows(bgPool.filter(root.rowMatches))
    root.system = root.quickFilter === "all" || root.quickFilter === "ram"
                  ? sysPool.filter(root.rowMatches) : []
  }

  // Deep process search (finds even tiny <30 MiB or protected processes like omarchy-ambient)
  Timer {
    id: searchDebounce
    interval: 180
    onTriggered: root.runDeepSearch()
  }
  Timer {
    id: searchRefreshTimer
    interval: 2000
    repeat: true
    running: root.popupOpen && !root.prefsOpen && root.activeTab === "processes"
             && !root.inspectorOpen && root.filterText.trim() !== ""
    onTriggered: root.runDeepSearch()
  }
  function runDeepSearch() {
    var q = root.filterText.trim()
    if (q === "" || !root.engineReady || searchProc.running) return
    root._lastSearchQ = q
    searchProc.command = root.capped(262144, 4, [root.binPath, "search", q.slice(0, 256)])
    searchProc.running = true
  }
  Process {
    id: searchProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        if (root.filterText.trim() !== root._lastSearchQ) return
        try {
          var d = JSON.parse(root.clip(text, 262144) || "{}")
          root.searchBg = Array.isArray(d.background) ? d.background : []
          root.searchSys = Array.isArray(d.system) ? d.system : []
          root.applyView()
        } catch (e) {}
      }
    }
    onExited: {
      var cur = root.filterText.trim()
      if (cur !== "" && cur !== root._lastSearchQ) Qt.callLater(root.runDeepSearch)
    }
  }

  // --- Detailed live Process Inspector (clicked sparkline / I key) ----------
  property bool inspectorOpen: false
  property var inspectTarget: null
  property var inspectDetail: null
  property var inspectHistory: []
  property var inspectMemberCpu: ({})
  property real inspectLiveCpu: 0
  property real inspectLiveReadKbs: 0
  property real inspectLiveWriteKbs: 0
  property real inspectLiveCtxtRate: 0
  property bool inspectAlive: true
  property bool inspectWaiting: false
  property bool inspectFollowByName: false
  property string inspectFollowName: ""
  property int inspectRunCount: 1
  property var _prevInspect: null
  property int _inspectLastPid: 0

  // Detached floating ProcessDetailWindow pool (keyed by string ID so adding
  // or closing one window never recreates sibling live windows).
  property var detachedKeys: []
  property var detachedSpecs: ({})
  property int _detachedSeq: 0

  function buildHistorySeed(row) {
    var hkey = row.hkey || row.unit || ("pid" + row.pid)
    var seed = []
    var ha = (root.hist && root.hist.apps) ? (root.hist.apps[hkey] || root.hist.apps["pid" + row.pid]) : null
    if (ha && Array.isArray(ha.cpu) && ha.cpu.length > 0) {
      var n = ha.cpu.length
      var startIdx = Math.max(0, n - 90)
      for (var i = startIdx; i < n; i++) {
        seed.push({
          ts: 0,
          cpu: Number(ha.cpu[i]) || 0,
          pssMb: (ha.rss && i < ha.rss.length) ? (Number(ha.rss[i]) || 0) : (Number(row.rss_mb) || 0),
          rssMb: (ha.rss && i < ha.rss.length) ? (Number(ha.rss[i]) || 0) : (Number(row.rss_mb) || 0),
          gpuMb: Number(row.gpu_mb) || 0,
          readKbs: 0,
          writeKbs: 0,
          waiting: false,
          restart: false
        })
      }
    }
    return seed
  }

  function openInspector(row) {
    if (!row || !(row.pid > 0)) return
    var hkey = row.hkey || row.unit || ("pid" + row.pid)
    root.inspectTarget = {
      pid: row.pid,
      start: row.start || 0,
      name: row.name || "",
      hkey: hkey,
      canFocus: !!(row.windows && row.windows > 0)
    }
    var seed = root.buildHistorySeed(row)
    root.inspectHistory = seed
    root.inspectDetail = null
    root.inspectMemberCpu = ({})
    root.inspectLiveCpu = seed.length > 0 ? seed[seed.length - 1].cpu : root.cpuVal(hkey, row.pid)
    root.inspectLiveReadKbs = 0
    root.inspectLiveWriteKbs = 0
    root.inspectLiveCtxtRate = 0
    root.inspectAlive = true
    root.inspectWaiting = false
    root.inspectFollowByName = false
    root.inspectFollowName = row.name ? String(row.name) : ""
    root.inspectRunCount = 1
    root._prevInspect = null
    root._inspectLastPid = row.pid
    root.inspectorOpen = true
    root.pollInspect()
  }
  function closeInspector() {
    root.inspectorOpen = false
    inspectTimer.stop()
  }
  function setInlineFollowName(on, nameQuery) {
    if (on && nameQuery.trim() !== "") {
      var changed = nameQuery.trim().toLowerCase() !== root.inspectFollowName.trim().toLowerCase()
      root.inspectFollowByName = true
      root.inspectFollowName = nameQuery.trim()
      if (changed) {
        root.inspectHistory = []
        root.inspectDetail = null
        root._prevInspect = null
        root._inspectLastPid = 0
        root.inspectRunCount = 1
        root.inspectWaiting = false
      }
      root.inspectAlive = true
      root.pollInspect()
    } else {
      root.inspectFollowByName = false
      root.inspectWaiting = false
    }
  }
  function spawnDetached(spec) {
    if (!root.veilOwner || !root.engineReady) return
    // Cap simultaneous detached windows at 6 to stay lean
    var keys = root.detachedKeys.slice()
    var specs = Object.assign({}, root.detachedSpecs)
    while (keys.length >= 6) {
      var old = keys.shift()
      delete specs[old]
    }
    var key = "det-" + (++root._detachedSeq)
    specs[key] = spec
    keys.push(key)
    root.detachedSpecs = specs
    root.detachedKeys = keys
  }
  function popOutRow(row) {
    if (!row || !(row.pid > 0)) return
    var hkey = row.hkey || row.unit || ("pid" + row.pid)
    root.spawnDetached({
      target: { pid: row.pid, start: row.start || 0, name: row.name || "", hkey: hkey, canFocus: !!(row.windows && row.windows > 0) },
      history: root.buildHistorySeed(row),
      detail: null,
      followByName: false,
      followName: row.name ? String(row.name) : "",
      runCount: 1,
      graphMode: "cpuram"
    })
  }
  function popOutCurrentInspector() {
    if (!root.inspectorOpen) return
    root.spawnDetached({
      target: root.inspectTarget,
      history: root.inspectHistory.slice(),
      detail: root.inspectDetail,
      followByName: root.inspectFollowByName,
      followName: root.inspectFollowName,
      runCount: root.inspectRunCount,
      graphMode: procDetailView.graphMode || "cpuram"
    })
    root.closeInspector()
  }
  function closeDetachedInspector(winKey) {
    var keys = root.detachedKeys.filter(function(k) { return k !== winKey })
    var specs = Object.assign({}, root.detachedSpecs)
    delete specs[winKey]
    root.detachedSpecs = specs
    root.detachedKeys = keys
  }
  function pollInspect() {
    if (!root.engineReady || inspectProc.running) return
    if (root.inspectFollowByName && root.inspectFollowName.trim() !== "") {
      inspectProc.command = root.capped(262144, 4, [root.binPath, "inspect", "--name", root.inspectFollowName.trim().slice(0, 128)])
      inspectProc.running = true
    } else if (root.inspectTarget && root.inspectTarget.pid > 0 && root.inspectAlive) {
      inspectProc.command = root.capped(262144, 4, [root.binPath, "inspect", root.tok(root.inspectTarget)])
      inspectProc.running = true
    }
  }
  Timer {
    id: inspectTimer
    interval: 1000
    repeat: true
    running: root.popupOpen && !root.prefsOpen && root.activeTab === "processes"
             && root.inspectorOpen && (root.inspectFollowByName || (root.inspectTarget !== null && root.inspectAlive))
    onTriggered: root.pollInspect()
  }
  Process {
    id: inspectProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        if (!root.inspectorOpen) return
        try {
          var d = JSON.parse(root.clip(text, 262144) || "{}")
          if (!d || d.ok !== true) {
            if (root.inspectFollowByName && d && d.waiting) {
              root.inspectWaiting = true
              root.inspectAlive = true
              root._prevInspect = null
              root.inspectLiveCpu = 0
              root.inspectLiveReadKbs = 0
              root.inspectLiveWriteKbs = 0
              root.inspectLiveCtxtRate = 0
              root.inspectMemberCpu = ({})
              var wh = root.inspectHistory.slice()
              wh.push({ ts: Date.now(), cpu: 0, pssMb: 0, rssMb: 0, gpuMb: 0, readKbs: 0, writeKbs: 0, waiting: true, restart: false })
              if (wh.length > 180) wh = wh.slice(wh.length - 180)
              root.inspectHistory = wh
            } else {
              root.inspectAlive = false
              root.inspectWaiting = false
            }
            return
          }
          var wasWaiting = root.inspectWaiting
          var pidChanged = (root._inspectLastPid > 0 && d.pid !== root._inspectLastPid)
          var restarted = root.inspectFollowByName && (wasWaiting || pidChanged)
          if (restarted) {
            root.inspectRunCount = root.inspectRunCount + 1
            root._prevInspect = null
          }
          root.inspectWaiting = false
          root.inspectAlive = true
          root._inspectLastPid = d.pid
          root.inspectTarget = {
            pid: d.pid, start: d.start || 0, name: d.name || "", hkey: d.hkey || "",
            canFocus: !!(root.inspectTarget && root.inspectTarget.canFocus)
          }

          var prev = root._prevInspect
          var cpuPct = 0
          var rKbs = 0, wKbs = 0, ctxRate = 0
          var mCpu = ({})
          if (prev && prev.pid === d.pid && d.total_jiffies > prev.total_jiffies) {
            var dSys = d.total_jiffies - prev.total_jiffies
            var dProc = Math.max(0, (d.cpu_jiffies || 0) - (prev.cpu_jiffies || 0))
            cpuPct = Math.max(0, Math.min(100, (dProc * 100.0) / dSys))
            var dtS = Math.max(0.2, ((d.ts_ms || 0) - (prev.ts_ms || 0)) / 1000.0)
            if (d.io_read_bytes !== null && prev.io_read_bytes !== null) {
              rKbs = Math.max(0, (d.io_read_bytes - prev.io_read_bytes) / 1024.0 / dtS)
              wKbs = Math.max(0, (d.io_write_bytes - prev.io_write_bytes) / 1024.0 / dtS)
            }
            var prevCtxt = (prev.voluntary_ctxt || 0) + (prev.nonvoluntary_ctxt || 0)
            var curCtxt = (d.voluntary_ctxt || 0) + (d.nonvoluntary_ctxt || 0)
            ctxRate = Math.max(0, (curCtxt - prevCtxt) / dtS)
            if (Array.isArray(d.members) && prev._mJiff) {
              for (var i = 0; i < d.members.length; i++) {
                var m = d.members[i]
                var pj = prev._mJiff[m.pid]
                if (pj !== undefined) {
                  var dm = Math.max(0, (m.cpu_jiffies || 0) - pj)
                  mCpu[m.pid] = Math.max(0, Math.min(100, (dm * 100.0) / dSys))
                }
              }
            }
          }
          var mj = ({})
          if (Array.isArray(d.members)) {
            for (var k = 0; k < d.members.length; k++) mj[d.members[k].pid] = d.members[k].cpu_jiffies || 0
          }
          d._mJiff = mj
          root._prevInspect = d
          root.inspectDetail = d
          root.inspectLiveCpu = cpuPct
          root.inspectLiveReadKbs = rKbs
          root.inspectLiveWriteKbs = wKbs
          root.inspectLiveCtxtRate = ctxRate
          root.inspectMemberCpu = mCpu
          var nextHist = root.inspectHistory.slice()
          nextHist.push({
            ts: d.ts_ms || 0,
            cpu: cpuPct,
            pssMb: (Number(d.pss_kb) || 0) / 1024.0,
            rssMb: (Number(d.rss_kb) || 0) / 1024.0,
            gpuMb: Number(d.gpu_mb) || 0,
            readKbs: rKbs,
            writeKbs: wKbs,
            waiting: false,
            restart: restarted
          })
          if (nextHist.length > 180) nextHist = nextHist.slice(nextHist.length - 180)
          root.inspectHistory = nextHist
        } catch (e) {}
      }
    }
  }

  // App icons from the desktop entries (window class first, then the
  // process name); a lettered tile when no entry is found.
  property var iconCache: ({})
  property int iconEpoch: 0
  function iconFor(cls, name) {
    var key = (cls || "") + "|" + (name || "")
    if (root.iconCache[key] !== undefined) return root.iconCache[key]
    var src = ""
    var tries = [cls, cls ? cls.toLowerCase() : "", name]
    for (var i = 0; i < tries.length && src === ""; i++) {
      if (!tries[i]) continue
      var e = DesktopEntries.heuristicLookup(tries[i])
      var entryIcon = e ? UiSafety.themeName(e.icon) : ""
      var fallbackIcon = UiSafety.themeName(tries[i])
      if (entryIcon) src = Quickshell.iconPath(entryIcon, true)
      if (src === "" && fallbackIcon) src = Quickshell.iconPath(fallbackIcon, true)
    }
    // Entries load asynchronously: remember misses only once they exist.
    var cachedKeys = Object.keys(root.iconCache)
    if (cachedKeys.length >= 512) delete root.iconCache[cachedKeys[0]]
    if (src !== "" || DesktopEntries.applications.values.length > 0) root.iconCache[key] = src
    return src
  }
  Process {
    id: searchPasteProc
    command: root.capped(256, 2, ["wl-paste", "--no-newline"])
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (root.popupOpen && searchField.activeFocus) searchField.insertSafe(text)
    }
  }
  Connections {
    target: DesktopEntries.applications
    function onValuesChanged() { root.iconCache = ({}); root.iconEpoch++ }
  }

  // Value colours: semantic theme tokens (works across dark and light themes).
  function cpuColor(v) {
    return v >= 50 ? Color.urgent : v >= 15 ? Color.warning : v >= 5 ? Color.accent : Color.popups.text
  }
  // Sparkline bar colour: the CPU column's scale for that sample, so a
  // past spike reads at a glance; dimmed for frozen and system rows.
  function sparkColor(frac, muted) {
    var c = root.cpuColor(frac * 100)
    return muted ? Qt.rgba(c.r, c.g, c.b, 0.45) : c
  }
  function memColor(mb) {
    return mb >= 2048 ? Color.urgent : mb >= 1024 ? Color.warning : Color.popups.text
  }
  function usageColor(pct) {
    return pct >= 82 ? Color.urgent : pct >= 58 ? Color.warning : Color.accent
  }
  function fmtMem(mb) {
    return mb >= 1024 ? (mb / 1024).toFixed(mb >= 10240 ? 0 : 1) + " GB" : Math.round(mb) + " MB"
  }

  // Last N samples of an app's CPU series as 0..1 fractions on a fixed
  // 0-100% scale (same units as the CPU column, % of one core like top): a
  // full bar is a whole core, so rows compare and nothing rescales.
  function sparkFor(unit, pid, n) {
    var key = (unit && unit.length > 0) ? unit : ("pid" + pid)
    var h = root.hist
    if (!h || !h.apps || !h.apps[key]) return []
    var series = h.apps[key].cpu || []
    if (series.length === 0) return []
    var out = []
    var start = Math.max(0, series.length - n)
    for (var j = start; j < series.length; j++) out.push(Math.max(0, Math.min(1, series[j] / 100)))
    return out
  }

  // Engine hints carry their numbers; the words come from i18n.json so
  // they follow the card's language. "text" is the English fallback.
  function sugText(sg) {
    if (sg.kind === "sleeper" && sg.name !== undefined)
      return root.trFmt("sugSleeper", sg.name, sg.swap_mb)
    if (sg.kind === "governor" && sg.count !== undefined)
      return root.trFmt("sugGovernor", sg.count, sg.names)
    return sg.text || ""
  }

  function parseState(text) {
    try {
      var data = JSON.parse(text)
      Shared.publishState(data, (typeof data.brief === "boolean") ? data.brief : root.scanBrief)
    } catch (e) {
      root.allApps = []
      root.apps = []
      root.reconcileApps([])
      root.frozenWins = []
      root.frozenWinAddrs = []
      root.frozenWinMap = {}
      root.frozenCount = 0
    }
  }

  function applyStateObj(data, brief) {
    if (!data || typeof data !== "object") return
    try {
      // High-frequency live RAM stream frame (500 ms while card is open):
      // updates the RAM bar and memory readouts in real time without touching
      // the process list or forcing a full reconciliation.
      if (data.mem_only === true) {
        if (data.mem) {
          root.memAvailMb = data.mem.avail_mb || 0
          root.memTotalMb = data.mem.total_mb || 0
          if (data.mem.file_cache_mb !== undefined)
            root.memFileCacheMb = data.mem.file_cache_mb || 0
          if (data.mem.swap_total_mb !== undefined)
            root.swapTotalMb = data.mem.swap_total_mb || 0
          if (data.mem.swap_used_mb !== undefined)
            root.swapUsedMb = data.mem.swap_used_mb || 0
          if (data.mem.swap_disk_used_mb !== undefined)
            root.swapDiskUsedMb = data.mem.swap_disk_used_mb || 0
          if (data.mem.comp !== undefined)
            root.compStats = (data.mem.comp && typeof data.mem.comp === "object") ? data.mem.comp : null
          root.memUsedPct = root.memTotalMb > 0 ? Math.round((root.memTotalMb - root.memAvailMb) * 100 / root.memTotalMb) : 0
        }
        if (data.now && typeof data.now.mem === "number")
          root.memNow = data.now.mem
        return
      }
      var isBrief = (typeof data.brief === "boolean") ? data.brief : !!brief
      var isLite = data.lite === true
      root.scanBrief = isBrief
      root.engineKind = data.engine === "python" ? "python" : "rust"
      if (Array.isArray(data.apps)) {
        var nextApps = []
        // Clone entries so Shared.publishState never mutates a shared object across BarWidgets.
        for (var ci = 0; ci < data.apps.length; ci++) {
          nextApps.push(Object.assign({}, data.apps[ci]))
        }
        // A brief scan (card closed) uses cheap VmRSS and skips drm/smaps_rollup
        // and background/system rows: preserve the last full memory/proc figures
        // for matching pids so opening the card never flashes VmRSS-then-PSS.
        if (root.scanBrief && root.allApps && root.allApps.length > 0) {
          var prevByPid = {}
          for (var pi = 0; pi < root.allApps.length; pi++) {
            prevByPid[root.allApps[pi].pid] = root.allApps[pi]
          }
          for (var ni = 0; ni < nextApps.length; ni++) {
            var prev = prevByPid[nextApps[ni].pid]
            if (prev) {
              nextApps[ni].rss_mb = prev.rss_mb
              nextApps[ni].gpu_mb = prev.gpu_mb
              nextApps[ni].swap_mb = prev.swap_mb
              nextApps[ni].procs = prev.procs
            }
          }
        }
        root.allApps = nextApps
      }
      // A brief/lite scan (card closed) carries no background/system rows: keep
      // the last full lists so the card never opens on empty sections.
      if (!root.scanBrief && !isLite) {
        var bgRows = data.background || []
        for (var bi = 0; bi < bgRows.length; bi++)
          bgRows[bi].hkey = "bg:" + bgRows[bi].name
        root.allBackground = bgRows
        var sysRows = data.system || []
        for (var si = 0; si < sysRows.length; si++)
          sysRows[si].hkey = "sys:" + sysRows[si].name
        root.allSystem = sysRows
      }
      if (Array.isArray(data.monitors)) {
        var nextMons = data.monitors
        var monsJson = JSON.stringify(nextMons)
        if (monsJson !== root._lastMonitorsJson) {
          root._lastMonitorsJson = monsJson
          root.monitors = nextMons
        }
      }
      // Workspaces currently shown on some monitor. A frozen window on a
      // HIDDEN workspace (scratchpad/special, another ws) must not get a
      // veil: there is nothing visible to cover, and the veil would map at
      // stale coords (screen center flash) or linger under the window when
      // it comes back. When the window returns to a visible ws, the scan
      // recreates the veil — a fresh map, so it lands ON TOP again.
      // An open special workspace (scratchpad) is shown too.
      var activeWs = {}
      for (var mi = 0; mi < root.monitors.length; mi++) {
        activeWs[root.monitors[mi].active_ws] = true
        if (Number.isInteger(root.monitors[mi].special_ws) && root.monitors[mi].special_ws !== 0)
          activeWs[root.monitors[mi].special_ws] = true
      }
      // A fullscreen window covers its workspace: no veil there unless the
      // fullscreen window is itself frozen (then its own veil covers it).
      var frozenAddr = {}
      for (var fi = 0; fi < root.allApps.length; fi++) {
        if (!root.allApps[fi].frozen) continue
        var fws = root.allApps[fi].wins || []
        for (var fj = 0; fj < fws.length; fj++) frozenAddr[fws[fj].addr] = true
      }
      var coveredWs = {}
      for (var mc = 0; mc < root.monitors.length; mc++) {
        var mon = root.monitors[mc]
        if (mon.fullscreen === true && !frozenAddr[mon.fs_addr])
          coveredWs[mon.active_ws] = true
      }
      var n = 0
      var fw = []
      for (var i = 0; i < root.allApps.length; i++) {
        var a = root.allApps[i]
        if (a.frozen) {
          n++
          var wins = a.wins || []
          for (var j = 0; j < wins.length; j++) {
            var w = wins[j]
            if (!w.pinned && !activeWs[w.ws])
              continue
            if (coveredWs[w.ws] || root.safeAddr(w.addr) === "")
              continue
            fw.push({
              "addr": w.addr, "x": w.x, "y": w.y, "w": w.w, "h": w.h,
              "ws": w.ws, "mon": w.mon, "pinned": w.pinned,
              "app": a.name, "pid": a.pid, "start": a.start || 0
            })
          }
        }
      }
      root.frozenCount = n
      // Assign only on real change: Variants rebuilds delegates when the
      // array identity flips, which would strobe every veil on each scan.
      if (JSON.stringify(fw) !== JSON.stringify(root.frozenWins)) {
        root.frozenWins = fw
        var addrs = [], map = {}
        for (var k = 0; k < fw.length; k++) {
          if (map[fw[k].addr]) continue
          addrs.push(fw[k].addr)
          map[fw[k].addr] = fw[k]
        }
        root.frozenWinMap = map
        if (JSON.stringify(addrs) !== JSON.stringify(root.frozenWinAddrs))
          root.frozenWinAddrs = addrs
        root.requestVeilSync(false)
      }
      if (data.mem) {
        root.memAvailMb = data.mem.avail_mb || 0
        root.memTotalMb = data.mem.total_mb || 0
        if (data.mem.file_cache_mb !== undefined)
          root.memFileCacheMb = data.mem.file_cache_mb || 0
        if (data.mem.effective_avail_pct !== undefined)
          root.memEffectiveAvailPct = data.mem.effective_avail_pct || 0.0
        if (data.mem.swappiness !== undefined)
          root.memSwappiness = (typeof data.mem.swappiness === "number") ? data.mem.swappiness : -1
        root.psiSome10 = data.mem.psi_some10 || 0.0
        root.swapUsedMb = data.mem.swap_used_mb || 0
        if (data.mem.swap_disk_used_mb !== undefined)
          root.swapDiskUsedMb = data.mem.swap_disk_used_mb || 0
        if (!root.scanBrief && data.mem.uma_gpu_mb !== undefined) {
          root.umaGpuMb = data.mem.uma_gpu_mb || 0
        }
        if (data.mem.comp !== undefined)
          root.compStats = (data.mem.comp && typeof data.mem.comp === "object") ? data.mem.comp : null
      }
      if (data.zswap) {
        root.zswapAvailable = !!data.zswap.available
        root.zswapEnabled = !!data.zswap.enabled
        root.zramBacked = !!data.zswap.zram
      }
      if (data.pressure) {
        root.pressureCritical = !!data.pressure.critical
        var dmr = data.pressure.default_max_ram
        if (Number.isInteger(dmr) && dmr >= 50 && dmr <= 99) root.defaultMaxRam = dmr
      }
      var g = data.governor || {}
      root.governorLevel = (typeof g.level === "string") ? g.level : "calm"
      root.govEnabled = g.enabled !== false
      root.govFilecacheGuard = g.filecache_guard === true
      root.govRefaultMbS = (typeof g.refault_mb_s === "number" && isFinite(g.refault_mb_s) && g.refault_mb_s > 0)
                           ? g.refault_mb_s : 0
      root.govCpuBusy = g.cpu_busy === true
      root.govReclaimedMb = g.reclaimed_mb || 0
      var nextEvs = Array.isArray(g.events) ? g.events : []
      var evsJson = JSON.stringify(nextEvs)
      if (evsJson !== root._lastGovEventsJson) {
        root._lastGovEventsJson = evsJson
        root.govEvents = nextEvs
      }
      root.govStallSomeMs = (g.stall_ms_5m && g.stall_ms_5m.some) ? g.stall_ms_5m.some : 0
      root.govStallFullMs = (g.stall_ms_5m && g.stall_ms_5m.full) ? g.stall_ms_5m.full : 0
      root.govNudge = (g.nudge && typeof g.nudge === "object" && g.nudge.kind) ? g.nudge : null
      root.govTimerslackCount = (typeof g.timerslack_count === "number" && isFinite(g.timerslack_count) && g.timerslack_count > 0)
                                ? Math.round(g.timerslack_count) : 0
      root.govCpuIdleCount = (typeof g.cpu_idle_count === "number" && isFinite(g.cpu_idle_count) && g.cpu_idle_count > 0)
                             ? Math.round(g.cpu_idle_count) : 0
      root.govSchedExt = g.sched_ext === true
      root.govIoQosCount = (typeof g.io_qos_count === "number" && isFinite(g.io_qos_count) && g.io_qos_count > 0)
                           ? Math.round(g.io_qos_count) : 0
      root.govIoPsiSome10 = (typeof g.io_psi_some10 === "number" && isFinite(g.io_psi_some10) && g.io_psi_some10 > 0)
                            ? g.io_psi_some10 : 0.0
      root.govFrameGuardActive = g.frame_guard_active === true
      root.govFocusBoostActive = g.focus_boost_active === true
      root.govBtrfsRoot = g.btrfs_root === true
      root.govRootIoSched = root.govShortStr(g.root_io_sched || "", 16)
      root.govSchedExtOps = root.govShortStr(g.sched_ext_ops || "", 16)
      root.govFrameGuardReason = root.govShortStr(g.frame_guard_reason || "", 20)
      var limArr = Array.isArray(g.limited) ? g.limited : []
      var napArr = Array.isArray(g.napped) ? g.napped : []
      root.govLimited = limArr
      root.govNapped = napArr
      var limMap = {}, napMap = {}, hasEc = false
      for (var li = 0; li < limArr.length; li++) {
        if (limArr[li] && limArr[li].unit) limMap[limArr[li].unit] = limArr[li]
      }
      for (var ni = 0; ni < napArr.length; ni++) {
        if (napArr[ni] && napArr[ni].unit) {
          napMap[napArr[ni].unit] = napArr[ni]
          if (napArr[ni].uclamp !== null && napArr[ni].uclamp !== undefined) hasEc = true
        }
      }
      root.govLimitedByUnit = limMap
      root.govNappedByUnit = napMap
      root.govHasEcoNap = hasEc
      root.suggestions = data.suggestions || []
      if (Array.isArray(data.shelf)) {
        var shelfStr = JSON.stringify(data.shelf)
        if (shelfStr !== root._lastShelfJson) {
          root._lastShelfJson = shelfStr
          root.shelfEntries = data.shelf
          var gIds = [], gMap = {}
          for (var si = 0; si < data.shelf.length; si++) {
            var se = data.shelf[si]
            if (se && se.ghost === true && typeof se.id === "string" && se.id !== "") {
              gIds.push(se.id)
              gMap[se.id] = se
            }
          }
          root.shelfGhostMap = gMap
          if (JSON.stringify(gIds) !== JSON.stringify(root.shelfGhostIds))
            root.shelfGhostIds = gIds
        }
      }
      var nextPrefs = data.prefs || {}
      var prefsJson = JSON.stringify(nextPrefs)
      if (prefsJson !== root._lastPrefsJson) {
        root._lastPrefsJson = prefsJson
        root.prefs = nextPrefs
      }
      root.memUsedPct = root.memTotalMb > 0 ? Math.round((root.memTotalMb - root.memAvailMb) * 100 / root.memTotalMb) : 0
      root.swapTotalMb = data.mem ? (data.mem.swap_total_mb || 0) : 0
      root.applyView()
      if (data.now) {
        root.cpuNow = data.now.cpu || 0.0
        root.memNow = data.now.mem || 0.0
      }
      // Refresh expanded trees with fresh data (unchanged payloads are
      // dropped inside procsProc, so this does not churn the UI).
      for (var pid in root.expandedProcs) {
        if (root.expandedProcs[pid]) root.fetchProcs(parseInt(pid))
      }

      // Out-of-memory dialog: opt-in (autoOpenOnPressure). Opening a large
      // window at the worst moment adds pressure and steals focus, so by
      // default the card stays closed. Reopens after 60s if dismissed.
      if (root.pref("autoOpenOnPressure", false) === true
          && root.pressureCritical && root.frozenCount > 0
          && (Date.now() - root.dismissedAt) > 60000) {
        root.writePopupState(true)
      }
    } catch (e) {
      root.allApps = []
      root.apps = []
      root.frozenWins = []
      root.frozenWinAddrs = []
      root.frozenWinMap = {}
      root.frozenCount = 0
    }
  }

  // "rust" or "python": which engine answered the last scan.
  property string engineKind: ""
  property int memUsedPct: 0
  property int swapTotalMb: 0
  property bool scanBrief: false
  property bool rescanWanted: false
  function refresh() {
    if (scanProc.running) { root.rescanWanted = true; return }
    root.scanBrief = !root.popupOpen
    scanProc.running = true
  }

  function refreshHistory() {
    if (root.engineReady && !histProc.running) histProc.running = true
  }

  // `target` is the process object from the engine's JSON (pid + start).
  function action(verb, target) {
    if (!root.engineReady) return
    Quickshell.execDetached([root.binPath, verb, root.tok(target)])
    settleTimer.restart()
    // Thaw does NOT steal focus: the user clicks the window (or the row's
    // name) when THEY want it focused.
  }

  function resumeAll() {
    for (var i = 0; i < root.allApps.length; i++) {
      if (root.allApps[i].frozen) {
        root.action("thaw", root.allApps[i])
      }
    }
    settleTimer.restart()
  }

  // --- App Parking ("Aparcar / Shelve") + Persistent Shelf -----------------
  property string _shelfOpKind: ""
  property string _shelfOpApp: ""
  property bool _shelfOpGhost: false
  Process {
    id: shelfOpProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.parkBusy = false
        var raw = root.clip(text, 65536).trim()
        if (raw === "") { root.refresh(); return }
        try {
          var res = JSON.parse(raw)
          var k = root._shelfOpKind
          if (k === "park" || k === "park-quit") {
            var st = res.status || ""
            var appName = (res.entry && res.entry.app) || res.app || root._shelfOpApp || "App"
            if (st === "parked" && res.entry) {
              var freed = (res.entry.freed_ram_mb || 0) + (res.entry.freed_gpu_mb || 0)
              root.parkNotice = {
                kind: "parked",
                text: root.trFmt("parkMsgParked", appName, root.fmtMem(freed)),
                pid: 0, start: 0, app: appName, ghost: false, rebootArmed: false
              }
            } else if (st === "prompting") {
              root.parkNotice = {
                kind: "prompting",
                text: root.trFmt("parkMsgPrompting", appName),
                pid: res.pid || 0, start: 0, app: appName, ghost: false, rebootArmed: false
              }
            } else if (st === "tray_alive") {
              var tMem = (res.rss_mb || 0) + (res.gpu_mb || 0)
              root.parkNotice = {
                kind: "tray_alive",
                text: root.trFmt("parkMsgTray", appName, root.fmtMem(tMem)),
                id: res.id || (res.entry && res.entry.id) || "",
                pid: res.pid || 0, start: 0, app: appName, ghost: root._shelfOpGhost, rebootArmed: false
              }
            } else {
              root.parkNotice = {
                kind: "error",
                text: root.trFmt("parkMsgError", appName),
                pid: 0, start: 0, app: appName, ghost: false, rebootArmed: false
              }
            }
          } else if (k === "park-session") {
            var pArr = Array.isArray(res.parked) ? res.parked : []
            var bCnt = (Array.isArray(res.prompting) ? res.prompting.length : 0)
                     + (Array.isArray(res.tray_alive) ? res.tray_alive.length : 0)
            var totMb = (res.freed_ram_mb || 0) + (res.freed_gpu_mb || 0)
            if (bCnt > 0) {
              root.parkNotice = {
                kind: "session_blocked",
                text: root.trFmt("parkMsgSessionBlocked", bCnt),
                pid: 0, start: 0, app: "", ghost: false, rebootArmed: false
              }
            } else if (pArr.length > 0) {
              root.parkNotice = {
                kind: "session_done",
                text: root.trFmt("parkMsgSessionDone", pArr.length, root.fmtMem(totMb)),
                pid: 0, start: 0, app: "", ghost: false, rebootArmed: false
              }
            }
          }
        } catch (e) {}
        root.refresh()
        settleTimer.restart()
      }
    }
    onExited: { root.parkBusy = false }
  }

  function runShelfOp(kind, cmdArgs, appLabel, ghostFlag) {
    if (!root.engineReady || shelfOpProc.running) return
    root._shelfOpKind = kind
    root._shelfOpApp = appLabel || ""
    root._shelfOpGhost = !!ghostFlag
    root.parkBusy = true
    if (kind === "park" || kind === "park-session") {
      root.parkNotice = {
        kind: "working",
        text: root.trFmt("parkMsgWorking", appLabel || root.tr("shelfTitle")),
        id: "", pid: 0, start: 0, app: appLabel || "", ghost: !!ghostFlag, rebootArmed: false
      }
    }
    shelfOpProc.command = root.capped(65536, 30, cmdArgs)
    shelfOpProc.running = true
  }

  function parkApp(target) {
    if (!target || !root.engineReady) return
    var args = [root.binPath, "park", root.tok(target)]
    if (root.parkGhostMode) args.push("--ghost")
    root.runShelfOp("park", args, target.name || "", root.parkGhostMode)
  }

  function parkQuitTray(entryId, pid, appLabel, ghostFlag) {
    if (!root.engineReady) return
    if (entryId && entryId !== "") {
      root.runShelfOp("park-quit", [root.binPath, "park-quit", String(entryId)], appLabel || "", ghostFlag)
      return
    }
    if (!pid) return
    var args = [root.binPath, "park-quit", String(pid)]
    if (ghostFlag) args.push("--ghost")
    root.runShelfOp("park-quit", args, appLabel || "", ghostFlag)
  }

  function parkSession() {
    if (!root.engineReady) return
    var args = [root.binPath, "park-session"]
    if (root.parkGhostMode) args.push("--ghost")
    root.runShelfOp("park-session", args, "", root.parkGhostMode)
  }

  function wakeShelfEntry(entryId) {
    if (!entryId || !root.engineReady) return
    root.runShelfOp("wake", [root.binPath, "wake", String(entryId)], "", false)
  }

  function toggleShelfGhost(entryId, on) {
    if (!entryId || !root.engineReady) return
    root.runShelfOp("shelf-ghost", [root.binPath, "shelf-ghost", String(entryId), on ? "1" : "0"], "", on)
  }

  function dropShelfEntry(entryId) {
    if (!entryId || !root.engineReady) return
    root.runShelfOp("shelf-drop", [root.binPath, "shelf-drop", String(entryId)], "", false)
  }

  Timer {
    id: wakeAllTimer
    interval: 900
    repeat: true
    onTriggered: {
      if (shelfOpProc.running) return
      if (!root._wakeQueue || root._wakeQueue.length === 0) { stop(); return }
      var nextId = root._wakeQueue[0]
      root._wakeQueue = root._wakeQueue.slice(1)
      root.wakeShelfEntry(nextId)
      if (root._wakeQueue.length === 0) stop()
    }
  }

  function wakeAllShelf() {
    if (!root.shelfEntries || root.shelfEntries.length === 0) return
    var q = []
    for (var i = 0; i < root.shelfEntries.length; i++) {
      if (root.shelfEntries[i] && root.shelfEntries[i].id) q.push(root.shelfEntries[i].id)
    }
    if (q.length === 0) return
    root._wakeQueue = q.slice(1)
    root.wakeShelfEntry(q[0])
    if (root._wakeQueue.length > 0) wakeAllTimer.start()
  }

  function triggerSessionReboot() {
    if (!root.parkNotice || root.parkNotice.kind !== "session_done") return
    if (!root.parkNotice.rebootArmed) {
      root.parkNotice = Object.assign({}, root.parkNotice, { rebootArmed: true })
      return
    }
    root.parkNotice = null
    Quickshell.execDetached(["systemctl", "reboot"])
  }

  function shelfTotalFreedMb() {
    var sum = 0
    for (var i = 0; i < root.shelfEntries.length; i++) {
      var e = root.shelfEntries[i]
      if (e) sum += (e.freed_ram_mb || 0) + (e.freed_gpu_mb || 0)
    }
    return sum
  }

  function monInfo(name) {
    for (var i = 0; i < root.monitors.length; i++) {
      if (root.monitors[i].name === name) return root.monitors[i]
    }
    return null
  }

  function winVisible(win) {
    if (win.pinned) return true
    // Live workspace tracking: Quickshell.Hyprland updates on the SAME
    // ipc event as the compositor, so the veil sticks to its workspace
    // instantly instead of waiting for the next state poll.
    // An open special workspace on that monitor counts as visible too.
    var m = monInfo(win.mon)
    var special = m && Number.isInteger(m.special_ws) && m.special_ws !== 0 ? m.special_ws : null
    var ms = Hyprland.monitors.values
    for (var i = 0; i < ms.length; i++) {
      if (ms[i].name === win.mon) {
        if (ms[i].activeWorkspace && ms[i].activeWorkspace.id === win.ws) return true
        var ipc = ms[i].lastIpcObject
        var sw = ipc && ipc.specialWorkspace ? ipc.specialWorkspace.id : special
        return Number.isInteger(sw) && sw !== 0 && sw === win.ws
      }
    }
    if (!m) return true
    return win.ws === m.active_ws || (special !== null && win.ws === special)
  }

  // --- emergency tools: stuck windows and a stuck shell --------------------
  // Click-to-kill is Hyprland's own kill mode (xkill for Wayland): the next
  // click SIGKILLs the clicked window's process, Esc cancels. Compositor-
  // side, so it works on apps too hung to answer anything. The card is a
  // full-screen layer and would catch that click itself: close it first.
  Timer {
    id: killModeTimer
    interval: 250
    onTriggered: Quickshell.execDetached(["hyprctl", "kill"])
  }
  function killByClick() {
    root.closePopup()
    killModeTimer.restart()
  }

  // Shell reset: omarchy-restart-shell. Holding SUPER (or having pressed it
  // in the last few seconds, in case Hyprland's SUPER+drag bind eats the
  // click) turns it into the forced reset: shell, supervisor and helpers
  // SIGKILLed, then a fresh shell. The engine detaches into its own session
  // first, since this shell is the one about to die.
  property bool superHeld: false
  readonly property bool forceArmed: root.superHeld || forceArmTimer.running
  Timer {
    id: forceArmTimer
    interval: 4000
  }
  function isSuperKey(key) {
    return key === Qt.Key_Super_L || key === Qt.Key_Super_R || key === Qt.Key_Meta
  }
  function shellReset(mods) {
    var force = root.forceArmed || (mods & Qt.MetaModifier) !== 0
    root.superHeld = false
    forceArmTimer.stop()
    // Without the engine the normal reset still works: it is Omarchy's own.
    if (!root.engineReady) {
      Quickshell.execDetached(["omarchy-restart-shell"])
      return
    }
    Quickshell.execDetached(force ? [root.binPath, "shell-reset", "force"]
                                  : [root.binPath, "shell-reset"])
  }

  function closePopup() {
    root.superHeld = false
    forceArmTimer.stop()
    root.dismissedAt = Date.now()
    root.writePopupState(false)
  }

  onPopupOpenChanged: {
    if (root.popupOpen) {
      // No ownership yet? Re-probe: a dead owner instance is claimable now,
      // so the popup can actually render.
      if (!root.veilOwner) root.veilOwner = Shared.claim(root)
      root.syncWatchHints()
      if (root.veilOwner) {
        if (!root.streamAlive) {
          root.refresh()
          root.refreshHistory()
        }
        if (root.activeTab === "gpus" && !root.gpuStreamAlive && !root.streamAlive) root.refreshGpus()
        root.readKeybind()
        root.readSysPatches()
      }
      root.selIdx = (root.apps.length + root.background.length) ? 0 : -1
      Qt.callLater(function() { if (root.popupOpen) card.forceActiveFocus() })
    } else {
      root.syncWatchHints()
      root.cursorValid = false
    }
  }

  // --- keyboard navigation (Omarchy style: arrows + single-key actions) ----
  property int selIdx: -1
  // Focused widget index when the Widgets drawer is open (-1 = inactive).
  property int selMonIdx: -1
  // Gear panel: shortcut, watchdog thresholds, display toggles.
  property bool prefsOpen: false
  property string prefsTab: "general"
  onPrefsOpenChanged: {
    root.syncWatchHints()
    if (prefsOpen) {
      if (typeof prefsFlick !== "undefined") prefsFlick.contentY = 0
      root.readSysPatches()
      if (root.prefsTab === "changelog") root.loadChangelog()
    }
  }
  onPrefsTabChanged: {
    if (typeof prefsFlick !== "undefined") prefsFlick.contentY = 0
    if (root.prefsTab === "changelog") root.loadChangelog()
  }

  // Cursor in popup-window coordinates, for the mascot's subtle look-at.
  // Fed by the popup's full-screen hover area and the card interceptor.
  property real cursorX: 0
  property real cursorY: 0
  property bool cursorValid: false

  function ensureSelVisible() {
    if (root.selIdx < 0) return
    if (root.selIdx < root.apps.length) {
      // ListView scrolls a delegate into view natively.
      listFlick.positionViewAtIndex(root.selIdx, ListView.Contain)
      return
    }
    // Background rows live in the ListView footer (its delegate scope hides
    // bgRep from here): scrolling to the end reveals them all.
    listFlick.positionViewAtEnd()
  }

  function handleCardKey(ev) {
    if (root.isSuperKey(ev.key)) { root.superHeld = true; return }
    if (ev.key === Qt.Key_K) { root.killByClick(); ev.accepted = true; return }
    if (ev.key === Qt.Key_Slash && !root.prefsOpen && !root.inspectorOpen && root.activeTab === "processes") { searchField.forceActiveFocus(); ev.accepted = true; return }
    if (ev.key === Qt.Key_I && !root.prefsOpen && !root.inspectorOpen && root.activeTab === "processes") {
      var curRow = root.selIdx >= 0 && root.selIdx < root.apps.length ? root.apps[root.selIdx]
                 : (root.selIdx >= root.apps.length && (root.selIdx - root.apps.length) < root.background.length ? root.background[root.selIdx - root.apps.length] : null)
      if (curRow) { root.openInspector(curRow); ev.accepted = true; return }
    }
    if (ev.key === Qt.Key_Escape) {
      if (root.prefsOpen) { Shared.setPrefsOpen(false) }
      else if (root.inspectorOpen) { root.closeInspector() }
      else if (root.monitorsDrawerOpen) { root.monitorsDrawerOpen = false; root.selMonIdx = -1 }
      else { root.closePopup() }
      ev.accepted = true; return
    }
    if (ev.key === Qt.Key_R) {
      if (root.activeTab === "fps") {
        if (ev.modifiers & Qt.ShiftModifier) fpsTabView.reloadHyprConfig()
        else fpsTabView.refreshHypr()
      } else {
        root.refresh()
        if (root.activeTab === "gpus") root.refreshGpus()
      }
      ev.accepted = true; return
    }
    if (root.prefsOpen) {
      var pTabs = ["general", "memory", "lab", "hyprland", "changelog"]
      if (ev.key === Qt.Key_1) { root.prefsTab = pTabs[0]; ev.accepted = true; return }
      if (ev.key === Qt.Key_2) { root.prefsTab = pTabs[1]; ev.accepted = true; return }
      if (ev.key === Qt.Key_3) { root.prefsTab = pTabs[2]; ev.accepted = true; return }
      if (ev.key === Qt.Key_4) { root.prefsTab = pTabs[3]; ev.accepted = true; return }
      if (ev.key === Qt.Key_5) { root.prefsTab = pTabs[4]; ev.accepted = true; return }
      if (ev.key === Qt.Key_Tab || ev.key === Qt.Key_Backtab) {
        var idx = pTabs.indexOf(root.prefsTab)
        if (idx < 0) idx = 0
        var step = (ev.key === Qt.Key_Backtab || (ev.modifiers & Qt.ShiftModifier)) ? -1 : 1
        root.prefsTab = pTabs[(idx + step + pTabs.length) % pTabs.length]
        ev.accepted = true; return
      }
    }
    if (ev.key === Qt.Key_1 && !root.prefsOpen) { Shared.setTab("processes"); ev.accepted = true; return }
    if (ev.key === Qt.Key_2 && !root.prefsOpen) { Shared.setTab("gpus"); ev.accepted = true; return }
    if (ev.key === Qt.Key_3 && !root.prefsOpen) { Shared.setTab("fps"); ev.accepted = true; return }
    if ((ev.key === Qt.Key_Tab || ev.key === Qt.Key_Backtab) && !root.prefsOpen) {
      var mTabs = ["processes", "gpus", "fps"]
      var mi = mTabs.indexOf(root.activeTab)
      if (mi < 0) mi = 0
      var mStep = (ev.key === Qt.Key_Backtab || (ev.modifiers & Qt.ShiftModifier)) ? -1 : 1
      Shared.setTab(mTabs[(mi + mStep + mTabs.length) % mTabs.length])
      ev.accepted = true; return
    }
    if (ev.key === Qt.Key_W && !root.prefsOpen) {
      root.monitorsDrawerOpen = !root.monitorsDrawerOpen
      root.selMonIdx = root.monitorsDrawerOpen ? 0 : -1
      ev.accepted = true; return
    }
    if (ev.key === Qt.Key_O) {
      Shared.setPrefsOpen(!root.prefsOpen)
      if (root.prefsOpen) root.readKeybind()
      ev.accepted = true; return
    }
    if (root.prefsOpen) return
    // Keyboard control for the Widgets drawer while open: ←/→ pick, Enter/Space toggle, S surface, L labels.
    if (root.monitorsDrawerOpen) {
      var mn = root.monitorModes.length
      if (mn > 0 && (ev.key === Qt.Key_Right || ev.key === Qt.Key_Down)) {
        root.selMonIdx = (root.selMonIdx < 0) ? 0 : (root.selMonIdx + 1) % mn
        ev.accepted = true; return
      }
      if (mn > 0 && (ev.key === Qt.Key_Left || ev.key === Qt.Key_Up)) {
        root.selMonIdx = (root.selMonIdx <= 0) ? (mn - 1) : (root.selMonIdx - 1)
        ev.accepted = true; return
      }
      if ((ev.key === Qt.Key_Return || ev.key === Qt.Key_Enter || ev.key === Qt.Key_Space)
          && root.selMonIdx >= 0 && root.selMonIdx < mn) {
        root.toggleMonitor(root.monitorModes[root.selMonIdx])
        ev.accepted = true; return
      }
      if (ev.key === Qt.Key_S) { root.cycleMonitorSurface(); ev.accepted = true; return }
      if (ev.key === Qt.Key_L) { root.setPref("monitorLabels", !root.monitorLabels); ev.accepted = true; return }
    }
    if (root.activeTab === "gpus") {
      if (ev.key === Qt.Key_Left || ev.key === Qt.Key_Right) {
        root.cycleGpu(ev.key === Qt.Key_Right ? 1 : -1)
        ev.accepted = true; return
      }
      if (gpuView.handleKey(ev)) return
      return
    }
    if (root.activeTab === "fps") {
      fpsTabView.handleKey(ev)
      return
    }
    if (root.activeTab !== "processes") return
    if (ev.key === Qt.Key_G) { root.setPref("showGraphs", !root.pref("showGraphs", true)); ev.accepted = true; return }
    if (ev.key === Qt.Key_D) { root.setPref("graphDetail", !root.pref("graphDetail", false)); ev.accepted = true; return }
    if (ev.key === Qt.Key_B) { root.cycleBarMode(); ev.accepted = true; return }
    var na = root.apps.length
    var n = na + root.background.length
    if (n === 0) return
    if (ev.key === Qt.Key_Down) {
      root.selIdx = Math.min(root.selIdx + 1, n - 1)
      root.ensureSelVisible()
      ev.accepted = true
      return
    }
    if (ev.key === Qt.Key_Up) {
      root.selIdx = Math.max(root.selIdx - 1, 0)
      root.ensureSelVisible()
      ev.accepted = true
      return
    }
    if (root.selIdx < 0 || root.selIdx >= n) return
    // Background rows: pause/kill only (no window to focus, no tree).
    if (root.selIdx >= na) {
      var bg = root.background[root.selIdx - na]
      if (ev.key === Qt.Key_Space || ev.key === Qt.Key_P) {
        root.action(bg.frozen ? "thaw" : "freeze", bg)
        ev.accepted = true
      } else if (ev.key === Qt.Key_X || ev.key === Qt.Key_Delete) {
        root.action("kill", bg)
        ev.accepted = true
      }
      return
    }
    var app = root.apps[root.selIdx]
    if (ev.key === Qt.Key_Right && app.procs > 1 && !root.expandedProcs[app.pid]) {
      root.toggleExpand(app.pid); ev.accepted = true
    } else if (ev.key === Qt.Key_Left && root.expandedProcs[app.pid]) {
      root.toggleExpand(app.pid); ev.accepted = true
    } else if (ev.key === Qt.Key_Return || ev.key === Qt.Key_Enter) {
      root.action("focus", app)
      ev.accepted = true
    } else if (ev.key === Qt.Key_Space || ev.key === Qt.Key_P) {
      root.action(app.frozen ? "thaw" : "freeze", app)
      ev.accepted = true
    } else if (ev.key === Qt.Key_X || ev.key === Qt.Key_Delete) {
      root.action("kill", app)
      ev.accepted = true
    } else if (ev.key === Qt.Key_M && app && app.name) {
      root.cycleMemRule(app.name)
      ev.accepted = true
    }
  }

  // Shell panel-widget protocol: `omarchy-shell shell toggle <plugin-id>`
  // finds the live bar instance and drives it via open()/close()/opened.
  readonly property bool opened: root.popupOpen
  function open() { root.writePopupState(true) }
  function close() { root.closePopup() }

  // Global IPC: direct `qs ipc call omarchy.task-manager toggle` also works
  // (the keybind uses the shell dispatch above).
  IpcHandler {
    target: "omarchy.task-manager"
    function open(): void { root.writePopupState(true) }
    function show(): void { root.writePopupState(true) }
    function close(): void { root.closePopup() }
    function hide(): void { root.closePopup() }
    function toggle(): void { root.writePopupState(!root.popupOpen) }
    function monitor(style: string): void { root.toggleMonitor(style) }
    function tab(name: string): void {
      Shared.setTab(name)
      Shared.setPrefsOpen(false)
      root.writePopupState(true)
    }
  }

  // --- upstream-merged PRs (+cpu #22607, +nice #23096, I/O sched #23302) ---
  // Read-only status runs without sudo when Settings opens; apply/cleanup/revert
  // open an interactive terminal via bin/task-manager-os-setup.sh (zero curl|sh).
  readonly property string osSetupPath: root.binDir + "/task-manager-os-setup.sh"
  property string sysCpuState: ""
  property string sysNiceState: ""
  property string sysIoSchedState: ""
  property int sysMissingCount: 0
  property int sysInstalledCount: 0
  property int sysLegacyCount: 0
  property int sysRedundantCount: 0
  property int sysSuspendedCount: 0
  property bool sysNeedsReboot: false
  property bool sysPatchesLoaded: false
  property bool upstreamCpuInOmarchy: false
  property bool upstreamNiceInOmarchy: false
  property bool upstreamIoSchedInOmarchy: false
  readonly property var upstreamPrBadges: [
    {
      pr: 22607,
      url: "https://github.com/omacom/omarchy/pull/22607",
      titleKey: "upstreamCpuTitle",
      descKey: "upstreamCpuDesc",
      inOmarchy: root.upstreamCpuInOmarchy,
      state: root.sysCpuState
    },
    {
      pr: 23096,
      url: "https://github.com/omacom/omarchy/pull/23096",
      titleKey: "upstreamNiceTitle",
      descKey: "upstreamNiceDesc",
      inOmarchy: root.upstreamNiceInOmarchy,
      state: root.sysNiceState
    },
    {
      pr: 23302,
      url: "https://github.com/omacom/omarchy/pull/23302",
      titleKey: "upstreamIoTitle",
      descKey: "upstreamIoDesc",
      inOmarchy: root.upstreamIoSchedInOmarchy,
      state: root.sysIoSchedState
    }
  ]
  // Opt-ins whose upstream PRs were closed (#22644 Blur X-Ray, #22832
  // two-tier zram): shown only when recommended on this machine or installed.
  property string closedXrayState: ""
  property bool closedXraySuggest: false
  property string closedZramState: ""
  property bool closedZramSuggest: false
  property string closedZramPrimary: ""
  readonly property bool showClosedXray: root.closedXrayState === "on" || root.closedXraySuggest
  readonly property bool showClosedZram: ["active", "installed", "legacy"].indexOf(root.closedZramState) >= 0
                                         || root.closedZramSuggest
  readonly property bool showClosedCard: root.showClosedXray || root.showClosedZram
  function sysPatchPrefix(st) {
    return st === "active" ? "✓ " : (st === "installed" ? "↻ " : "○ ")
  }
  function sysPatchTint(st) {
    return st === "active" ? Color.accent : (st === "installed" ? Color.warning : root.dimText(0.55))
  }
  function readSysPatches() {
    if (sysPatchesProc.running) return
    if (!/^\/[A-Za-z0-9._\/+@-]+$/.test(root.osSetupPath)) return
    sysPatchesProc.running = true
  }
  function runOsSetup(action) {
    if (!/^\/[A-Za-z0-9._\/+@-]+$/.test(root.osSetupPath)) return
    if (["apply", "cleanup", "revert", "zram-apply", "zram-remove", "suspend", "restore"].indexOf(action) < 0) return
    root.closePopup()
    Quickshell.execDetached(["omarchy-launch-floating-terminal-with-presentation",
                             root.osSetupPath + " " + action])
    sysPatchesRecheck.count = 0
    sysPatchesRecheck.restart()
  }
  function toggleDisableOptimizations() {
    var next = !root.disableOptimizations
    root.setPref("disableOptimizations", next)
    if (next) {
      if (root.sysInstalledCount > 0 || root.closedXrayState === "on") {
        root.runOsSetup("suspend")
      }
    } else {
      if (root.sysSuspendedCount > 0) {
        root.runOsSetup("restore")
      }
    }
  }
  Process {
    id: sysPatchesProc
    command: root.capped(4096, 5, [root.osSetupPath, "status"])
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        try {
          var s = JSON.parse(root.clip(text, 4096) || "{}")
          root.sysCpuState = typeof s.cpu === "string" ? s.cpu : ""
          root.sysNiceState = typeof s.nice === "string" ? s.nice : ""
          root.sysIoSchedState = typeof s.io_sched === "string" ? s.io_sched : ""
          root.sysMissingCount = s.missing_count > 0 ? Math.floor(s.missing_count) : 0
          root.sysInstalledCount = s.tm_installed_count > 0 ? Math.floor(s.tm_installed_count) : 0
          root.sysLegacyCount = s.legacy_count > 0 ? Math.floor(s.legacy_count) : 0
          root.sysRedundantCount = s.redundant_count > 0 ? Math.floor(s.redundant_count) : 0
          root.sysSuspendedCount = s.suspended_count > 0 ? Math.floor(s.suspended_count) : 0
          root.sysNeedsReboot = s.needs_reboot === true
          var u = (s.upstream && typeof s.upstream === "object") ? s.upstream : {}
          root.upstreamCpuInOmarchy = !!(u.cpu && u.cpu.in_omarchy === true)
          root.upstreamNiceInOmarchy = !!(u.nice && u.nice.in_omarchy === true)
          root.upstreamIoSchedInOmarchy = !!(u.io_sched && u.io_sched.in_omarchy === true)
          var c = (s.closed && typeof s.closed === "object") ? s.closed : {}
          var cx = (c.xray && typeof c.xray === "object") ? c.xray : {}
          var cz = (c.zram_tier && typeof c.zram_tier === "object") ? c.zram_tier : {}
          root.closedXrayState = ["on", "off"].indexOf(cx.state) >= 0 ? cx.state : ""
          root.closedXraySuggest = cx.suggest === true
          root.closedZramState = ["active", "installed", "legacy", "missing", "na"].indexOf(cz.state) >= 0 ? cz.state : ""
          root.closedZramSuggest = cz.suggest === true
          root.closedZramPrimary = (typeof cz.primary === "string" && /^[a-z0-9-]{1,16}$/.test(cz.primary)) ? cz.primary : ""
          root.sysPatchesLoaded = true
        } catch (e) {}
      }
    }
  }
  Timer {
    id: sysPatchesRecheck
    property int count: 0
    interval: 2000
    repeat: true
    onTriggered: {
      root.readSysPatches()
      if (++count >= 45) stop()
    }
  }

  // --- Deterministic Hardware Check & Auto-Configure (`task-manager probe`) -
  // Zero sudo, zero synthetic load, zero silent writes. Snapshots previous
  // prefs for exact atomic Undo via `prefs-batch`.
  property var probeHw: null
  property var probeCaps: null
  property var probeRows: []
  property bool probeRunning: false
  property bool probeOpen: false
  property bool probeShowMatching: false
  property var probeUndoPairs: []
  property var probeUndoSnap: null
  property int probeMatchingCount: {
    var n = 0
    for (var i = 0; i < probeRows.length; i++) {
      if (!probeRows[i].differs) n++
    }
    return n
  }
  property int probeSelectedCount: {
    var n = 0
    for (var i = 0; i < probeRows.length; i++) {
      if (probeRows[i].differs && probeRows[i].selected) n++
    }
    return n
  }
  function probeCurrentVal(key) {
    if (key === "governorProfile") return root.governorProfile
    if (key === "watchMaxRam") return root.pref("watchMaxRam", root.defaultMaxRam)
    if (key === "govReclaim") return root.govReclaim
    if (key === "govAppNap") return root.govAppNap
    if (key === "govSessionBoost") return root.govSessionBoost
    if (key === "govTimerslack") return root.govTimerslack
    if (key === "govIoQos") return root.govIoQos
    if (key === "govFrameGuard") return root.govFrameGuard
    if (key === "govFocusBoost") return root.govFocusBoost
    if (key === "smoothGraphs") return root.smoothGraphs
    return undefined
  }
  function probeFeatureLabel(key) {
    if (key === "governorProfile") return root.tr("prefsGovProfile")
    if (key === "watchMaxRam") return root.tr("prefsRam")
    if (key === "govReclaim") return root.tr("prefsGovReclaim")
    if (key === "govAppNap") return root.tr("prefsGovAppNap")
    if (key === "govSessionBoost") return root.tr("prefsGovSessionBoost")
    if (key === "govTimerslack") return root.tr("prefsGovTimerslack")
    if (key === "govIoQos") return root.tr("prefsGovIoQos")
    if (key === "govFrameGuard") return root.tr("prefsGovFrameGuard")
    if (key === "govFocusBoost") return root.tr("prefsGovFocusBoost")
    if (key === "smoothGraphs") return root.tr("prefsSmoothGraphs")
    return key
  }
  function probeValText(key, v) {
    if (typeof v === "boolean") return v ? root.tr("probeOn") : root.tr("probeOff")
    if (key === "watchMaxRam") return String(v) + "%"
    return String(v)
  }
  function probeArgValue(v) {
    if (typeof v === "boolean") return v ? "1" : "0"
    return String(v)
  }
  function probeReasonText(code, arg) {
    if (!code) return ""
    var s = root.tr(code)
    if (s === code) return arg || ""
    return arg ? root.trFmt(code, arg) : s
  }
  function rebuildProbeRows(recs) {
    var out = []
    var prefsObj = root.prefs || {}
    for (var i = 0; i < recs.length; i++) {
      var r = recs[i]
      if (!r || typeof r.key !== "string") continue
      var cur = root.probeCurrentVal(r.key)
      var differs = cur !== r.value
      var manual = Object.prototype.hasOwnProperty.call(prefsObj, r.key)
      out.push({
        key: r.key,
        current: cur,
        value: r.value,
        status: r.status || "",
        reason_code: r.reason_code || "",
        reason_arg: r.reason_arg || "",
        differs: differs,
        manual: manual,
        selected: differs && !manual
      })
    }
    root.probeRows = out
  }
  function toggleProbeRow(idx) {
    if (idx < 0 || idx >= root.probeRows.length) return
    var next = root.probeRows.slice()
    var row = Object.assign({}, next[idx])
    if (!row.differs) return
    row.selected = !row.selected
    next[idx] = row
    root.probeRows = next
  }
  function runHardwareProbe() {
    if (probeProc.running || !root.engineReady) return
    root.probeRunning = true
    probeProc.running = true
  }
  function applyHardwareProbe() {
    if (!root.engineReady) return
    var pairs = []
    var undoPairs = []
    var curPrefs = Object.assign({}, root.prefs || {})
    var snap = Object.assign({}, root.prefs || {})
    for (var i = 0; i < root.probeRows.length; i++) {
      var row = root.probeRows[i]
      if (!row.differs || !row.selected) continue
      pairs.push(row.key + "=" + root.probeArgValue(row.value))
      if (Object.prototype.hasOwnProperty.call(snap, row.key)) {
        undoPairs.push(row.key + "=" + root.probeArgValue(snap[row.key]))
      } else {
        undoPairs.push(row.key + "=__unset__")
      }
      curPrefs[row.key] = row.value
    }
    if (pairs.length === 0) return
    root.probeUndoSnap = snap
    root.probeUndoPairs = undoPairs
    root.prefs = curPrefs
    root._lastPrefsJson = ""
    Quickshell.execDetached([root.binPath, "prefs-batch"].concat(pairs))
    root.rebuildProbeRows(root.probeRows)
  }
  function undoHardwareProbe() {
    if (!root.engineReady || !root.probeUndoPairs || root.probeUndoPairs.length === 0) return
    var pairs = root.probeUndoPairs.slice()
    if (root.probeUndoSnap) {
      root.prefs = Object.assign({}, root.probeUndoSnap)
      root._lastPrefsJson = ""
    }
    root.probeUndoPairs = []
    root.probeUndoSnap = null
    Quickshell.execDetached([root.binPath, "prefs-batch"].concat(pairs))
    if (root.probeRows.length > 0) root.rebuildProbeRows(root.probeRows)
  }
  Process {
    id: probeProc
    command: root.capped(16384, 5, [root.binPath, "probe", "--json"])
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.probeRunning = false
        try {
          var d = JSON.parse(root.clip(text, 16384) || "{}")
          if (d && d.hardware && Array.isArray(d.recommendations)) {
            root.probeHw = d.hardware
            root.probeCaps = d.caps || {}
            root.rebuildProbeRows(d.recommendations)
            root.probeOpen = true
          }
        } catch (e) {}
      }
    }
  }

  // --- optional Hyprland additions (keybinds, veil rule) -------------------
  // Nothing is written from here. "Apply"/"Remove" open a terminal where
  // bin/task-manager-configure.sh shows the exact change to ~/.config/hypr
  // and asks first. Bind status is read back from Hyprland itself (`binds`).
  // The reset bind embeds the plugin path in a Lua string: offered only for
  // paths that need no escaping.
  readonly property bool launcherPathSafe: /^\/[A-Za-z0-9._\/+@-]+$/.test(root.binDir)
  // "Apply"/"Remove": a terminal explains what will change in the user's
  // Hyprland config and asks before touching anything
  // (bin/task-manager-configure.sh). Arguments are fixed words; the script
  // path is checked to need no quoting, since the launcher runs it via bash.
  readonly property string configurePath: root.binDir + "/task-manager-configure.sh"
  function configure(what, action) {
    if (!/^\/[A-Za-z0-9._\/+@-]+$/.test(root.configurePath)) return
    if (["show", "reset", "veil", "xray"].indexOf(what) < 0 || ["apply", "remove"].indexOf(action) < 0) return
    root.closePopup()
    Quickshell.execDetached(["omarchy-launch-floating-terminal-with-presentation",
                             root.configurePath + " " + what + " " + action])
    bindsRecheck.count = 0
    bindsRecheck.restart()
    if (what === "xray") {
      sysPatchesRecheck.count = 0
      sysPatchesRecheck.restart()
    }
  }
  // Pick up the result once the user answered (Hyprland reloads on change).
  Timer {
    id: bindsRecheck
    property int count: 0
    interval: 2000
    repeat: true
    onTriggered: {
      root.readKeybind()
      if (++count >= 45) stop()
    }
  }
  property bool keybindOn: false
  property bool resetKeybindOn: false
  Process {
    id: bindsProc
    command: root.capped(root.capSmall, 5, [root.binPath, "binds"])
    running: false
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        try {
          var b = JSON.parse(root.clip(text, root.capSmall) || "{}")
          root.keybindOn = b.show === true
          root.resetKeybindOn = b.reset === true
        } catch (e) {}
      }
    }
  }
  function readKeybind() {
    if (root.engineReady && !bindsProc.running) bindsProc.running = true
  }

  // Hyprland's "Application Not Responding" dialog is handled by the engine
  // (watch + freeze commands, anr.json): it is turned off synchronously
  // BEFORE any freeze and restored once things are calm, so it is never
  // raced from here.

  // --- owner election (in memory, Shared.js) -------------------------------
  // The shell preloads a second (ghost) BarWidget instance; without a guard
  // BOTH would paint the card and identical veils (doubled alpha) and run
  // the background helpers twice. The first live instance owns all of it;
  // when it goes away (plugin reload) the next claim hands ownership over.
  readonly property bool alive: true
  property bool veilOwner: false
  onVeilOwnerChanged: if (veilOwner) root.syncWatchHints()
  Timer {
    interval: 10000
    repeat: true
    running: !root.veilOwner
    onTriggered: root.veilOwner = Shared.claim(root)
  }
  Component.onDestruction: Shared.unregister(root)

  // Watchdog + memory governor + zero-fork NDJSON telemetry stream: a child of
  // this shell, only in the owner. `--lifeline` releases every limit and resumes
  // paused apps if the shell exits; `--stream` pushes state/history/gpus/fps frames
  // over stdout directly so QML performs 0 polling forks/min while Rust is active.
  property bool watchDead: false
  property string _lastHintP: ""
  property string _lastHintM: ""
  property string _lastHintG: ""
  property string _lastHintF: ""
  function sendWatchHint(line) {
    if (root.veilOwner && watchProc.running) {
      try { watchProc.write(line + "\n") } catch (e) {}
    }
  }
  function syncWatchHints(force) {
    if (!root.veilOwner || !watchProc.running) return
    var pMode = root.popupOpen ? "p1" : "p0"
    var mMode = root.monitorsOpen ? "m1" : "m0"
    var gMode = (root.popupOpen && !root.prefsOpen && root.activeTab === "gpus")
                ? (root.smoothGraphs ? "g1" : "g2") : "g0"
    var fMode = (root.popupOpen && !root.prefsOpen && root.activeTab === "fps") ? "f1" : "f0"
    if (force || pMode !== root._lastHintP) { root._lastHintP = pMode; root.sendWatchHint(pMode) }
    if (force || mMode !== root._lastHintM) { root._lastHintM = mMode; root.sendWatchHint(mMode) }
    if (force || gMode !== root._lastHintG) {
      root._lastHintG = gMode
      root.sendWatchHint(gMode)
      if (gMode === "g0") gpuStreamWatchdog.stop()
      else gpuStreamWatchdog.restart()
    }
    if (force || fMode !== root._lastHintF) {
      root._lastHintF = fMode
      root.sendWatchHint(fMode)
      if (fMode === "f0") fpsStreamWatchdog.stop()
      else fpsStreamWatchdog.restart()
    }
  }
  Process {
    id: watchProc
    running: root.veilOwner && root.engineSettled && !root.watchDead && root.pref("watchdog", true)
    command: root.engineFull
             ? [root.binPath, "watch", "--lifeline", "--stream"]
             : [root.binPath, "watch", "--lifeline"]
    stdinEnabled: true
    onRunningChanged: {
      root._lastHintP = ""
      root._lastHintM = ""
      root._lastHintG = ""
      root._lastHintF = ""
      if (running) root.syncWatchHints(true)
    }
    stdout: SplitParser {
      onRead: data => {
        if (!data || data.length > root.capJson) return
        var t = data.trim()
        if (t.length < 2 || t.charAt(0) !== "{") return
        try {
          var env = JSON.parse(t)
          if (env.type === "state" && env.data) {
            root.streamAlive = true
            streamWatchdog.restart()
            Shared.publishState(env.data, env.data.brief === true)
            root.settleEngine()
          } else if (env.type === "mem" && env.data) {
            root.streamAlive = true
            streamWatchdog.restart()
            Shared.publishState(env.data, root.scanBrief)
          } else if (env.type === "history" && env.data) {
            root.streamAlive = true
            streamWatchdog.restart()
            Shared.publishHistory(env.data)
          } else if (env.type === "gpus" && env.data) {
            root.streamAlive = true
            root.gpuStreamAlive = true
            streamWatchdog.restart()
            if (typeof env.interval_ms === "number" && env.interval_ms > 0)
              root.gpuStreamIntervalSec = env.interval_ms / 1000.0
            gpuStreamWatchdog.restart()
            // Drop late frames if the popup closed or switched tabs so hidden animations never restart.
            if (root.popupOpen && !root.prefsOpen && root.activeTab === "gpus")
              root.applyGpusObj(env.data)
          } else if (env.type === "fps" && env.data) {
            root.streamAlive = true
            root.fpsStreamAlive = true
            streamWatchdog.restart()
            fpsStreamWatchdog.restart()
            if (root.popupOpen && !root.prefsOpen && root.activeTab === "fps")
              fpsTabView.applySnapshot(env.data, env.ack || 0)
          }
        } catch (e) {}
      }
    }
    onExited: {
      root.streamAlive = false
      root.gpuStreamAlive = false
      root.fpsStreamAlive = false
      streamWatchdog.stop()
      gpuStreamWatchdog.stop()
      fpsStreamWatchdog.stop()
      root.watchDead = true
      watchRestart.restart()
    }
  }
  Timer {
    id: streamWatchdog
    interval: 13000
    repeat: false
    onTriggered: root.streamAlive = false
  }
  Timer {
    id: gpuStreamWatchdog
    interval: Math.max(4500, Math.round(root.gpuStreamIntervalSec * 3500))
    repeat: false
    onTriggered: root.gpuStreamAlive = false
  }
  Timer {
    id: fpsStreamWatchdog
    interval: 30000
    repeat: false
    onTriggered: root.fpsStreamAlive = false
  }
  Timer {
    id: watchRestart
    interval: 10000
    onTriggered: root.watchDead = false
  }

  // --- Veils as REAL floating windows (compositor z-order, not a layer) ---
  // One FloatingWindow per frozen window, floated at open by the user's
  // window rule (the veil rule from the gear panel). The compositor stacks
  // veils naturally: windows opened or raised later paint OVER the veil.
  // Placement, workspace/pin following, drag-gluing and z-order all live in
  // the engine's `veil-sync`: it reads clients+monitors once, plans every
  // move and alter_zorder (no focus change, so the bar/stack never flaps),
  // sends ONE [[BATCH]] request and reports which veils sit on their window.
  // Veils need the window rule from the gear panel (Apply rule) in the
  // user's Hyprland config; without it they would open as tiled windows.
  // So they stay off until the user turns them on there.
  readonly property bool veilsOn: root.pref("veils", false) === true
  // target addr -> veil addr for veils the last veil-sync confirmed at their
  // window (same rect, workspace and pin). A result only counts for a veil
  // delegate when that sync STARTED after the delegate was created: a
  // stale result about a previous veil instance never fades a new one in.
  property var veilPlaced: ({})
  property int veilSyncGen: 0        // syncs started
  property int veilPlacedGen: 0      // the start generation of the last result
  property int veilSyncRunGen: 0     // the start generation of the running sync

  // --- "Free RAM": one bounded reclaim sweep (engine `reclaim`) ----------
  // Pushes idle memory of background/unfocused leaves to zram/swap; never
  // touches the focused app. The result shows as a short "−N MB" toast.
  property string freeRamToast: ""
  property bool freeRamToastError: false
  function freeRam() {
    if (freeRamProc.running || !root.engineSettled) return
    root.freeRamToast = ""
    root.freeRamToastError = false
    freeRamProc.running = true
  }
  Process {
    id: freeRamProc
    command: root.capped(root.capSmall, 10, [root.binPath, "reclaim"])
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var mb = -1
        try {
          var r = JSON.parse(root.clip(text, root.capSmall) || "{}")
          if (Number.isInteger(r.reclaimed_mb) && r.reclaimed_mb >= 0) mb = r.reclaimed_mb
        } catch (e) {}
        // No valid answer (engine failed, malformed output) is an error,
        // never "nothing to free".
        root.freeRamToastError = mb < 0
        root.freeRamToast = mb > 0 ? root.trFmt("freeRamDone", Math.min(mb, 1048576))
                          : mb === 0 ? root.tr("freeRamNone")
                          : root.tr("freeRamError")
        freeRamToastTimer.restart()
        root.refresh()
      }
    }
  }
  Timer {
    id: freeRamToastTimer
    interval: 4000
    onTriggered: root.freeRamToast = ""
  }

  Variants {
    model: (root.veilOwner && root.veilsOn) ? root.frozenWinAddrs : []
    delegate: FloatingWindow {
      id: veilWin
      required property var modelData
      // The model is the address; the rect comes from the map so a scan
      // that only moves the window updates this delegate instead of
      // recreating it (a recreated veil would flash).
      property var win: root.frozenWinMap[modelData]
                        || ({ "addr": String(modelData), "x": 0, "y": 0, "w": 1, "h": 1, "app": "", "pid": 0, "start": 0 })
      title: "tm-veil:" + root.safeAddr(String(modelData))
      implicitWidth: Math.max(win.w, 1)
      implicitHeight: Math.max(win.h, 1)
      visible: true
      // The window itself must be transparent: its background color ignores
      // the content's opacity and would flash grey at screen center on map.
      color: "transparent"

      // Born transparent; faded in ONLY once a veil-sync run started after
      // this instance was born reports it at the frozen window's rect (the
      // engine lists only authenticated veils over windows still frozen).
      // There is no blind failsafe: a bounded retry asks for fresh syncs
      // until placement is confirmed (the regular sync timer keeps going
      // afterwards), so an unconfirmed veil never flashes in the wrong place.
      property real showAlpha: 0
      Behavior on showAlpha { NumberAnimation { duration: 120 } }
      property int bornGen: 0
      readonly property bool placedNow: root.veilPlacedGen > veilWin.bornGen
                                        && typeof root.veilPlaced[win.addr] === "string"
      onPlacedNowChanged: if (placedNow) veilWin.showAlpha = 1
      property int placeTries: 0
      Timer {
        id: veilPlaceRetry
        interval: 150
        repeat: true
        onTriggered: {
          if (veilWin.placedNow || veilWin.placeTries >= 10) {
            stop()
            return
          }
          veilWin.placeTries++
          root.requestVeilSync(true)
        }
      }
      Component.onCompleted: {
        // Wait for a FRESH confirmation of this instance: forget whatever an
        // earlier sync said about a previous veil for the same window.
        veilWin.bornGen = root.veilSyncGen
        if (root.veilPlaced[win.addr] !== undefined) {
          var copy = {}
          for (var k in root.veilPlaced) if (k !== win.addr) copy[k] = root.veilPlaced[k]
          root.veilPlaced = copy
        }
        root.requestVeilSync(true)
        veilPlaceRetry.start()
      }
      property bool hovered: false
      Component.onDestruction: if (hovered) root.veilHoverCount = Math.max(0, root.veilHoverCount - 1)

      Rectangle {
        anchors.fill: parent
        opacity: veilWin.showAlpha
        color: Qt.rgba(0.42, 0.44, 0.48, 0.55)
        border.color: Qt.rgba(1, 1, 1, 0.28)
        border.width: 1
        radius: Style.cornerRadius

        // Clicks on the veil forward focus to the frozen window (it cannot
        // respond anyway — frozen); veil-sync re-tops the veil afterwards.
        // Hover count boosts the sync cadence so drags track closely.
        MouseArea {
          anchors.fill: parent
          hoverEnabled: true
          onEntered: { veilWin.hovered = true; root.veilHoverCount++ }
          onExited: {
            veilWin.hovered = false
            root.veilHoverCount = Math.max(0, root.veilHoverCount - 1)
          }
          onPositionChanged: function(mouse) {
            root.cursorX = win.x + mouse.x
            root.cursorY = win.y + mouse.y
            root.cursorValid = true
          }
          onClicked: if (root.safeAddr(win.addr) !== "") {
            Quickshell.execDetached(["hyprctl", "dispatch",
              "hl.dsp.focus({ window = \"address:" + root.safeAddr(win.addr) + "\" })"])
            root.requestVeilSync(true)
          }
        }

        Column {
          anchors.centerIn: parent
          spacing: Style.space(4)
          // Shrink to fit small frozen windows instead of overflowing them.
          scale: Math.min(1, (win.w - 16) / 300, (win.h - 16) / 210)
          transformOrigin: Item.Center
          // Omi doubles as a RESUME button on hover: its eyes morph into the
          // play triangle (animated both ways); clicking thaws straight from
          // the veil.
          Item {
            width: 84
            height: 84
            anchors.horizontalCenter: parent.horizontalCenter
            OmiFace {
              anchors.fill: parent
              cursorX: root.cursorX
              cursorY: root.cursorY
              cursorValid: root.cursorValid
              playMorph: veilPlayArea.containsMouse ? 1 : 0
            }
            MouseArea {
              id: veilPlayArea
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.action("thaw", win)
            }
          }
          // Order: Omi, APP NAME (3x, inverse block), PAUSED.
          Rectangle {
            anchors.horizontalCenter: parent.horizontalCenter
            width: veilName.implicitWidth + Style.space(20)
            height: veilName.implicitHeight + Style.space(10)
            radius: Style.cornerRadius - 2
            color: "#9ece6a"  // brand green: the veil's opposite
            Text {
              textFormat: Text.PlainText
              id: veilName
              anchors.centerIn: parent
              text: win.app
              color: "#1a1b26"  // theme bg: inverse of the block
              font.family: Style.font.family
              font.pixelSize: Math.round(Style.font.caption * 3)
              font.bold: true
            }
          }
          Text {
            textFormat: Text.PlainText
            anchors.horizontalCenter: parent.horizontalCenter
            text: root.tr("pausedTag")
            color: "#ffffff"
            font.family: Style.font.family
            font.pixelSize: Style.font.body
            font.bold: true
          }
        }
      }
    }
  }

  // Optional Hyprland Ghost Windows for parked apps (ghost: true in shelf.json).
  // Lightweight placeholder window on the app's original workspace: 0% app RAM,
  // 0% GPU/UMA, click Omi to wake the real app back into this workspace.
  Variants {
    model: root.veilOwner ? root.shelfGhostIds : []
    delegate: FloatingWindow {
      id: ghostWin
      required property var modelData
      property var entry: root.shelfGhostMap[modelData]
                          || ({ "id": String(modelData), "app": "", "title": "", "workspace": 1, "freed_ram_mb": 0, "freed_gpu_mb": 0, "size": [340, 220] })
      title: "tm-ghost:" + String(modelData)
      implicitWidth: Math.max(260, Math.min(460, (entry.size && entry.size[0]) ? Math.round(entry.size[0] * 0.55) : 340))
      implicitHeight: Math.max(190, Math.min(300, (entry.size && entry.size[1]) ? Math.round(entry.size[1] * 0.45) : 220))
      visible: true
      color: "transparent"

      Component.onCompleted: {
        // Place the ghost on the parked app's saved workspace once mapped.
        ghostPlaceTimer.start()
      }
      Timer {
        id: ghostPlaceTimer
        interval: 220
        onTriggered: {
          var ws = ghostWin.entry.workspace || 0
          if (ws > 0) {
            var safeTitle = String(ghostWin.title).replace(/[^a-zA-Z0-9_:-]/g, "")
            Quickshell.execDetached(["hyprctl", "dispatch",
              "hl.dsp.window.move({ workspace = \"" + ws + "\", follow = false, window = \"title:^" + safeTitle + "$\" })"])
          }
        }
      }

      Rectangle {
        anchors.fill: parent
        radius: Style.cornerRadius
        color: Qt.rgba(Color.popups.background.r, Color.popups.background.g, Color.popups.background.b, 0.88)
        border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.48)
        border.width: 1

        // Header drag strip + hide-ghost button (keeps entry safely on Shelf).
        Item {
          anchors.top: parent.top
          anchors.left: parent.left
          anchors.right: parent.right
          height: 28
          DragHandler {
            target: null
            onActiveChanged: if (active) ghostWin.startSystemMove()
          }
          Text {
            anchors.left: parent.left
            anchors.leftMargin: 10
            anchors.verticalCenter: parent.verticalCenter
            textFormat: Text.PlainText
            text: "WS " + (ghostWin.entry.workspace || 1)
            color: root.dimText(0.55)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption - 1
            font.bold: true
          }
          Rectangle {
            anchors.right: parent.right
            anchors.rightMargin: 6
            anchors.verticalCenter: parent.verticalCenter
            width: 20; height: 20; radius: 4
            color: ghostCloseMa.containsMouse ? root.dimText(0.14) : "transparent"
            Text {
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: "\uDB80\uDD56"
              color: root.dimText(0.70)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
            }
            MouseArea {
              id: ghostCloseMa
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.toggleShelfGhost(ghostWin.entry.id, false)
            }
          }
        }

        Column {
          anchors.centerIn: parent
          spacing: Style.space(5)
          Item {
            width: 68; height: 68
            anchors.horizontalCenter: parent.horizontalCenter
            OmiFace {
              anchors.fill: parent
              cursorX: root.cursorX
              cursorY: root.cursorY
              cursorValid: root.cursorValid
              playMorph: ghostWakeMa.containsMouse ? 1 : 0
            }
            MouseArea {
              id: ghostWakeMa
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.wakeShelfEntry(ghostWin.entry.id)
            }
          }
          Rectangle {
            anchors.horizontalCenter: parent.horizontalCenter
            width: ghostNameTxt.implicitWidth + Style.space(18)
            height: ghostNameTxt.implicitHeight + Style.space(6)
            radius: Style.cornerRadius - 2
            color: Color.accent
            Text {
              id: ghostNameTxt
              textFormat: Text.PlainText
              anchors.centerIn: parent
              text: ghostWin.entry.app || ""
              color: Color.popups.background
              font.family: Style.font.family
              font.pixelSize: Style.font.body + 2
              font.bold: true
            }
          }
          Text {
            textFormat: Text.PlainText
            anchors.horizontalCenter: parent.horizontalCenter
            text: root.tr("shelfGhostTag") + "  ·  " + root.fmtMem((ghostWin.entry.freed_ram_mb || 0) + (ghostWin.entry.freed_gpu_mb || 0)) + " " + root.tr("shelfFreed")
            color: root.dimText(0.82)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true
          }
          Text {
            textFormat: Text.PlainText
            anchors.horizontalCenter: parent.horizontalCenter
            text: root.tr("shelfGhostClickHint")
            color: root.dimText(0.52)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption - 1
          }
        }
      }
    }
  }

  // Event-driven sync: the helper streams Hyprland socket2 events so veils
  // react instantly (focus, workspace and monitor switches, fullscreen,
  // floating, pin, special workspaces, open/close) instead of waiting for
  // the periodic sync. Every event just requests one veil-sync.
  property bool veilEventsDead: false
  Process {
    id: veilEventsProc
    running: root.veilOwner && root.veilsOn && root.engineSettled && root.frozenCount > 0 && !root.veilEventsDead
    command: [root.binPath, "follow"]
    stdout: SplitParser {
      onRead: data => {
        // The engine caps event lines; anything longer is not one of ours.
        if (data.length > 4096) return
        // Focusing or raising an already-fhid=0 window above its veil leaves
        // the z-signature unchanged, so force restacking on Z-order events.
        var forceZ = data.startsWith("activewindowv2>>") || data.startsWith("openwindow>>")
                     || data.startsWith("changefloatingmode>>") || data.startsWith("fullscreen>>")
                     || data.startsWith("pin>>")
        root.requestVeilSync(forceZ)
        // These change veil VISIBILITY (a frozen window leaving/entering a
        // visible workspace, a fullscreen window covering it), not just
        // geometry: rescan so the veil set follows at once.
        if ((data.startsWith("closewindow>>") || data.startsWith("movewindowv2>>")
             || data.startsWith("workspace>>") || data.startsWith("workspacev2>>")
             || data.startsWith("openwindow>>") || data.startsWith("fullscreen>>")
             || data.startsWith("activespecial>>") || data.startsWith("focusedmon>>")
             || data.startsWith("focusedmonv2>>"))
            && !scanProc.running)
          scanProc.running = true
      }
    }
    onExited: {
      root.veilEventsDead = true
      veilEventsRestart.restart()
    }
  }
  Timer {
    id: veilEventsRestart
    interval: 1500
    onTriggered: root.veilEventsDead = false
  }

  // One veil-sync at a time; requests that arrive while one runs coalesce
  // into a single follow-up (keeping --force-z if any asked for it).
  // Cadence: 150ms while a veil is hovered (likely being dragged), 1500ms
  // under critical pressure (spawning costs memory too), else 500ms.
  property int veilHoverCount: 0
  property bool veilSyncPending: false
  property bool veilSyncPendingForce: false
  function requestVeilSync(force) {
    if (!root.veilOwner || !root.veilsOn || !root.engineSettled) return
    if (veilSyncProc.running) {
      root.veilSyncPending = true
      root.veilSyncPendingForce = root.veilSyncPendingForce || force === true
      return
    }
    veilSyncProc.command = root.capped(root.capSmall, 3,
      force === true ? [root.binPath, "veil-sync", "--force-z"] : [root.binPath, "veil-sync"])
    root.veilSyncGen = root.veilSyncGen + 1
    root.veilSyncRunGen = root.veilSyncGen
    veilSyncProc.running = true
  }
  Timer {
    id: veilSyncTimer
    interval: root.veilHoverCount > 0 ? 150 : (root.pressureCritical ? 1500 : 500)
    repeat: true
    running: root.veilOwner && root.veilsOn && root.frozenWinAddrs.length > 0
    onTriggered: root.requestVeilSync(false)
  }
  Process {
    id: veilSyncProc
    command: root.capped(root.capSmall, 3, [root.binPath, "veil-sync"])
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        try {
          var r = JSON.parse(root.clip(text, root.capSmall) || "{}")
          var pv = r.placed_veils !== null && typeof r.placed_veils === "object" && !Array.isArray(r.placed_veils)
                   ? r.placed_veils : {}
          var placed = {}
          var n = 0
          for (var t in pv) {
            if (n++ >= 256) break
            var addr = root.safeAddr(t)
            var veilAddr = root.safeAddr(pv[t])
            if (addr !== "" && veilAddr !== "") placed[addr] = veilAddr
          }
          if (JSON.stringify(placed) !== JSON.stringify(root.veilPlaced))
            root.veilPlaced = placed
          root.veilPlacedGen = root.veilSyncRunGen
        } catch (e) {}
      }
    }
    onExited: {
      if (!root.veilSyncPending) return
      var force = root.veilSyncPendingForce
      root.veilSyncPending = false
      root.veilSyncPendingForce = false
      Qt.callLater(function() { root.requestVeilSync(force) })
    }
  }

  // Visual system monitor windows (real Wayland toplevels, Vitro-ready).
  // Model ONLY open monitors on the single owner instance so 0 windows /
  // 0 Canvas trees are instantiated at shell startup while none are open.
  Variants {
    model: root.veilOwner ? root.openMonitors : []
    delegate: SystemMonitorWindow {
      required property string modelData
      slotMode: modelData
      viewMode: modelData
      visible: true
      surfaceMode: root.monitorSurface
      showLabels: root.monitorLabels
      cpuPct: root.cpuNow
      memPct: root.memUsedPct
      memAvailMb: root.memAvailMb
      memTotalMb: root.memTotalMb
      swapUsedMb: root.swapUsedMb
      swapTotalMb: root.swapTotalMb
      psiSome10: root.psiSome10
      pressureCritical: root.pressureCritical
      governorLevel: root.governorLevel
      frozenCount: root.frozenCount
      hist: root.hist
      bgColor: Color.popups.background
      textColor: Color.popups.text
      accentColor: Color.accent
      borderColor: Color.popups.border
      uiFont: Style.font.family
      monoFont: root.iconFont
      modeLabels: ({
        "rings": root.tr("monRings"),
        "pulse": root.tr("monPulse"),
        "cores": root.tr("monCores"),
        "horizon": root.tr("monHorizon"),
        "dial": root.tr("monDial"),
        "matrix": root.tr("monMatrix"),
        "orbit": root.tr("monOrbit"),
        "strata": root.tr("monStrata")
      })
      onCloseRequested: root.closeMonitor(modelData)
      onSurfaceCycled: function(nextSurface) { root.setPref("monitorSurface", nextSurface) }
      onLabelsToggled: function(nextLabels) { root.setPref("monitorLabels", nextLabels) }
    }
  }

  // Detached standalone Process Inspector windows (popped out from sparklines
  // or the inline detail header; stay live even when the main popup closes).
  Variants {
    model: root.veilOwner ? root.detachedKeys : []
    delegate: ProcessDetailWindow {
      required property string modelData
      readonly property var spec: root.detachedSpecs[modelData] || ({})
      winKey: modelData
      binPath: root.binPath
      initTarget: spec.target || null
      initHistory: spec.history || []
      initDetail: spec.detail || null
      initFollowByName: !!spec.followByName
      initFollowName: spec.followName || ""
      initRunCount: spec.runCount || 1
      initGraphMode: spec.graphMode || "cpuram"
      bgColor: Color.popups.background
      textColor: Color.popups.text
      accentColor: Color.accent
      warnColor: Color.warning
      critColor: Color.urgent
      borderColor: Color.popups.border
      fontFamily: Style.font.family
      iconFamily: root.iconFont
      cornerRadius: Style.cornerRadius
      bodySize: Style.font.body
      captionSize: Style.font.caption
      trFn: function(k) { return root.tr(k) }
      fmtMemFn: function(mb) { return root.fmtMem(mb) }
      onCloseRequested: function(k) { root.closeDetachedInspector(k) }
      onActionRequested: function(verb, obj) { if (obj) root.action(verb, obj) }
    }
  }

  // Native toplevel: the compositor owns moving/resizing across outputs.
  FloatingWindow {
    id: popupWin
    title: "Omarchy Task Manager"
    visible: root.popupOpen && root.veilOwner
    implicitWidth: root.cardW
    implicitHeight: root.cardH
    minimumSize: Qt.size(Math.min(440, root.cardW), Math.min(360, root.cardH))
    color: "transparent"
    property bool placing: true
    onVisibleChanged: {
      placing = true
      popupSizeSave.stop()
      if (visible) popupPlaceRetry.restart()
      else popupPlaceRetry.stop()
    }
    // Initial tiled/full-screen geometry is compositor negotiation, not a
    // user resize. Never persist it before the work-area placement completes.
    onWidthChanged: if (visible && !placing && width > 0) { root.cardW = width; popupSizeSave.restart() }
    onHeightChanged: if (visible && !placing && height > 0) { root.cardH = height; popupSizeSave.restart() }
    Timer {
      id: popupSizeSave
      interval: 500
      onTriggered: if (popupWin.visible && !popupWin.placing) {
        root.setPref("cardW", String(root.cardW))
        root.setPref("cardH", String(root.cardH))
      }
    }
    onClosed: root.closePopup()

    Timer {
      id: popupPlaceRetry
      interval: 150
      repeat: true
      property int attempts: 0
      onRunningChanged: if (running) attempts = 0
      onTriggered: {
        if (popupPlaceProc.running) return
        if (++attempts > 20) {
          stop()
          popupWin.placing = false
          console.warn("Task Manager: could not confirm initial window placement")
          return
        }
        popupPlaceProc.running = true
      }
    }
    Process {
      id: popupPlaceProc
      command: root.capped(2048, 6, ["python3", "-I", "-S", root.binDir + "/task-manager-place.py",
                                     String(root.cardW), String(root.cardH)])
      stdout: StdioCollector {
        waitForEnd: true
        onStreamFinished: {
          try {
            var rect = JSON.parse(root.clip(text, 2048))
            if (rect.w > 0 && rect.w <= 65536 && rect.h > 0 && rect.h <= 65536) {
              root.cardW = rect.w
              root.cardH = rect.h
            }
          } catch (e) {}
        }
      }
      onExited: function(code) {
        if (code === 0 && popupWin.visible) {
          popupPlaceRetry.stop()
          popupWin.placing = false
          popupSizeSave.restart()
        }
      }
    }

    // Feed pointer coordinates to the mascot inside the native window.
    MouseArea {
      anchors.fill: parent
      hoverEnabled: true
      onPositionChanged: function(mouse) {
        root.cursorX = mouse.x
        root.cursorY = mouse.y
        root.cursorValid = true
      }
    }

    Rectangle {
      id: card
      opacity: popupWin.placing ? 0 : 1
      width: popupWin.width
      height: popupWin.height
      // The compositor moves the toplevel; the card fills its content area.
      color: Color.popups.background
      border.color: Color.popups.border
      border.width: 1
      radius: Style.cornerRadius

      // Keyboard navigation focus target (see root.handleCardKey).
      focus: root.popupOpen
      Keys.onPressed: function(ev) { root.handleCardKey(ev) }
      Keys.onReleased: function(ev) {
        if (root.isSuperKey(ev.key) && root.superHeld) {
          root.superHeld = false
          forceArmTimer.restart()
        }
      }

      // Track pointer movement over the card padding.
      MouseArea {
        anchors.fill: parent
        hoverEnabled: true
        onPositionChanged: function(mouse) {
          root.cursorX = card.x + mouse.x
          root.cursorY = card.y + mouse.y
          root.cursorValid = true
        }
      }

      ColumnLayout {
        anchors.fill: parent
        anchors.margins: Style.space(12)
        spacing: Style.space(8)

        // Header: brand + drag zone on the left, window actions on the right,
        // and the view switcher centered on the CARD (not on the leftover
        // space). On narrow cards it slides toward the title, then the title
        // collapses to the mascot, then the tabs drop their glyphs.
        Item {
          id: hdr
          Layout.fillWidth: true
          Layout.fillHeight: false
          implicitHeight: Math.max(28, hdrTitle.implicitHeight + Style.space(8))
          z: 5  // button hints overlap the rows below
          readonly property real gap: Style.space(12)
          // Tabs lose their glyphs before anything overlaps.
          readonly property bool veryTight: hdrDrag.width < 356
          // Title + switcher no longer fit side by side: keep only the mascot.
          readonly property bool tight: hdrDrag.width < 20 + Style.space(8) + hdrTitle.implicitWidth
                                                         + hdr.gap + viewSwitch.width + Style.space(8)

          RowLayout {
            anchors.fill: parent
            spacing: Style.space(4)

            // Drag zone (left): grab the header to move the card.
            Item {
              id: hdrDrag
              Layout.fillWidth: true
              Layout.fillHeight: true
              HoverHandler { cursorShape: Qt.SizeAllCursor }
              DragHandler {
                target: null
                onActiveChanged: if (active) popupWin.startSystemMove()
              }
              Row {
                id: hdrBrand
                spacing: Style.space(8)
                anchors.verticalCenter: parent.verticalCenter
                // Brand mascot: themed with accent and timer-gated while hidden.
                OmiFace {
                  width: 20
                  height: 20
                  tint: Color.accent
                  active: root.popupOpen
                  cursorX: root.cursorX
                  cursorY: root.cursorY
                  cursorValid: root.cursorValid
                  anchors.verticalCenter: parent.verticalCenter
                }
                Text {
                  textFormat: Text.PlainText
                  id: hdrTitle
                  visible: !hdr.tight
                  text: root.tr("title")
                  color: Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.subtitle
                  font.bold: true
                }
              }
            }
            // Group 1: Widgets launcher pill (W), click-kill (K), shell reset.
            Rectangle {
              id: widgetsBtn
              readonly property bool active: root.monitorsDrawerOpen || root.monitorsOpen
              readonly property bool showText: popupWin.width >= 740
              readonly property int openCnt: root.openMonitors ? root.openMonitors.length : 0
              implicitWidth: showText ? (Math.ceil(wBtnRow.implicitWidth) + 14) : 26
              implicitHeight: 26
              radius: 6
              z: wBtnMa.containsMouse ? 10 : 0
              color: active ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.16)
                            : wBtnMa.containsMouse ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.08)
                                                   : (showText ? root.dimText(0.05) : "transparent")
              border.color: active ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.75)
                                   : wBtnMa.containsMouse ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.24)
                                                          : (showText ? root.dimText(0.14) : "transparent")
              border.width: 1
              Row {
                id: wBtnRow
                anchors.horizontalCenter: parent.horizontalCenter
                height: parent.height
                spacing: 5
                Item {
                  width: Math.ceil(wBtnIco.implicitWidth)
                  height: parent.height
                  Text {
                    id: wBtnIco
                    textFormat: Text.PlainText
                    x: typo.glyphX(parent.width, wBtnIco)
                    y: typo.glyphY(parent.height, wBtnIco)
                    text: "\uF108"
                    color: widgetsBtn.active ? Color.accent : root.dimText(wBtnMa.containsMouse ? 1.0 : 0.78)
                    font.family: root.iconFont
                    font.pixelSize: Style.font.body
                  }
                }
                Item {
                  visible: widgetsBtn.showText
                  width: visible ? Math.ceil(wBtnLbl.implicitWidth) : 0
                  height: parent.height
                  Text {
                    id: wBtnLbl
                    textFormat: Text.PlainText
                    x: 0
                    y: typo.capY(parent.height, wBtnLbl)
                    text: widgetsBtn.openCnt > 0 ? (root.tr("widgetsBtn") + " " + widgetsBtn.openCnt) : root.tr("widgetsBtn")
                    color: widgetsBtn.active ? Color.accent : root.dimText(wBtnMa.containsMouse ? 0.98 : 0.78)
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                    font.bold: widgetsBtn.active
                  }
                }
              }
              MouseArea {
                id: wBtnMa
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: {
                  root.monitorsDrawerOpen = !root.monitorsDrawerOpen
                  root.selMonIdx = root.monitorsDrawerOpen ? 0 : -1
                }
              }
              Rectangle {
                visible: wBtnMa.containsMouse
                anchors.right: parent.right
                anchors.top: parent.bottom
                anchors.topMargin: 4
                width: Math.min(wHintTxt.implicitWidth, 280) + 12
                height: wHintTxt.implicitHeight + 8
                radius: 4
                color: Color.popups.background
                border.color: Color.popups.border
                border.width: 1
                Text {
                  id: wHintTxt
                  textFormat: Text.PlainText
                  anchors.centerIn: parent
                  width: Math.min(implicitWidth, 280)
                  text: root.tr("monitorsHint")
                  color: Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  wrapMode: Text.WordWrap
                }
              }
            }
            IconBtn {
              glyph: "\uF05B"
              hint: root.tr("killClickHint")
              onClicked: root.killByClick()
            }
            IconBtn {
              id: parkSessionBtn
              glyph: "\uF187"
              active: root.shelfEntries.length > 0
              hint: root.tr("parkSessionHint")
              onClicked: root.parkSession()
            }
            IconBtn {
              id: shellResetBtn
              glyph: root.forceArmed ? "\uF0E7" : "\uF021"
              danger: root.forceArmed
              hint: root.forceArmed ? root.tr("shellResetForceHint") : root.tr("shellResetHint")
              onClicked: root.shellReset(shellResetBtn.mods)
            }
            Rectangle {
              Layout.preferredWidth: 1
              Layout.preferredHeight: 14
              Layout.leftMargin: 2
              Layout.rightMargin: 2
              color: root.dimText(0.16)
            }
            // Group 2: window & settings (pin, prefs).
            IconBtn {
              glyph: "\uF08D"
              active: root.pinned
              hint: root.tr("pinHint")
              onClicked: root.pinned = !root.pinned
            }
            IconBtn {
              glyph: "\uF013"
              active: root.prefsOpen
              hint: root.tr("prefsBtnHint")
              onClicked: {
                Shared.setPrefsOpen(!root.prefsOpen)
                if (root.prefsOpen) root.readKeybind()
              }
            }
            Rectangle {
              Layout.preferredWidth: 1
              Layout.preferredHeight: 14
              Layout.leftMargin: 2
              Layout.rightMargin: 2
              color: root.dimText(0.16)
            }
            IconBtn {
              glyph: "\uDB80\uDD56"
              active: false
              hint: root.tr("closeHint")
              onClicked: root.closePopup()
            }
          }

          // View switcher: Processes | GPUs | FPS with fixed equal-width slots
          // (zero width shift / deformation on tab switch or live badge change)
          // and a lightweight pure-Rectangle soft-glow sliding indicator.
          Rectangle {
            id: viewSwitch
            TextMetrics {
              id: tmTab0
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
              text: root.tr("tabProcesses")
            }
            TextMetrics {
              id: tmTab1
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
              text: root.tr("tabGpus")
            }
            TextMetrics {
              id: tmTab2
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
              text: "FPS"
            }
            readonly property int maxTabLabelW: Math.ceil(Math.max(tmTab0.advanceWidth, tmTab1.advanceWidth, tmTab2.advanceWidth))
            readonly property int tabSlotW: hdr.veryTight
                                            ? Math.max(66, maxTabLabelW + 18)
                                            : Math.max(102, maxTabLabelW + 46)
            readonly property int activeTabIdx: root.activeTab === "processes" ? 0
                                                : (root.activeTab === "gpus" ? 1 : 2)
            readonly property real slotMin: hdrBrand.width + hdr.gap
            readonly property real slotMax: hdrDrag.width - width - Style.space(8)
            // Card-centered while it fits; once the title has collapsed it
            // centers in the free slot between the mascot and the buttons.
            x: Math.round(Math.max(slotMin, Math.min(hdr.width / 2 - width / 2,
                                                     hdr.tight ? (slotMin + slotMax) / 2 : slotMax)))
            anchors.verticalCenter: parent.verticalCenter
            width: (root.prefsOpen ? prefsCrumb.implicitWidth : (viewSwitch.tabSlotW * 3 + 4)) + 4
            height: 28
            radius: Style.cornerRadius - 1
            color: root.dimText(0.05)
            border.width: 1
            border.color: root.dimText(0.13)

            // Soft-glow sliding active indicator (zero shaders/FBOs, 0% GPU when settled).
            Rectangle {
              id: tabGlow
              visible: !root.prefsOpen
              x: 2 + viewSwitch.activeTabIdx * (viewSwitch.tabSlotW + 2)
              y: 2
              width: viewSwitch.tabSlotW
              height: 24
              radius: Math.max(0, Style.cornerRadius - 3)
              border.width: 1
              border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.62)
              gradient: Gradient {
                GradientStop { position: 0.0; color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.24) }
                GradientStop { position: 1.0; color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.10) }
              }
              Behavior on x {
                enabled: root.smoothGraphs && !root.prefsOpen
                NumberAnimation { duration: Style.duration(200); easing.type: Easing.OutCubic }
              }
              // Subtle ambient halo (pure translucent rect, no blur shader)
              Rectangle {
                z: -1
                anchors.fill: parent
                anchors.margins: -2
                radius: parent.radius > 0 ? parent.radius + 2 : 0
                color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.11)
              }
              // Soft 1px bottom glow sheen
              Rectangle {
                anchors.horizontalCenter: parent.horizontalCenter
                anchors.bottom: parent.bottom
                anchors.bottomMargin: 1
                width: Math.max(12, parent.width - 14)
                height: 1
                radius: 0.5
                color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.72)
              }
            }

            Row {
              id: tabRow
              visible: !root.prefsOpen
              x: 2
              y: 2
              spacing: 2
              Repeater {
                model: 3
                delegate: Rectangle {
                  id: tabSeg
                  required property int index
                  readonly property string key: index === 0 ? "processes" : (index === 1 ? "gpus" : "fps")
                  readonly property bool on: root.activeTab === key
                  // Processes: paused-app count. GPUs: busiest GPU while the
                  // tab is polling, else the GPU count once known (2+). FPS: live FPS while open.
                  readonly property bool liveGpu: key === "gpus" && on && root.gpusData.length > 0
                  readonly property bool liveFps: key === "fps" && on && fpsTabView.liveFps >= 1
                  readonly property string badge: key === "processes"
                                                  ? (root.frozenCount > 0 ? String(root.frozenCount) : "")
                                                  : key === "gpus"
                                                    ? (liveGpu ? Math.round(root.gpuPeakPct) + "%"
                                                               : (root.gpusData.length > 1 ? String(root.gpusData.length) : ""))
                                                    : (liveFps ? Math.round(fpsTabView.liveFps) + "" : "")
                  readonly property color badgeTint: key === "processes" ? Color.warning
                                                     : key === "gpus"
                                                       ? (liveGpu ? root.usageColor(root.gpuPeakPct) : Color.popups.text)
                                                       : (fpsTabView.liveFps >= fpsTabView.targetHz * 0.85 ? Color.accent
                                                          : (fpsTabView.liveFps >= 55 ? Color.warning : Color.urgent))
                  width: viewSwitch.tabSlotW
                  height: 24
                  radius: Math.max(0, Style.cornerRadius - 3)
                  color: (!on && tabMa.containsMouse) ? root.dimText(0.08) : "transparent"
                  border.width: 0
                  border.color: "transparent"

                  Row {
                    id: segRowTab
                    anchors.horizontalCenter: parent.horizontalCenter
                    height: parent.height
                    spacing: 5
                    Item {
                      visible: !hdr.veryTight
                      width: Math.ceil(tabIco.implicitWidth)
                      height: parent.height
                      Text {
                        id: tabIco
                        textFormat: Text.PlainText
                        x: typo.glyphX(parent.width, tabIco)
                        y: typo.glyphY(parent.height, tabIco)
                        text: tabSeg.index === 0 ? "\uDB80\uDE79" : (tabSeg.index === 1 ? "\uDB82\uDCAE" : "\uDB81\uDCBF")
                        color: tabSeg.on ? Color.accent : root.dimText(tabMa.containsMouse ? 0.85 : 0.55)
                        font.family: root.iconFont
                        font.pixelSize: Style.font.body
                        Behavior on color {
                          enabled: root.smoothGraphs && !root.prefsOpen
                          ColorAnimation { duration: Style.duration(150); easing.type: Easing.OutCubic }
                        }
                      }
                    }
                    Item {
                      width: Math.ceil(tabLbl.implicitWidth)
                      height: parent.height
                      Text {
                        id: tabLbl
                        textFormat: Text.PlainText
                        x: 0
                        y: typo.capY(parent.height, tabLbl)
                        text: tabSeg.index === 0 ? root.tr("tabProcesses")
                              : (tabSeg.index === 1 ? root.tr("tabGpus") : "FPS")
                        color: tabSeg.on ? Color.accent : root.dimText(tabMa.containsMouse ? 0.95 : 0.72)
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption
                        font.bold: tabSeg.on
                        Behavior on color {
                          enabled: root.smoothGraphs && !root.prefsOpen
                          ColorAnimation { duration: Style.duration(150); easing.type: Easing.OutCubic }
                        }
                      }
                    }
                    Rectangle {
                      id: tabBadgeBox
                      visible: tabSeg.badge !== ""
                      anchors.verticalCenter: parent.verticalCenter
                      readonly property int padX: 4
                      width: Math.max(16, Math.ceil(tabBadge.implicitWidth) + padX * 2)
                      height: 15
                      radius: 7.5
                      color: Qt.rgba(tabSeg.badgeTint.r, tabSeg.badgeTint.g, tabSeg.badgeTint.b, 0.18)
                      Text {
                        id: tabBadge
                        textFormat: Text.PlainText
                        x: tabBadgeBox.padX
                        width: Math.max(0, tabBadgeBox.width - tabBadgeBox.padX * 2)
                        y: typo.capY(tabBadgeBox.height, tabBadge)
                        horizontalAlignment: Text.AlignHCenter
                        text: tabSeg.badge
                        color: tabSeg.badgeTint
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption - 2
                        font.bold: true
                      }
                    }
                  }
                  MouseArea {
                    id: tabMa
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: Qt.PointingHandCursor
                    onClicked: Shared.setTab(tabSeg.key)
                  }
                }
              }
            }

            Rectangle {
              id: prefsCrumb
              visible: root.prefsOpen
              anchors.centerIn: parent
              implicitWidth: Math.ceil(crumbRow.implicitWidth) + 22
              width: implicitWidth
              height: 24
              radius: Math.max(0, Style.cornerRadius - 3)
              color: crumbMa.containsMouse ? root.dimText(0.08) : "transparent"
              Row {
                id: crumbRow
                anchors.horizontalCenter: parent.horizontalCenter
                height: parent.height
                spacing: 6
                Item {
                  width: Math.ceil(crumbIco.implicitWidth)
                  height: parent.height
                  Text {
                    id: crumbIco
                    textFormat: Text.PlainText
                    x: typo.glyphX(parent.width, crumbIco)
                    y: typo.glyphY(parent.height, crumbIco)
                    text: "\uDB80\uDD41"
                    color: root.dimText(crumbMa.containsMouse ? 0.95 : 0.60)
                    font.family: root.iconFont
                    font.pixelSize: Style.font.body
                  }
                }
                Item {
                  width: Math.ceil(crumbLbl.implicitWidth)
                  height: parent.height
                  Text {
                    id: crumbLbl
                    textFormat: Text.PlainText
                    x: 0
                    y: typo.capY(parent.height, crumbLbl)
                    text: root.tr("prefsTitle")
                    color: Color.accent
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                    font.bold: true
                  }
                }
              }
              MouseArea {
                id: crumbMa
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: Shared.setPrefsOpen(false)
              }
            }
          }
        }

        // Visual system monitors launcher strip (toggle independent 100% graphic windows).
        Rectangle {
          visible: root.monitorsDrawerOpen && !root.prefsOpen
          Layout.fillWidth: true
          implicitHeight: monCol.implicitHeight + Style.space(12)
          radius: Style.cornerRadius - 2
          color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.05)
          border.width: 1
          border.color: Qt.rgba(Color.popups.border.r, Color.popups.border.g, Color.popups.border.b, 0.6)

          Column {
            id: monCol
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            anchors.margins: Style.space(8)
            spacing: Style.space(6)

            RowLayout {
              width: parent.width
              spacing: Style.space(6)
              Text {
                textFormat: Text.PlainText
                Layout.fillWidth: true
                text: root.tr("monitorsTitle")
                color: Qt.darker(Color.popups.text, 1.2)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }
              Chip {
                label: root.tr("monSurf_" + root.monitorSurface)
                active: root.monitorSurface === "clear"
                onClicked: root.cycleMonitorSurface()
              }
              Chip {
                label: "#"
                active: root.monitorLabels
                onClicked: root.setPref("monitorLabels", !root.monitorLabels)
              }
            }

            Flow {
              width: parent.width
              spacing: Style.space(6)
              Repeater {
                model: root.monitorModes
                delegate: Chip {
                  required property string modelData
                  required property int index
                  label: root.tr("mon_" + modelData)
                  active: root.openMonitors.indexOf(modelData) >= 0
                  focused: root.monitorsDrawerOpen && index === root.selMonIdx
                  onClicked: { root.selMonIdx = index; root.toggleMonitor(modelData) }
                }
              }
            }
          }
        }

        // Persistent update banner: visible across all tabs whenever a newer
        // semver release is available on main (no dismiss button until updated).
        Rectangle {
          id: updateBanner
          visible: root.updateAvailable && root.checkUpdates && !root.prefsOpen
          Layout.fillWidth: true
          implicitHeight: updateRow.implicitHeight + Style.space(14)
          color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.16)
          border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.6)
          border.width: 1
          radius: Style.cornerRadius - 2

          RowLayout {
            id: updateRow
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            anchors.leftMargin: Style.space(10)
            anchors.rightMargin: Style.space(10)
            spacing: Style.space(8)

            Text {
              textFormat: Text.PlainText
              text: "\uF019"
              color: Color.accent
              font.family: root.iconFont
              font.pixelSize: Style.font.subtitle
            }

            Column {
              Layout.fillWidth: true
              spacing: 2
              Text {
                textFormat: Text.PlainText
                width: parent.width
                text: root.trFmt("updateBanner", root.updateLatest, root.updateCurrent)
                color: Color.popups.text
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
                wrapMode: Text.WordWrap
              }
              Text {
                textFormat: Text.PlainText
                width: parent.width
                visible: !root.canOmarchyUpdate
                text: root.tr("updateManualHint")
                color: root.dimText(0.75)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption - 1
                wrapMode: Text.WordWrap
              }
              Text {
                textFormat: Text.PlainText
                width: parent.width
                visible: root.updateError !== "" && !root.updateRunning
                text: root.trFmt("updateFailed", root.updateError)
                color: Color.urgent
                font.family: Style.font.family
                font.pixelSize: Style.font.caption - 1
                wrapMode: Text.WordWrap
              }
            }

            Rectangle {
              id: updateActionBtn
              visible: root.canOmarchyUpdate
              readonly property int padX: Math.round(Style.space(8))
              implicitWidth: Math.ceil(updateActionLbl.implicitWidth) + padX * 2
              implicitHeight: 26
              radius: 6
              opacity: root.updateRunning ? 0.65 : 1.0
              color: updateActionMa.containsMouse && !root.updateRunning
                     ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.92)
                     : Color.accent
              Text {
                id: updateActionLbl
                textFormat: Text.PlainText
                x: updateActionBtn.padX
                width: Math.max(0, updateActionBtn.width - updateActionBtn.padX * 2)
                y: typo.capY(updateActionBtn.height, updateActionLbl)
                horizontalAlignment: Text.AlignHCenter
                text: root.updateRunning ? root.tr("updateUpdating") : root.tr("updateBtn")
                color: Color.popups.background
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }
              MouseArea {
                id: updateActionMa
                anchors.fill: parent
                enabled: !root.updateRunning
                hoverEnabled: true
                cursorShape: root.updateRunning ? Qt.BusyCursor : Qt.PointingHandCursor
                onClicked: root.runPluginUpdate()
              }
            }
          }
        }

        // Unified Memory + Live Governor HUD: fixed height (no layout jumps
        // under the cursor on 2s polls), stacked apps | cache | free bar,
        // and one scannable status line with full telemetry on hover.
        ColumnLayout {
          visible: root.activeTab === "processes" && !root.prefsOpen
          Layout.fillWidth: true
          Layout.fillHeight: false
          spacing: Style.space(6)
          z: 4
          RowLayout {
            Layout.fillWidth: true
            Layout.fillHeight: false
            spacing: Style.space(8)
            Text {
              textFormat: Text.PlainText
              Layout.alignment: Qt.AlignBaseline
              text: "RAM " + root.memUsedPct + "%"
              color: root.usageColor(root.memUsedPct)
              font.family: Style.font.family
              font.pixelSize: Style.font.body
              font.bold: true
            }
            Text {
              textFormat: Text.PlainText
              Layout.alignment: Qt.AlignBaseline
              text: root.fmtMem(root.memTotalMb - root.memAvailMb) + " / " + root.fmtMem(root.memTotalMb)
                    + (root.compSavedMb() < 64 && root.swapUsedMb > 50 && root.swapDiskUsedMb < 64
                       ? "  ·  Swap " + root.fmtMem(root.swapUsedMb) : "")
              color: root.dimText(0.72)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
            }
            Text {
              textFormat: Text.PlainText
              Layout.alignment: Qt.AlignBaseline
              visible: root.compSavedMb() >= 64
              text: "·  " + root.trFmt("memSaved", root.fmtMem(root.compSavedMb()), root.compRatio().toFixed(1))
              color: Color.accent
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
            }
            Text {
              textFormat: Text.PlainText
              Layout.alignment: Qt.AlignBaseline
              visible: root.swapDiskUsedMb >= 64
              text: "·  " + root.trFmt("memOnDisk", root.fmtMem(root.swapDiskUsedMb))
              color: Color.warning
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
              elide: Text.ElideRight
              Layout.fillWidth: true
            }
            Item { visible: root.swapDiskUsedMb < 64; Layout.fillWidth: true; height: 1 }
            Pill {
              Layout.alignment: Qt.AlignVCenter
              visible: root.frozenCount > 0
              label: root.frozenCount + " " + root.tr("paused")
            }
            Pill {
              Layout.alignment: Qt.AlignVCenter
              visible: root.engineKind === "python"
              tint: root.dimText(0.7)
              label: root.tr("engineLightTag")
            }
            Pill {
              Layout.alignment: Qt.AlignVCenter
              visible: root.freeRamToast !== ""
              tint: root.freeRamToastError ? Color.urgent : Color.accent
              label: root.freeRamToast
            }
            Chip {
              Layout.alignment: Qt.AlignVCenter
              label: freeRamProc.running ? "…" : root.tr("freeRam")
              active: freeRamProc.running
              onClicked: root.freeRam()
            }
          }

          // Stacked 8px bar: active apps/anon | clean file/.text cache | free.
          Rectangle {
            id: ramBar
            Layout.fillWidth: true
            Layout.preferredHeight: 8
            implicitHeight: 8
            radius: 4
            clip: true
            color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.12)
            readonly property real usedFrac: root.memTotalMb > 0
                                             ? Math.max(0, Math.min(1, (root.memTotalMb - root.memAvailMb) / root.memTotalMb))
                                             : Math.max(0, Math.min(1, root.memUsedPct / 100))
            readonly property real compFrac: (root.memTotalMb > 0 && root.compStats && root.compStats.used_mb > 0)
                                             ? Math.max(0, Math.min(usedFrac, root.compStats.used_mb / root.memTotalMb))
                                             : 0
            readonly property real cacheFrac: root.memTotalMb > 0
                                              ? Math.max(0, Math.min(1 - usedFrac, root.memFileCacheMb / root.memTotalMb))
                                              : 0
            Rectangle {
              id: ramUsedSeg
              x: 0
              width: parent.width * ramBar.usedFrac
              height: parent.height
              radius: 4
              color: root.usageColor(root.memUsedPct)
              Behavior on width {
                enabled: root.smoothGraphs && root.popupOpen
                NumberAnimation { duration: 260; easing.type: Easing.OutCubic }
              }
              Behavior on color {
                enabled: root.smoothGraphs && root.popupOpen
                ColorAnimation { duration: 240; easing.type: Easing.OutCubic }
              }
              // Compressed RAM pool slice (zram/zswap physical footprint inside used RAM).
              Rectangle {
                visible: ramBar.compFrac > 0.01
                anchors.right: parent.right
                width: Math.min(parent.width, ramBar.width * ramBar.compFrac)
                height: parent.height
                radius: 3
                color: Qt.rgba(Color.popups.background.r, Color.popups.background.g, Color.popups.background.b, 0.34)
                Behavior on width {
                  enabled: root.smoothGraphs && root.popupOpen
                  NumberAnimation { duration: 260; easing.type: Easing.OutCubic }
                }
              }
            }
            Rectangle {
              visible: ramBar.cacheFrac > 0.005
              x: ramUsedSeg.width + 1
              width: Math.max(0, parent.width * ramBar.cacheFrac - 1)
              height: parent.height
              radius: 2
              color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.28)
              Behavior on width {
                enabled: root.smoothGraphs && root.popupOpen
                NumberAnimation { duration: 260; easing.type: Easing.OutCubic }
              }
            }
          }

          // Single fixed-height governor status strip (no Flow wrap, no
          // implicitHeight=0 cache bug, hover reveals full PSI/target detail).
          Rectangle {
            id: govHud
            visible: !root.prefsOpen && root.memTotalMb > 0
            Layout.fillWidth: true
            implicitHeight: 24
            Layout.preferredHeight: 24
            readonly property bool acting: root.govLimited.length > 0 || root.govNapped.length > 0
                                           || root.govFilecacheGuard || root.govCpuBusy
                                           || root.govFrameGuardActive || root.govFocusBoostActive
                                           || root.govIoQosCount > 0
                                           || root.governorLevel !== "calm" || root.govNudge !== null
            radius: Style.cornerRadius - 2
            color: acting
                   ? Qt.rgba(root.govTint.r, root.govTint.g, root.govTint.b, 0.10)
                   : "transparent"
            border.color: acting
                          ? Qt.rgba(root.govTint.r, root.govTint.g, root.govTint.b, 0.32)
                          : "transparent"
            border.width: acting ? 1 : 0

            RowLayout {
              anchors.fill: parent
              anchors.leftMargin: govHud.acting ? Style.space(8) : 2
              anchors.rightMargin: govHud.acting ? Style.space(8) : 2
              spacing: Style.space(6)

              Rectangle {
                Layout.alignment: Qt.AlignVCenter
                Layout.preferredWidth: 7
                Layout.preferredHeight: 7
                radius: 3.5
                color: root.govTint
              }
              Text {
                textFormat: Text.PlainText
                Layout.alignment: Qt.AlignVCenter
                text: (!root.govEnabled || root.governorProfile === "off")
                      ? root.tr("govLevel_off")
                      : root.tr("govLevel_" + root.governorLevel) + " · " + root.tr("gov_" + root.governorProfile)
                color: root.govTint
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }
              Text {
                textFormat: Text.PlainText
                Layout.alignment: Qt.AlignVCenter
                Layout.fillWidth: true
                text: root.govStatusSummary()
                color: root.dimText(govHud.acting ? 0.88 : 0.65)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                elide: Text.ElideRight
              }
              Rectangle {
                id: nudgeActionBtn
                Layout.alignment: Qt.AlignVCenter
                visible: root.govNudge !== null && root.govNudgeAppObj() !== null
                readonly property var targetApp: root.govNudgeAppObj()
                readonly property int padX: 6
                implicitWidth: Math.ceil(nudgeLbl.implicitWidth) + padX * 2
                implicitHeight: Math.max(17, Math.round(nudgeLbl.font.pixelSize * 1.75))
                radius: 3
                color: nudgeMa.containsMouse
                       ? Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.28)
                       : Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.14)
                border.color: Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.55)
                border.width: 1
                z: 2
                Text {
                  id: nudgeLbl
                  textFormat: Text.PlainText
                  x: nudgeActionBtn.padX
                  width: Math.max(0, nudgeActionBtn.width - nudgeActionBtn.padX * 2)
                  y: typo.capY(nudgeActionBtn.height, nudgeLbl)
                  horizontalAlignment: Text.AlignHCenter
                  text: nudgeActionBtn.targetApp ? root.trFmt("nudgePause", nudgeActionBtn.targetApp.name) : ""
                  color: Color.warning
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption - 1
                  font.bold: true
                }
                MouseArea {
                  id: nudgeMa
                  anchors.fill: parent
                  hoverEnabled: true
                  cursorShape: Qt.PointingHandCursor
                  onClicked: {
                    if (nudgeActionBtn.targetApp) root.action("freeze", nudgeActionBtn.targetApp)
                  }
                }
              }
            }
            HoverHandler {
              id: govHudHover
            }
            Rectangle {
              visible: govHudHover.hovered && !nudgeMa.containsMouse
              anchors.left: parent.left
              anchors.top: parent.bottom
              anchors.topMargin: 4
              z: 20
              width: Math.min(govTip.implicitWidth, govHud.width) + 14
              height: govTip.implicitHeight + 10
              radius: 5
              color: Color.popups.background
              border.color: Color.popups.border
              border.width: 1
              Text {
                id: govTip
                textFormat: Text.PlainText
                anchors.centerIn: parent
                width: Math.min(implicitWidth, govHud.width - 14)
                text: root.govHoverDetail()
                color: Color.popups.text
                font.family: Style.font.family
                font.pixelSize: Style.font.caption - 1
                wrapMode: Text.WordWrap
              }
            }
          }
        }

        // Engine banner: the full engine was wanted but did not build. The
        // light engine keeps everything working; say so, with the reason.
        Rectangle {
          visible: root.engineState === "failed" && !root.lightChosen && !root.prefsOpen
          Layout.fillWidth: true
          implicitHeight: engineCol.implicitHeight + Style.space(16)
          color: Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.12)
          border.color: Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.5)
          border.width: 1
          radius: Style.cornerRadius - 2

          Column {
            id: engineCol
            width: parent.width - Style.space(16)
            anchors.centerIn: parent
            spacing: Style.space(4)

            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: root.tr("engineFailed")
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }
            Text {
              textFormat: Text.PlainText
              width: parent.width
              visible: root.engineError !== ""
              text: root.engineError
              color: root.dimText(0.6)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption - 1
              wrapMode: Text.WrapAnywhere
              maximumLineCount: 8
              elide: Text.ElideRight
            }
            Button {
              iconText: root.tr("engineRetry")
              bordered: true
              onClicked: root.buildEngine()
            }
          }
        }

        // zswap warning banner: compression off = squeezed RAM goes to disk.
        // Not shown when swap is zram-backed (Omarchy stock): RAM compression
        // already happens there by design.
        Rectangle {
          id: zswapBanner
          visible: !root.zswapEnabled && !root.zramBacked
          Layout.fillWidth: true
          implicitHeight: bannerCol.implicitHeight + Style.space(16)
          color: Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.12)
          border.color: Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.5)
          border.width: 1
          radius: Style.cornerRadius - 2

          Column {
            id: bannerCol
            width: parent.width - Style.space(16)
            anchors.centerIn: parent
            spacing: Style.space(4)

            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: root.zswapAvailable ? root.tr("zswapWarn") : root.tr("zswapNoKernel")
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }
            Text {
              textFormat: Text.PlainText
              width: parent.width
              visible: root.zswapAvailable
              text: root.tr("zswapHow")
              color: Qt.darker(Color.popups.text, 1.5)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption - 1
              wrapMode: Text.WordWrap
            }
          }
        }

        // --- preferences panel (gear): 5 compact tabbed pages -------------
        // Pinned sub-tab bar stays stationary while each page fits without
        // scrolling (Flickable stays as a safety net for long locales/logs).
        Seg {
          id: prefsTabBar
          visible: root.prefsOpen
          Layout.fillWidth: true
          fill: true
          tabBar: true
          current: root.prefsTab
          options: [
            { key: "general",   label: root.tr("prefsTabGeneral") },
            { key: "memory",    label: root.tr("prefsTabMemory") },
            { key: "lab",       label: root.tr("prefsTabLab") },
            { key: "hyprland",  label: "Hyprland" },
            { key: "changelog", label: root.tr("prefsTabChangelog") }
          ]
          onPicked: function(k) { root.prefsTab = k; prefsFlick.contentY = 0 }
        }

        Flickable {
          id: prefsFlick
          visible: root.prefsOpen
          Layout.fillWidth: true
          Layout.fillHeight: true
          clip: true
          contentWidth: width
          contentHeight: prefsCol.implicitHeight
          interactive: contentHeight > height
          boundsBehavior: Flickable.StopAtBounds
          flickableDirection: Flickable.VerticalFlick

          Column {
            id: prefsCol
            width: prefsFlick.width - (prefsFlick.contentHeight > prefsFlick.height + 1 ? 12 : 0)
            spacing: Style.space(8)

            // === TAB 1: GENERAL ===========================================
            Column {
              visible: root.prefsTab === "general"
              width: parent.width
              spacing: Style.space(8)

              PrefCard {
                PrefRow {
                  title: root.tr("engineLabel")
                  boldTitle: true
                  Seg {
                    current: root.engineFull ? "full" : "light"
                    options: [
                      { key: "light", label: root.tr("engineLightName") },
                      { key: "full",  label: root.tr("engineFullName") }
                    ]
                    onPicked: function(k) { root.chooseEngine(k === "light") }
                  }
                }
                Text {
                  textFormat: Text.PlainText
                  width: parent.width
                  text: root.engineFull ? root.tr("engineFullNote")
                        : root.lightChosen ? root.tr("engineLightNote")
                        : root.engineState === "checking" ? root.tr("engineBuilding")
                        : root.engineState === "nocargo" ? root.tr("engineNoCargo")
                        : root.tr("engineFailed")
                  color: root.dimText(0.62)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption - 1
                  wrapMode: Text.WordWrap
                }
                Rectangle {
                  width: parent.width
                  height: 1
                  color: root.dimText(0.10)
                }
                PrefRow {
                  title: root.tr("prefsCheckUpdates")
                  desc: (root.updateError !== "" && !root.updateRunning)
                        ? root.trFmt("updateFailed", root.updateError)
                        : (root.updateChecking
                           ? root.tr("prefsChecking")
                           : (root.updateAvailable
                              ? root.trFmt("prefsUpdateReady", root.updateLatest)
                              : (root.updateCurrent !== ""
                                 ? root.trFmt("prefsUpToDate", root.updateCurrent)
                                 : "")))
                  descColor: (root.updateError !== "" && !root.updateRunning)
                             ? Color.urgent
                             : (root.updateAvailable ? Color.accent : root.dimText(0.60))
                  Chip {
                    visible: root.updateAvailable && root.canOmarchyUpdate
                    label: root.updateRunning ? root.tr("updateUpdating") : root.tr("updateBtn")
                    active: true
                    enabled: !root.updateRunning
                    opacity: enabled ? 1.0 : 0.5
                    onClicked: root.runPluginUpdate()
                  }
                  Chip {
                    visible: !root.updateAvailable || !root.canOmarchyUpdate
                    label: root.tr("prefsCheckNow")
                    enabled: !root.updateChecking
                    opacity: enabled ? 1.0 : 0.5
                    onClicked: root.runUpdateCheck(true)
                  }
                  PrefSwitch {
                    checked: root.checkUpdates
                    onToggled: {
                      var next = !root.checkUpdates
                      root.setPref("checkUpdates", next)
                      if (next) root.runUpdateCheck(false)
                    }
                  }
                }
              }

              PrefCard {
                title: root.tr("prefsSecDisplay")
                PrefRow {
                  title: root.tr("prefsBarMode")
                  Seg {
                    current: root.barMode
                    options: [
                      { key: "off",     label: root.tr("bar_off") },
                      { key: "numbers", label: root.tr("bar_numbers") },
                      { key: "graph",   label: root.tr("bar_graph") }
                    ]
                    onPicked: function(k) { root.setPref("barMode", k) }
                  }
                }
                PrefRow {
                  title: root.tr("prefsGraphStyle")
                  Seg {
                    current: root.graphStyle
                    options: [
                      { key: "clean",  label: root.tr("gstyle_clean") },
                      { key: "border", label: root.tr("gstyle_border") },
                      { key: "fill",   label: root.tr("gstyle_fill") },
                      { key: "both",   label: root.tr("gstyle_both") }
                    ]
                    onPicked: function(k) { root.setPref("graphStyle", k) }
                  }
                }
                PrefRow {
                  title: root.tr("prefsSpark")
                  PrefSwitch {
                    checked: root.pref("sparklines", false) === true
                    onToggled: root.setPref("sparklines", !root.pref("sparklines", false))
                  }
                }
                PrefRow {
                  title: root.tr("prefsSmoothGraphs")
                  PrefSwitch {
                    checked: root.smoothGraphs
                    onToggled: root.setPref("smoothGraphs", !root.smoothGraphs)
                  }
                }
                PrefRow {
                  title: root.tr("prefsAutoOpen")
                  PrefSwitch {
                    checked: root.pref("autoOpenOnPressure", false) === true
                    onToggled: root.setPref("autoOpenOnPressure", root.pref("autoOpenOnPressure", false) !== true)
                  }
                }
              }

              RowLayout {
                width: parent.width
                Item { Layout.fillWidth: true; height: 1 }
                Chip {
                  label: root.tr("prefsRefresh")
                  onClicked: root.refresh()
                }
              }
            }

            // === TAB 2: MEMORY ============================================
            Column {
              visible: root.prefsTab === "memory"
              width: parent.width
              spacing: Style.space(8)

              PrefCard {
                PrefRow {
                  title: root.tr("prefsWatchdog")
                  boldTitle: true
                  PrefSwitch {
                    checked: root.pref("watchdog", true) === true
                    onToggled: root.setPref("watchdog", !root.pref("watchdog", true))
                  }
                }
                PrefRow {
                  id: ramStepRow
                  property int v: root.pref("watchMaxRam", root.defaultMaxRam)
                  opacity: root.pref("watchdog", true) ? 1.0 : 0.5
                  title: root.tr("prefsRam")
                  desc: root.memTotalMb > 0 ? ("RAM " + root.memUsedPct + "%") : ""
                  descColor: root.usageColor(root.memUsedPct)
                  Stepper {
                    valueText: ramStepRow.v + "%"
                    canDec: ramStepRow.v > 50
                    canInc: ramStepRow.v < 99
                    onDecremented: if (ramStepRow.v > 50) root.setPref("watchMaxRam", ramStepRow.v - 1)
                    onIncremented: if (ramStepRow.v < 99) root.setPref("watchMaxRam", ramStepRow.v + 1)
                  }
                }
                PrefRow {
                  id: cpuStepRow
                  property int v: root.pref("watchMaxCpu", 0)
                  opacity: root.pref("watchdog", true) ? 1.0 : 0.5
                  title: root.tr("prefsCpu")
                  desc: "CPU " + Math.round(root.cpuNow) + "%"
                  descColor: root.dimText(0.60)
                  Stepper {
                    valueText: cpuStepRow.v === 0 ? root.tr("prefsOff") : (cpuStepRow.v + "%")
                    canDec: cpuStepRow.v > 0
                    canInc: cpuStepRow.v < 99
                    onDecremented: if (cpuStepRow.v > 0) root.setPref("watchMaxCpu", cpuStepRow.v <= 55 ? 0 : cpuStepRow.v - 5)
                    onIncremented: if (cpuStepRow.v < 99) root.setPref("watchMaxCpu", cpuStepRow.v === 0 ? 50 : cpuStepRow.v + 5)
                  }
                }
                Text {
                  textFormat: Text.PlainText
                  width: parent.width
                  text: root.tr("prefsHint")
                  color: root.dimText(0.55)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption - 1
                  wrapMode: Text.WordWrap
                }
              }

              PrefCard {
                title: root.tr("prefsSecGovernor")
                Text {
                  textFormat: Text.PlainText
                  width: parent.width
                  text: root.tr("prefsGovProfile")
                  color: Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  wrapMode: Text.WordWrap
                }
                Seg {
                  width: parent.width
                  fill: true
                  current: root.governorProfile
                  options: [
                    { key: "auto",         label: root.tr("gov_auto") },
                    { key: "proactive",    label: root.tr("gov_proactive") },
                    { key: "conservative", label: root.tr("gov_conservative") },
                    { key: "off",          label: root.tr("gov_off") }
                  ]
                  onPicked: function(k) { root.setPref("governorProfile", k) }
                }
                PrefRow {
                  visible: root.governorProfile !== "off"
                  title: root.tr("prefsGovReclaim")
                  PrefSwitch {
                    checked: root.govReclaim
                    onToggled: root.setPref("govReclaim", !root.govReclaim)
                  }
                }
                PrefRow {
                  visible: root.governorProfile !== "off"
                  title: root.tr("prefsGovAppNap")
                  PrefSwitch {
                    checked: root.govAppNap
                    onToggled: root.setPref("govAppNap", !root.govAppNap)
                  }
                }
                PrefRow {
                  visible: root.governorProfile !== "off"
                  title: root.tr("prefsGovSessionBoost")
                  Seg {
                    current: root.govSessionBoost
                    options: [
                      { key: "auto", label: root.tr("boost_auto") },
                      { key: "on",   label: root.tr("boost_on") },
                      { key: "off",  label: root.tr("boost_off") }
                    ]
                    onPicked: function(k) { root.setPref("govSessionBoost", k) }
                  }
                }
              }
            }

            // === TAB 3: PERFORMANCE LAB ===================================
            Column {
              visible: root.prefsTab === "lab"
              width: parent.width
              spacing: Style.space(8)

              PrefCard {
                id: disableOptsCard
                accentTitle: root.disableOptimizations
                title: root.disableOptimizations ? root.tr("disableOptimizationsActive") : ""

                ToggleRow {
                  title: root.tr("disableOptimizationsTitle")
                  desc: root.tr("disableOptimizationsDesc")
                  checked: root.disableOptimizations
                  onToggled: root.toggleDisableOptimizations()
                }

                // Inline OS-patch suspend / restore status & 1-click button
                RowLayout {
                  visible: (root.disableOptimizations && (root.sysInstalledCount > 0 || root.closedXrayState === "on" || root.sysSuspendedCount > 0))
                           || (!root.disableOptimizations && root.sysSuspendedCount > 0)
                  width: parent.width
                  spacing: Style.space(6)
                  Text {
                    textFormat: Text.PlainText
                    Layout.fillWidth: true
                    wrapMode: Text.WordWrap
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption - 1
                    color: (!root.disableOptimizations && root.sysSuspendedCount > 0)
                           ? Color.accent
                           : (root.sysInstalledCount > 0 || root.closedXrayState === "on")
                             ? Color.warning : root.dimText(0.75)
                    text: (!root.disableOptimizations && root.sysSuspendedCount > 0)
                          ? root.trFmt("disableOptsRestorePending", root.sysSuspendedCount)
                          : (root.sysInstalledCount > 0 || root.closedXrayState === "on")
                            ? root.trFmt("disableOptsOsStillActive", root.sysInstalledCount + (root.closedXrayState === "on" ? 1 : 0))
                            : root.trFmt("disableOptsOsSuspended", root.sysSuspendedCount)
                  }
                  Rectangle {
                    visible: (root.disableOptimizations && (root.sysInstalledCount > 0 || root.closedXrayState === "on"))
                             || (!root.disableOptimizations && root.sysSuspendedCount > 0)
                    implicitWidth: osToggleLbl.implicitWidth + 14
                    implicitHeight: 22
                    radius: 4
                    color: osToggleMa.containsMouse
                           ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.25)
                           : Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.14)
                    border.width: 1
                    border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.50)
                    Text {
                      id: osToggleLbl
                      textFormat: Text.PlainText
                      anchors.centerIn: parent
                      text: root.disableOptimizations ? root.tr("disableOptsSuspendBtn") : root.tr("disableOptsRestoreBtn")
                      color: Color.popups.text
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption - 1
                      font.bold: true
                    }
                    MouseArea {
                      id: osToggleMa
                      anchors.fill: parent
                      hoverEnabled: true
                      cursorShape: Qt.PointingHandCursor
                      onClicked: root.runOsSetup(root.disableOptimizations ? "suspend" : "restore")
                    }
                  }
                }
              }

              PrefCard {
                id: perfLabCard
                title: root.tr("perfLabTitle")
                hint: root.tr("perfLabHint")
                accentTitle: true
                opacity: root.disableOptimizations ? 0.45 : 1.0
                enabled: !root.disableOptimizations

                ToggleRow {
                  title: root.tr("prefsGovIoQos")
                  desc: (root.govRootIoSched !== "" && root.govRootIoSched !== "bfq" && root.govRootIoSched !== "mq-deadline")
                        ? root.trFmt("prefsGovIoQosInactive", root.govRootIoSched)
                        : root.tr("prefsGovIoQosDesc")
                  checked: root.govIoQos
                  onToggled: root.setPref("govIoQos", !root.govIoQos)
                }

                ToggleRow {
                  title: root.tr("prefsGovTimerslack")
                  desc: root.tr("prefsGovTimerslackDesc")
                  checked: root.govTimerslack
                  onToggled: root.setPref("govTimerslack", !root.govTimerslack)
                }

                ToggleRow {
                  title: root.tr("prefsGovFrameGuard")
                  desc: root.tr("prefsGovFrameGuardDesc")
                  checked: root.govFrameGuard
                  onToggled: root.setPref("govFrameGuard", !root.govFrameGuard)
                }

                ToggleRow {
                  title: root.tr("prefsGovFocusBoost")
                  desc: root.govSchedExt
                        ? root.trFmt("probeDeferScx", root.govSchedExtOps !== "" ? root.govSchedExtOps : "sched_ext")
                        : (root.sysPatchesLoaded && root.sysCpuState === "missing"
                           ? root.trFmt("probeNeedsCpuDropin", "+cpu")
                           : root.tr("prefsGovFocusBoostDesc"))
                  checked: root.govFocusBoost
                  onToggled: root.setPref("govFocusBoost", !root.govFocusBoost)
                }

                Rectangle {
                  width: parent.width
                  height: 1
                  color: root.dimText(0.10)
                }

                // Compact Runtime Stack status strip showing live badges: auto-sizes
                // cleanly via Column so CPU and I/O rows never overlap at any font size.
                Rectangle {
                  id: runtimeStackStrip
                  width: parent.width
                  implicitHeight: stackCol.implicitHeight + 8
                  height: implicitHeight
                  radius: Math.max(0, Style.cornerRadius - 4)
                  clip: true
                  color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.05)
                  readonly property bool hasIoBadge: root.govIoQosCount > 0 || root.govRootIoSched !== ""
                  readonly property bool hasAnyBadge: root.govSchedExt || hasIoBadge
                                                      || root.govFrameGuardActive
                                                      || root.govFocusBoostActive || root.govBtrfsRoot
                  readonly property real pillCap: Math.max(48, (width - Style.space(12)) * 0.42)

                  Column {
                    id: stackCol
                    x: Style.space(6)
                    y: 4
                    width: parent.width - Style.space(12)
                    spacing: 4

                    RowLayout {
                      id: cpuStackRow
                      width: parent.width
                      spacing: Style.space(4)

                      Text {
                        textFormat: Text.PlainText
                        Layout.alignment: Qt.AlignVCenter
                        text: root.tr("perfLabStack")
                        color: root.dimText(0.60)
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption - 1
                        font.bold: true
                      }
                      Pill {
                        Layout.alignment: Qt.AlignVCenter
                        visible: root.govSchedExt
                        label: root.govSchedExtOps !== "" ? ("scx: " + root.govSchedExtOps) : "sched_ext"
                        tint: Color.accent
                        Layout.maximumWidth: runtimeStackStrip.pillCap
                      }
                      Pill {
                        Layout.alignment: Qt.AlignVCenter
                        visible: root.govFrameGuardActive
                        label: root.govFrameGuardReason !== ""
                               ? root.trFmt("stackFrameGuardReason", root.govFrameGuardReason)
                               : root.tr("stackFrameGuard")
                        tint: Color.warning
                        Layout.maximumWidth: runtimeStackStrip.pillCap
                      }
                      Pill {
                        Layout.alignment: Qt.AlignVCenter
                        visible: root.govFocusBoostActive
                        label: root.tr("stackBoost")
                        tint: Color.accent
                      }
                      Pill {
                        Layout.alignment: Qt.AlignVCenter
                        visible: root.govBtrfsRoot
                        label: "btrfs"
                        tint: root.dimText(0.75)
                      }
                      Text {
                        Layout.alignment: Qt.AlignVCenter
                        visible: !runtimeStackStrip.hasAnyBadge
                        textFormat: Text.PlainText
                        text: root.tr("perfLabStackIdle")
                        color: root.dimText(0.50)
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption - 1
                        elide: Text.ElideRight
                        Layout.fillWidth: true
                      }
                      Item {
                        visible: runtimeStackStrip.hasAnyBadge
                        Layout.fillWidth: true
                        height: 1
                      }
                      Text {
                        Layout.alignment: Qt.AlignVCenter
                        visible: root.govIoPsiSome10 >= 0.5
                        textFormat: Text.PlainText
                        text: "I/O PSI " + root.govIoPsiSome10.toFixed(1)
                        color: root.govIoPsiSome10 >= 10.0 ? Color.warning : root.dimText(0.58)
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption - 1
                      }
                    }

                    RowLayout {
                      id: ioStackRow
                      visible: runtimeStackStrip.hasIoBadge
                      width: parent.width
                      spacing: Style.space(4)

                      Text {
                        textFormat: Text.PlainText
                        Layout.alignment: Qt.AlignVCenter
                        text: root.tr("perfLabStackIo")
                        color: root.dimText(0.60)
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption - 1
                        font.bold: true
                      }
                      Pill {
                        Layout.alignment: Qt.AlignVCenter
                        visible: root.govRootIoSched !== ""
                        label: "io: " + root.govRootIoSched
                        tint: root.dimText(0.75)
                        Layout.maximumWidth: runtimeStackStrip.pillCap
                      }
                      Pill {
                        Layout.alignment: Qt.AlignVCenter
                        visible: root.govIoQosCount > 0
                        label: root.trFmt("stackIoQos", root.govIoQosCount)
                        tint: root.govIoPsiSome10 >= 10.0 ? Color.warning : Color.accent
                      }
                      Item {
                        Layout.fillWidth: true
                        height: 1
                      }
                    }
                  }
                }
              }

              // Optional upstream-merged drop-ins (+cpu #22607, +nice #23096)
              // installable and reversible directly from the plugin (no curl|sh).
              // Deterministic rootless Hardware Check & Auto-Configure card
              PrefCard {
                id: probeCard
                title: root.tr("probeTitle")
                hint: root.tr("probeHint")
                accentTitle: true

                PrefRow {
                  title: root.probeRunning
                         ? root.tr("probeRunning")
                         : (root.probeOpen && root.probeHw
                            ? root.trFmt("probeSummaryLine",
                                         Math.max(1, Math.round((root.probeHw.mem_total_mb || 0) / 1024)),
                                         root.probeHw.p_cores
                                           ? (root.probeHw.p_cores + "P/" + root.probeHw.logical_cpus + "C")
                                           : (root.probeHw.logical_cpus + "C"),
                                         root.probeHw.gpu_driver || "gpu",
                                         root.probeHw.root_io_sched || "?")
                            : root.tr("probePrompt"))
                  Chip {
                    visible: root.probeUndoPairs && root.probeUndoPairs.length > 0
                    label: root.tr("probeUndo")
                    onClicked: root.undoHardwareProbe()
                  }
                  Chip {
                    label: root.probeRunning ? "..." : (root.probeOpen ? root.tr("probeRecheck") : root.tr("probeCheck"))
                    active: !root.probeOpen
                    onClicked: root.runHardwareProbe()
                  }
                }

                Flow {
                  visible: root.probeOpen && root.probeHw !== null
                  width: parent.width
                  spacing: Style.space(4)
                  Pill {
                    visible: root.probeHw && root.probeHw.zram_mb > 0
                    label: "zram" + (root.probeHw && root.probeHw.zram_algo ? (" " + root.probeHw.zram_algo) : "")
                    tint: Color.accent
                  }
                  Pill {
                    visible: root.probeHw && root.probeHw.root_rotational === true
                    label: "HDD"
                    tint: Color.warning
                  }
                  Pill {
                    visible: root.probeHw && root.probeHw.sched_ext_ops
                    label: "scx: " + (root.probeHw && root.probeHw.sched_ext_ops ? root.probeHw.sched_ext_ops : "")
                    tint: Color.accent
                  }
                  Pill {
                    visible: root.probeCaps && root.probeCaps.timerslack === true
                    label: "✓ timerslack"
                    tint: root.dimText(0.75)
                  }
                  Pill {
                    visible: root.probeCaps && root.probeCaps.uclamp === true
                    label: "✓ uclamp"
                    tint: root.dimText(0.75)
                  }
                  Pill {
                    visible: root.probeCaps && root.probeCaps.nice_20 === true
                    label: "✓ nice 20"
                    tint: root.dimText(0.75)
                  }
                }

                Column {
                  visible: root.probeOpen && root.probeRows.length > 0
                  width: parent.width
                  spacing: Style.space(4)

                  Repeater {
                    model: root.probeRows
                    delegate: Rectangle {
                      required property var modelData
                      required property int index
                      // Rows that already match stay folded unless asked for.
                      visible: modelData.differs || root.probeShowMatching
                      width: parent ? parent.width : 0
                      implicitHeight: pRowCol.implicitHeight + 8
                      height: visible ? implicitHeight : 0
                      radius: Math.max(0, Style.cornerRadius - 4)
                      color: modelData.differs && modelData.selected
                             ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.10)
                             : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.04)
                      border.width: modelData.differs && modelData.selected ? 1 : 0
                      border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.35)

                      Column {
                        id: pRowCol
                        x: Style.space(6)
                        y: 4
                        width: parent.width - Style.space(12)
                        spacing: 2

                        RowLayout {
                          width: parent.width
                          spacing: Style.space(4)
                          Text {
                            textFormat: Text.PlainText
                            Layout.fillWidth: true
                            text: (modelData.differs ? (modelData.selected ? "☑ " : "☐ ") : "✓ ")
                                  + root.probeFeatureLabel(modelData.key)
                            color: modelData.differs ? Color.popups.text : root.dimText(0.72)
                            font.family: Style.font.family
                            font.pixelSize: Style.font.caption
                            font.bold: modelData.differs
                            elide: Text.ElideRight
                          }
                          Pill {
                            visible: modelData.differs && modelData.manual
                            label: root.tr("probeManual")
                            tint: Color.warning
                          }
                          Pill {
                            label: modelData.differs
                                   ? (root.probeValText(modelData.key, modelData.current)
                                      + " → " + root.probeValText(modelData.key, modelData.value))
                                   : root.probeValText(modelData.key, modelData.value)
                            tint: modelData.differs
                                  ? Color.accent
                                  : (modelData.status === "unsupported" ? root.dimText(0.55) : Color.accent)
                          }
                        }

                        Text {
                          textFormat: Text.PlainText
                          width: parent.width
                          text: root.probeReasonText(modelData.reason_code, modelData.reason_arg)
                          color: root.dimText(0.60)
                          font.family: Style.font.family
                          font.pixelSize: Style.font.caption - 1
                          wrapMode: Text.WordWrap
                        }
                      }

                      MouseArea {
                        anchors.fill: parent
                        enabled: modelData.differs
                        cursorShape: modelData.differs ? Qt.PointingHandCursor : Qt.ArrowCursor
                        onClicked: root.toggleProbeRow(index)
                      }
                    }
                  }
                }

                PrefRow {
                  visible: root.probeOpen && root.probeMatchingCount > 0
                  title: root.trFmt("probeMatching", root.probeMatchingCount)
                  descColor: root.dimText(0.60)
                  Chip {
                    label: root.probeShowMatching ? root.tr("probeHideMatching") : root.tr("probeShowMatching")
                    onClicked: root.probeShowMatching = !root.probeShowMatching
                  }
                }

                PrefRow {
                  visible: root.probeOpen
                  title: root.probeSelectedCount > 0
                         ? root.trFmt("probeReadyCount", root.probeSelectedCount)
                         : (root.probeMatchingCount === root.probeRows.length ? root.tr("probeAlreadyOptimal") : "")
                  Chip {
                    label: root.tr("probeDismiss")
                    onClicked: root.probeOpen = false
                  }
                  Chip {
                    visible: root.probeSelectedCount > 0
                    label: root.trFmt("probeApply", root.probeSelectedCount)
                    active: true
                    onClicked: root.applyHardwareProbe()
                  }
                }
              }

              // Upstream-merged PR badges: showcases Task Manager improvements
              // that now ship in Omarchy by default, with clickable GitHub PR links.
              PrefCard {
                id: upstreamBadgesCard
                visible: root.sysPatchesLoaded && root.launcherPathSafe
                accentTitle: true
                title: "★ " + root.tr("upstreamCardTitle")
                hint: root.tr("upstreamCardHint")

                Text {
                  textFormat: Text.PlainText
                  width: parent.width
                  text: root.tr("upstreamCardDesc")
                  color: root.dimText(0.68)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption - 1
                  wrapMode: Text.WordWrap
                }

                Column {
                  width: parent.width
                  spacing: Style.space(5)

                  Repeater {
                    model: root.upstreamPrBadges
                    delegate: Rectangle {
                      id: prBadgeRow
                      required property var modelData
                      readonly property bool shipped: modelData.inOmarchy === true
                      readonly property bool activeBackport: !shipped && modelData.state === "active"
                      readonly property bool needsReboot: !shipped && modelData.state === "installed"
                      width: parent ? parent.width : 0
                      implicitHeight: prRowLay.implicitHeight + 10
                      height: implicitHeight
                      radius: Math.max(0, Style.cornerRadius - 4)
                      color: prRowMa.containsMouse
                             ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.13)
                             : (shipped
                                ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.06)
                                : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.03))
                      border.width: 1
                      border.color: prRowMa.containsMouse
                                    ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.45)
                                    : (shipped
                                       ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.22)
                                       : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.10))

                      RowLayout {
                        id: prRowLay
                        x: Style.space(6)
                        y: 5
                        width: parent.width - Style.space(12)
                        spacing: Style.space(6)

                        // Star + clickable PR# pill
                        Rectangle {
                          Layout.alignment: Qt.AlignVCenter
                          implicitWidth: prPillText.implicitWidth + 12
                          implicitHeight: 20
                          radius: 4
                          color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b,
                                         prRowMa.containsMouse ? 0.28 : (prBadgeRow.shipped ? 0.18 : 0.10))
                          border.width: 1
                          border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b,
                                                prBadgeRow.shipped ? 0.55 : 0.28)
                          Text {
                            id: prPillText
                            textFormat: Text.PlainText
                            anchors.centerIn: parent
                            text: "★ #" + modelData.pr + " ↗"
                            color: prBadgeRow.shipped ? Color.accent : Color.popups.text
                            font.family: Style.font.family
                            font.pixelSize: Style.font.caption - 1
                            font.bold: true
                          }
                        }

                        Column {
                          Layout.fillWidth: true
                          Layout.alignment: Qt.AlignVCenter
                          spacing: 1
                          Text {
                            textFormat: Text.PlainText
                            width: parent.width
                            text: root.tr(modelData.titleKey)
                            color: Color.popups.text
                            font.family: Style.font.family
                            font.pixelSize: Style.font.caption
                            font.bold: true
                            elide: Text.ElideRight
                          }
                          Text {
                            textFormat: Text.PlainText
                            width: parent.width
                            text: root.tr(modelData.descKey)
                            color: root.dimText(0.62)
                            font.family: Style.font.family
                            font.pixelSize: Style.font.caption - 1
                            wrapMode: Text.WordWrap
                          }
                        }

                        Pill {
                          Layout.alignment: Qt.AlignVCenter
                          label: prBadgeRow.shipped
                                 ? ("★ " + root.tr("upstreamStateDefault"))
                                 : prBadgeRow.activeBackport
                                   ? ("✓ " + root.tr("upstreamStateBackport"))
                                   : prBadgeRow.needsReboot
                                     ? ("↻ " + root.tr("closedReboot"))
                                     : ("○ " + root.tr("upstreamStateOlder"))
                          tint: (prBadgeRow.shipped || prBadgeRow.activeBackport)
                                ? Color.accent
                                : (prBadgeRow.needsReboot ? Color.warning : root.dimText(0.55))
                        }
                      }

                      MouseArea {
                        id: prRowMa
                        anchors.fill: parent
                        hoverEnabled: true
                        cursorShape: Qt.PointingHandCursor
                        onClicked: Qt.openUrlExternally(modelData.url)
                      }
                    }
                  }
                }

                // Cleanup row: shown ONLY when redundant or retired TM files exist on disk.
                PrefRow {
                  visible: (root.sysLegacyCount + root.sysRedundantCount) > 0
                  title: root.trFmt("upstreamCleanupHint", root.sysLegacyCount + root.sysRedundantCount)
                  Chip {
                    label: root.tr("upstreamCleanupBtn")
                    active: true
                    onClicked: root.runOsSetup("cleanup")
                  }
                }

                // Older Omarchy backport / revert row: hidden completely once Omarchy
                // ships the drop-ins natively and no redundant TM copies remain.
                PrefRow {
                  visible: root.sysMissingCount > 0
                           || (root.sysInstalledCount > 0 && root.sysLegacyCount === 0 && root.sysRedundantCount === 0)
                  title: root.sysMissingCount > 0
                         ? root.trFmt("sysPatchesMissing", root.sysMissingCount)
                         : (root.sysNeedsReboot
                            ? root.tr("sysPatchesReboot")
                            : root.tr("sysPatchesAllActive"))
                  Chip {
                    visible: root.sysInstalledCount > 0
                    label: root.tr("sysPatchesRevert")
                    onClicked: root.runOsSetup("revert")
                  }
                  Chip {
                    visible: root.sysMissingCount > 0
                    label: root.tr("sysPatchesApply")
                    active: true
                    onClicked: root.runOsSetup("apply")
                  }
                }
              }

              // Optional closed-upstream tweaks (#22644 Blur X-Ray / #22832 two-tier
              // zram): completely hidden on machines where neither helps and neither
              // is installed, and shown with Apply/Remove only where genuinely useful.
              PrefCard {
                visible: root.sysPatchesLoaded && root.launcherPathSafe && root.showClosedCard
                title: root.tr("closedTitle")
                hint: root.tr("closedHint")

                Column {
                  width: parent.width
                  spacing: Style.space(3)
                  visible: root.showClosedXray
                  Flow {
                    width: parent.width
                    spacing: Style.space(4)
                    Rectangle {
                      implicitWidth: xrayPrLbl.implicitWidth + 10
                      implicitHeight: 18
                      radius: 4
                      color: Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b,
                                     xrayPrMa.containsMouse ? 0.24 : 0.14)
                      border.width: 1
                      border.color: Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.45)
                      Text {
                        id: xrayPrLbl
                        textFormat: Text.PlainText
                        anchors.centerIn: parent
                        text: root.trFmt("closedBadge", 22644) + " ↗"
                        color: Color.warning
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption - 1
                        font.bold: true
                      }
                      MouseArea {
                        id: xrayPrMa
                        anchors.fill: parent
                        hoverEnabled: true
                        cursorShape: Qt.PointingHandCursor
                        onClicked: Qt.openUrlExternally("https://github.com/omacom/omarchy/pull/22644")
                      }
                    }
                    Pill {
                      visible: root.closedXraySuggest
                      label: root.tr("closedSuggest")
                      tint: Color.accent
                    }
                    Pill {
                      visible: root.closedXrayState === "on"
                      label: "✓ " + root.tr("closedActive")
                      tint: Color.accent
                    }
                  }
                  PrefRow {
                    title: root.tr("closedXray")
                    desc: root.tr("closedXrayDesc")
                    Chip {
                      label: root.closedXrayState === "on" ? root.tr("remove") : root.tr("apply")
                      active: root.closedXrayState !== "on"
                      onClicked: root.configure("xray", root.closedXrayState === "on" ? "remove" : "apply")
                    }
                  }
                }

                Rectangle {
                  visible: root.showClosedXray && root.showClosedZram
                  width: parent.width
                  height: 1
                  color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.10)
                }

                Column {
                  width: parent.width
                  spacing: Style.space(3)
                  visible: root.showClosedZram
                  Flow {
                    width: parent.width
                    spacing: Style.space(4)
                    Rectangle {
                      implicitWidth: zramPrLbl.implicitWidth + 10
                      implicitHeight: 18
                      radius: 4
                      color: Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b,
                                     zramPrMa.containsMouse ? 0.24 : 0.14)
                      border.width: 1
                      border.color: Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.45)
                      Text {
                        id: zramPrLbl
                        textFormat: Text.PlainText
                        anchors.centerIn: parent
                        text: root.trFmt("closedBadge", 22832) + " ↗"
                        color: Color.warning
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption - 1
                        font.bold: true
                      }
                      MouseArea {
                        id: zramPrMa
                        anchors.fill: parent
                        hoverEnabled: true
                        cursorShape: Qt.PointingHandCursor
                        onClicked: Qt.openUrlExternally("https://github.com/omacom/omarchy/pull/22832")
                      }
                    }
                    Pill {
                      visible: root.closedZramSuggest
                      label: root.tr("closedSuggest")
                      tint: Color.accent
                    }
                    Pill {
                      visible: root.closedZramState === "active"
                      label: "✓ " + root.tr("closedActive")
                      tint: Color.accent
                    }
                    Pill {
                      visible: root.closedZramState === "legacy"
                      label: "✓ " + root.tr("closedLegacy")
                      tint: Color.accent
                    }
                    Pill {
                      visible: root.closedZramState === "installed"
                      label: "↻ " + root.tr("closedReboot")
                      tint: Color.warning
                    }
                  }
                  PrefRow {
                    title: root.tr("closedZram")
                    desc: root.closedZramState === "legacy"
                          ? root.tr("closedZramLegacy")
                          : root.trFmt("closedZramDesc", root.closedZramPrimary || "lzo-rle")
                    Chip {
                      visible: ["active", "installed", "legacy"].indexOf(root.closedZramState) >= 0
                      label: root.tr("remove")
                      onClicked: root.runOsSetup("zram-remove")
                    }
                    Chip {
                      visible: (root.closedZramState === "missing" && root.closedZramPrimary !== "zstd")
                               || root.closedZramState === "legacy"
                      label: root.closedZramState === "legacy" ? root.tr("closedMigrate") : root.tr("apply")
                      active: true
                      onClicked: root.runOsSetup("zram-apply")
                    }
                  }
                }
              }
            }

            // === TAB 4: HYPRLAND ==========================================
            Column {
              visible: root.prefsTab === "hyprland"
              width: parent.width
              spacing: Style.space(8)

              PrefCard {
                title: root.tr("prefsSecShortcuts")
                Text {
                  textFormat: Text.PlainText
                  width: parent.width
                  text: root.tr("prefsSnippetHint")
                  color: root.dimText(0.60)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption - 1
                  wrapMode: Text.WordWrap
                }
                PrefRow {
                  title: root.tr("prefsKeybind")
                  Pill {
                    label: "SUPER+SHIFT+T"
                    tint: root.keybindOn ? Color.accent : root.dimText(0.65)
                  }
                  Chip {
                    label: root.keybindOn ? root.tr("remove") : root.tr("apply")
                    active: root.keybindOn
                    onClicked: root.configure("show", root.keybindOn ? "remove" : "apply")
                  }
                }
                PrefRow {
                  visible: root.launcherPathSafe
                  title: root.tr("prefsResetKeybind")
                  Pill {
                    label: "SUPER+CTRL+SHIFT+DEL"
                    tint: root.resetKeybindOn ? Color.urgent : root.dimText(0.65)
                  }
                  Chip {
                    label: root.resetKeybindOn ? root.tr("remove") : root.tr("apply")
                    active: root.resetKeybindOn
                    onClicked: root.configure("reset", root.resetKeybindOn ? "remove" : "apply")
                  }
                }
              }

              PrefCard {
                title: root.tr("prefsSecWindows")
                PrefRow {
                  title: root.tr("prefsVeils")
                  Chip {
                    label: root.tr("applyRule")
                    onClicked: root.configure("veil", "apply")
                  }
                  PrefSwitch {
                    checked: root.veilsOn
                    onToggled: root.setPref("veils", !root.veilsOn)
                  }
                }
                PrefRow {
                  title: root.tr("prefsAnrMode")
                  Seg {
                    current: root.anrMode
                    options: [
                      { key: "auto",   label: root.tr("anr_auto") },
                      { key: "freeze", label: root.tr("anr_freeze") },
                      { key: "off",    label: root.tr("anr_off") }
                    ]
                    onPicked: function(k) { root.setPref("anrMode", k) }
                  }
                }
              }
            }

            // === TAB 5: CHANGELOG =========================================
            Column {
              visible: root.prefsTab === "changelog"
              width: parent.width
              spacing: Style.space(8)

              Repeater {
                model: root.prefsTab === "changelog" ? root.changelogEntries : []
                delegate: PrefCard {
                  required property var modelData
                  required property int index
                  readonly property bool isCurrent: {
                    var installed = root.updateCurrent !== ""
                      ? root.updateCurrent
                      : (root.changelogEntries.length > 0 ? String(root.changelogEntries[0].version || "") : "")
                    return String(modelData.version || "") === installed
                  }
                  RowLayout {
                    width: parent.width
                    spacing: Style.space(6)
                    Pill {
                      label: "v" + String(modelData.version || "")
                      tint: isCurrent ? Color.accent : root.dimText(0.70)
                    }
                    Pill {
                      visible: isCurrent
                      label: root.tr("changelogCurrent")
                      tint: Color.accent
                    }
                    Item { Layout.fillWidth: true }
                    Text {
                      textFormat: Text.PlainText
                      text: String(modelData.date || "")
                      color: root.dimText(0.55)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption - 1
                    }
                  }
                  Text {
                    textFormat: Text.PlainText
                    width: parent.width
                    visible: text.length > 0
                    text: root.clText(modelData.title)
                    color: Color.popups.text
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                    font.bold: true
                    wrapMode: Text.WordWrap
                  }
                  Column {
                    width: parent.width
                    spacing: Style.space(5)
                    Repeater {
                      model: root.clItems(modelData.items)
                      delegate: RowLayout {
                        required property var modelData
                        width: parent.width
                        spacing: Style.space(6)
                        Text {
                          textFormat: Text.PlainText
                          Layout.alignment: Qt.AlignTop
                          text: "•"
                          color: Color.accent
                          font.family: Style.font.family
                          font.pixelSize: Style.font.caption - 1
                          font.bold: true
                        }
                        Text {
                          textFormat: Text.PlainText
                          Layout.fillWidth: true
                          text: String(modelData || "")
                          color: root.dimText(0.84)
                          font.family: Style.font.family
                          font.pixelSize: Style.font.caption - 1
                          wrapMode: Text.WordWrap
                        }
                      }
                    }
                  }
                }
              }

              PrefCard {
                visible: root.changelogLoaded && root.changelogEntries.length === 0
                Text {
                  textFormat: Text.PlainText
                  width: parent.width
                  text: root.tr("changelogEmpty")
                  color: root.dimText(0.60)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  wrapMode: Text.WordWrap
                }
              }
            }
          }

          FlickScrollBar {
            flick: prefsFlick
            tint: root.dimText(0.9)
          }
        }

        // Fixed author footer pinned at the bottom of the Changelog tab only.
        Rectangle {
          visible: root.prefsOpen && root.prefsTab === "changelog"
          Layout.fillWidth: true
          implicitHeight: changelogFooterRow.implicitHeight + Style.space(12)
          radius: Math.max(0, Style.cornerRadius - 2)
          color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.04)
          border.color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.14)
          border.width: 1
          RowLayout {
            id: changelogFooterRow
            width: parent.width - Style.space(16)
            anchors.centerIn: parent
            spacing: Style.space(8)
            Text {
              textFormat: Text.PlainText
              Layout.fillWidth: true
              text: root.tr("changelogAuthor")
              color: root.dimText(0.75)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption - 1
              elide: Text.ElideRight
            }
            Chip {
              label: "𝕏 @avillagran"
              active: true
              onClicked: Qt.openUrlExternally("https://x.com/avillagran")
            }
          }
        }

        // Suggestions: evidence-based hints from the engine (sleepers in
        // swap). Capped to 2 compact rows with implicitHeight so they never
        // break layout sizing.
        Repeater {
          model: (root.prefsOpen || root.activeTab !== "processes") ? [] : root.suggestions.filter(function(sg) { return sg.kind !== "pressure" && sg.kind !== "governor" }).slice(0, 2)
          Rectangle {
            required property var modelData
            Layout.fillWidth: true
            implicitHeight: sugRow.implicitHeight + Style.space(6)
            radius: Style.cornerRadius - 2
            color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.08)
            RowLayout {
              id: sugRow
              width: parent.width - Style.space(12)
              anchors.centerIn: parent
              spacing: Style.space(8)
              Text {
                textFormat: Text.PlainText
                Layout.fillWidth: true
                text: "💡 " + root.sugText(modelData)
                color: root.dimText(0.82)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption - 1
                elide: Text.ElideRight
              }
              RowBtn {
                visible: modelData.action === "kill"
                glyph: "\uDB80\uDD56"
                danger: true
                onClicked: root.action("kill", modelData)
              }
            }
          }
        }

        // --- GPUs tab view (graphical multi-GPU telemetry & process table) ---
        GpuView {
          id: gpuView
          visible: !root.prefsOpen && root.activeTab === "gpus"
          Layout.fillWidth: true
          Layout.fillHeight: true
          gpus: root.gpusData
          gpuProcs: root.gpuProcsData
          gpuHistory: root.gpuHistory
          selectedGpuId: root.selectedGpuId
          onSelectedGpuIdChanged: if (selectedGpuId !== root.selectedGpuId) root.selectedGpuId = selectedGpuId
          loading: root.gpuLoading
          textColor: Color.popups.text
          accentColor: Color.accent
          warningColor: Color.warning
          urgentColor: Color.urgent
          mutedColor: Color.muted
          bgColor: Color.popups.background
          borderColor: Color.popups.border
          fontFamily: Style.font.family
          monoFamily: Style.font.family
          iconFamily: root.iconFont
          sampleSeconds: root.gpuStreamAlive ? root.gpuStreamIntervalSec : (gpuTimer.interval / 1000)
          sampleSeq: root.gpuSampleSeq
          historySlots: root.gpuHistSlots
          animate: root.smoothGraphs
          cornerRadius: Style.cornerRadius
          bodySize: Style.font.body
          captionSize: Style.font.caption
          titleSize: Style.font.subtitle
          trFn: function(k) { return root.tr(k) }
          fmtMemFn: function(mb) { return root.fmtMem(mb) }
          usageColorFn: function(pct) { return root.usageColor(pct) }
          onKillPidRequested: function(pid) {
            if (root.engineReady && pid > 0) {
              Quickshell.execDetached([root.binPath, "kill-pid", String(pid)])
              settleTimer.restart()
              Qt.callLater(function() { root.refreshGpus() })
            }
          }
          onRefreshRequested: root.refreshGpus()
        }

        // --- Live Compositor FPS & Frame-Time Lab tab (zero cost when inactive) ---
        CompositorFpsTab {
          id: fpsTabView
          visible: !root.prefsOpen && root.activeTab === "fps"
          active: root.veilOwner && root.popupOpen && !root.prefsOpen && root.activeTab === "fps"
          streamFed: root.fpsStreamAlive
          streamUp: root.streamAlive
          binPath: root.binPath
          engineFull: root.engineFull
          screenName: (popupWin.screen && popupWin.screen.name) ? popupWin.screen.name : ""
          onSnapshotRequested: function(seq) {
            if (root.veilOwner && watchProc.running)
              root.sendWatchHint(seq > 0 ? ("f! " + seq) : "f!")
          }
          Layout.fillWidth: true
          Layout.fillHeight: true
          Layout.minimumHeight: 240
          textColor: Color.popups.text
          accentColor: Color.accent
          bgColor: Color.popups.background
          borderColor: Color.popups.border
          warnColor: Color.warning
          critColor: Color.urgent
          animate: root.smoothGraphs
          uiFont: Style.font.family
          monoFont: Style.font.family
          captionSize: Style.font.caption
          bodySize: Style.font.body
          trFn: function(k) { return root.tr(k) }
        }

        // Detailed live Process Inspector (shown when a row sparkline is clicked).
        ProcessDetailView {
          id: procDetailView
          visible: !root.prefsOpen && root.activeTab === "processes" && root.inspectorOpen
          Layout.fillWidth: true
          Layout.fillHeight: true
          detail: root.inspectDetail
          history: root.inspectHistory
          memberCpu: root.inspectMemberCpu
          liveCpuPct: root.inspectLiveCpu
          liveReadKbs: root.inspectLiveReadKbs
          liveWriteKbs: root.inspectLiveWriteKbs
          liveCtxtRate: root.inspectLiveCtxtRate
          alive: root.inspectAlive
          waiting: root.inspectWaiting
          canFocus: !!(root.inspectTarget && root.inspectTarget.canFocus)
          followByName: root.inspectFollowByName
          followName: root.inspectFollowName
          runCount: root.inspectRunCount
          textColor: Color.popups.text
          accentColor: Color.accent
          warnColor: Color.warning
          critColor: Color.urgent
          bgColor: Color.popups.background
          borderColor: Color.popups.border
          fontFamily: Style.font.family
          iconFamily: root.iconFont
          cornerRadius: Style.cornerRadius
          bodySize: Style.font.body
          captionSize: Style.font.caption
          trFn: function(k) { return root.tr(k) }
          fmtMemFn: function(mb) { return root.fmtMem(mb) }
          onBackRequested: root.closeInspector()
          onPopOutRequested: root.popOutCurrentInspector()
          onToggleFollowName: function(on, q) { root.setInlineFollowName(on, q) }
          onActionRequested: function(verb, obj) {
            if (!obj) return
            root.action(verb, obj)
            Qt.callLater(function() { root.pollInspect() })
          }
        }

        // Search + segmented quick filters, then the column titles.
        RowLayout {
          visible: !root.prefsOpen && root.activeTab === "processes" && !root.inspectorOpen
          Layout.fillWidth: true
          Layout.fillHeight: false
          spacing: Style.space(6)
          TextField {
            id: searchField
            // Native editable TextInput can import an unbounded foreign
            // clipboard on selection changes. Keep it permanently read-only;
            // typed edits and explicit paste use a bounded path instead.
            readOnly: true
            maximumLength: 256
            function insertSafe(value) {
              var edit = UiSafety.edit(text, selectionStart, selectionEnd, value)
              text = edit.text
              cursorPosition = edit.cursor
              deselect()
            }
            Keys.onPressed: function(event) {
              var control = (event.modifiers & (Qt.ControlModifier | Qt.MetaModifier)) !== 0
              if ((control && event.key === Qt.Key_V)
                  || ((event.modifiers & Qt.ShiftModifier) && event.key === Qt.Key_Insert)) {
                if (!searchPasteProc.running) searchPasteProc.running = true
                event.accepted = true
              } else if (control && event.key === Qt.Key_A) {
                selectAll()
                event.accepted = true
              } else if (!control && (event.key === Qt.Key_Backspace || event.key === Qt.Key_Delete)) {
                var a = selectionStart, b = selectionEnd
                if (a === b) {
                  if (event.key === Qt.Key_Backspace) a = Math.max(0, cursorPosition - 1)
                  else b = Math.min(text.length, cursorPosition + 1)
                }
                var edit = UiSafety.edit(text, a, b, "")
                text = edit.text; cursorPosition = edit.cursor; deselect()
                event.accepted = true
              } else if (!control && !(event.modifiers & Qt.AltModifier)
                         && event.text && event.text.charCodeAt(0) >= 32) {
                insertSafe(event.text)
                event.accepted = true
              }
            }
            Layout.fillWidth: true
            Layout.preferredHeight: 26
            verticalPadding: 2
            font.pixelSize: Style.font.caption
            foreground: Color.popups.text
            placeholderText: root.tr("searchHint")
            onTextChanged: root.filterText = text
            Keys.onEscapePressed: { text = ""; card.forceActiveFocus() }
            Keys.onReturnPressed: card.forceActiveFocus()
          }
          // Segmented filter bar: reads as a view selector, with smooth soft-glow slider.
          Rectangle {
            id: filterBar
            readonly property var filterOpts: [["all", root.tr("fAll")], ["paused", root.tr("fPaused")],
                                               ["cpu", "CPU ≥5%"], ["ram", "RAM ≥500M"]]
            readonly property int activeIdx: {
              for (var i = 0; i < filterOpts.length; i++)
                if (filterOpts[i][0] === root.quickFilter) return i
              return 0
            }
            readonly property Item activeItem: (activeIdx >= 0 && activeIdx < filterRep.count)
                                               ? filterRep.itemAt(activeIdx) : null
            implicitWidth: segRow.implicitWidth + 4
            implicitHeight: 26
            radius: 6
            color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.05)
            border.color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.14)
            border.width: 1

            Rectangle {
              visible: filterBar.activeItem !== null
              x: filterBar.activeItem ? (2 + filterBar.activeItem.x) : 2
              y: 2
              width: filterBar.activeItem ? filterBar.activeItem.width : 0
              height: 22
              radius: 4
              border.width: 1
              border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.50)
              gradient: Gradient {
                GradientStop { position: 0.0; color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.22) }
                GradientStop { position: 1.0; color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.10) }
              }
              Behavior on x {
                enabled: root.smoothGraphs && filterBar.visible
                NumberAnimation { duration: Style.duration(170); easing.type: Easing.OutCubic }
              }
              Behavior on width {
                enabled: root.smoothGraphs && filterBar.visible
                NumberAnimation { duration: Style.duration(170); easing.type: Easing.OutCubic }
              }
              Rectangle {
                z: -1
                anchors.fill: parent
                anchors.margins: -1.5
                radius: 5.5
                color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.09)
              }
            }

            Row {
              id: segRow
              x: 2
              y: 2
              spacing: 2
              Repeater {
                id: filterRep
                model: filterBar.filterOpts
                Rectangle {
                  required property var modelData
                  readonly property bool on: root.quickFilter === modelData[0]
                  readonly property int padX: 7
                  implicitWidth: Math.ceil(segLbl.implicitWidth) + padX * 2
                  implicitHeight: 22
                  radius: 4
                  color: (!on && segMa.containsMouse)
                         ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.08)
                         : "transparent"
                  Text {
                    id: segLbl
                    textFormat: Text.PlainText
                    x: parent.padX
                    width: Math.max(0, parent.width - parent.padX * 2)
                    y: typo.capY(parent.height, segLbl)
                    horizontalAlignment: Text.AlignHCenter
                    text: parent.modelData[1]
                    color: parent.on ? Color.accent : root.dimText(segMa.containsMouse ? 0.95 : 0.75)
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption - 1
                    font.bold: parent.on
                  }
                  MouseArea {
                    id: segMa
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: Qt.PointingHandCursor
                    onClicked: root.quickFilter = parent.modelData[0]
                  }
                }
              }
            }
          }
        }
        // Inline feedback banner for Park / Session Park actions (parked,
        // unsaved-changes prompt, tray-alive optional quit, or reboot ready).
        Rectangle {
          visible: !root.prefsOpen && root.activeTab === "processes" && !root.inspectorOpen && root.parkNotice !== null
          Layout.fillWidth: true
          Layout.fillHeight: false
          implicitHeight: parkNoticeRow.implicitHeight + Style.space(10)
          radius: Style.cornerRadius - 2
          color: (root.parkNotice && (root.parkNotice.kind === "prompting" || root.parkNotice.kind === "tray_alive" || root.parkNotice.kind === "session_blocked"))
                 ? Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.13)
                 : (root.parkNotice && root.parkNotice.kind === "error")
                   ? Qt.rgba(Color.urgent.r, Color.urgent.g, Color.urgent.b, 0.13)
                   : Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.11)
          border.width: 1
          border.color: (root.parkNotice && (root.parkNotice.kind === "prompting" || root.parkNotice.kind === "tray_alive" || root.parkNotice.kind === "session_blocked"))
                        ? Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.45)
                        : (root.parkNotice && root.parkNotice.kind === "error")
                          ? Qt.rgba(Color.urgent.r, Color.urgent.g, Color.urgent.b, 0.45)
                          : Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.35)
          RowLayout {
            id: parkNoticeRow
            width: parent.width - Style.space(14)
            anchors.centerIn: parent
            spacing: Style.space(6)
            Text {
              textFormat: Text.PlainText
              Layout.fillWidth: true
              text: root.parkNotice ? root.parkNotice.text : ""
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }
            Rectangle {
              visible: root.parkNotice && root.parkNotice.kind === "tray_alive" && ((root.parkNotice.id && root.parkNotice.id !== "") || root.parkNotice.pid > 0)
              implicitWidth: quitTrayLbl.implicitWidth + 14
              implicitHeight: 22
              radius: 4
              color: quitTrayMa.containsMouse ? Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.30)
                                              : Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.18)
              border.width: 1
              border.color: Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.65)
              Text {
                id: quitTrayLbl
                textFormat: Text.PlainText
                anchors.centerIn: parent
                text: root.tr("parkMsgQuitBtn")
                color: Color.popups.text
                font.family: Style.font.family
                font.pixelSize: Style.font.caption - 1
                font.bold: true
              }
              MouseArea {
                id: quitTrayMa
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.parkQuitTray(root.parkNotice.id || "", root.parkNotice.pid || 0, root.parkNotice.app, root.parkNotice.ghost)
              }
            }
            Rectangle {
              visible: root.parkNotice && root.parkNotice.kind === "session_done"
              implicitWidth: rebootLbl.implicitWidth + 14
              implicitHeight: 22
              radius: 4
              color: (root.parkNotice && root.parkNotice.rebootArmed)
                     ? Qt.rgba(Color.urgent.r, Color.urgent.g, Color.urgent.b, 0.25)
                     : Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.20)
              border.width: 1
              border.color: (root.parkNotice && root.parkNotice.rebootArmed)
                            ? Qt.rgba(Color.urgent.r, Color.urgent.g, Color.urgent.b, 0.70)
                            : Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.55)
              Text {
                id: rebootLbl
                textFormat: Text.PlainText
                anchors.centerIn: parent
                text: (root.parkNotice && root.parkNotice.rebootArmed) ? root.tr("parkMsgRebootConfirm") : root.tr("parkMsgRebootBtn")
                color: Color.popups.text
                font.family: Style.font.family
                font.pixelSize: Style.font.caption - 1
                font.bold: true
              }
              MouseArea {
                anchors.fill: parent
                cursorShape: Qt.PointingHandCursor
                onClicked: root.triggerSessionReboot()
              }
            }
            Rectangle {
              implicitWidth: 20; implicitHeight: 20; radius: 4
              color: dismissNoticeMa.containsMouse ? root.dimText(0.14) : "transparent"
              Text {
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: "\uDB80\uDD56"
                color: root.dimText(0.70)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption - 1
              }
              MouseArea {
                id: dismissNoticeMa
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.parkNotice = null
              }
            }
          }
        }

        // Persistent Shelf ("Repisa"): parked apps that freed 100% RAM+GPU and
        // survive reboots. Click any row to wake lazily into its saved workspace.
        Rectangle {
          id: shelfCard
          visible: !root.prefsOpen && root.activeTab === "processes" && !root.inspectorOpen && root.shelfEntries.length > 0
          Layout.fillWidth: true
          Layout.fillHeight: false
          implicitHeight: shelfCol.implicitHeight + Style.space(12)
          radius: Style.cornerRadius - 2
          color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.05)
          border.width: 1
          border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.22)
          Column {
            id: shelfCol
            width: parent.width - Style.space(14)
            anchors.centerIn: parent
            spacing: Style.space(5)
            RowLayout {
              width: parent.width
              spacing: Style.space(6)
              Text {
                textFormat: Text.PlainText
                text: "\uF187  " + root.tr("shelfTitle") + "  ·  " + root.shelfEntries.length
                      + "  ·  " + root.fmtMem(root.shelfTotalFreedMb()) + " " + root.tr("shelfFreed")
                color: Color.accent
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
                Layout.fillWidth: true
                elide: Text.ElideRight
                MouseArea {
                  anchors.fill: parent
                  cursorShape: Qt.PointingHandCursor
                  onClicked: root.shelfCollapsed = !root.shelfCollapsed
                }
              }
              // Ghost-on-park mode toggle pill
              Rectangle {
                implicitWidth: ghostModeTxt.implicitWidth + 12
                implicitHeight: 20
                radius: 4
                color: root.parkGhostMode ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.22) : root.dimText(0.06)
                border.width: 1
                border.color: root.parkGhostMode ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.55) : root.dimText(0.16)
                Text {
                  id: ghostModeTxt
                  textFormat: Text.PlainText
                  anchors.centerIn: parent
                  text: "\uDB80\uDEA0 " + root.tr("shelfGhostMode")
                  color: root.parkGhostMode ? Color.accent : root.dimText(0.75)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption - 1
                  font.bold: root.parkGhostMode
                }
                MouseArea {
                  anchors.fill: parent
                  cursorShape: Qt.PointingHandCursor
                  onClicked: root.parkGhostMode = !root.parkGhostMode
                }
              }
              // Wake all (staggered)
              Rectangle {
                implicitWidth: wakeAllTxt.implicitWidth + 12
                implicitHeight: 20
                radius: 4
                color: wakeAllMa.containsMouse ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.24)
                                               : Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.12)
                border.width: 1
                border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.40)
                Text {
                  id: wakeAllTxt
                  textFormat: Text.PlainText
                  anchors.centerIn: parent
                  text: "\uDB81\uDC0A " + root.tr("shelfWakeAllBtn")
                  color: Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption - 1
                  font.bold: true
                }
                MouseArea {
                  id: wakeAllMa
                  anchors.fill: parent
                  hoverEnabled: true
                  cursorShape: Qt.PointingHandCursor
                  onClicked: root.wakeAllShelf()
                }
              }
              Text {
                textFormat: Text.PlainText
                text: root.shelfCollapsed ? "▸" : "▾"
                color: root.dimText(0.65)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                MouseArea {
                  anchors.fill: parent
                  cursorShape: Qt.PointingHandCursor
                  onClicked: root.shelfCollapsed = !root.shelfCollapsed
                }
              }
            }

            Repeater {
              model: root.shelfCollapsed ? [] : root.shelfEntries.slice(0, 6)
              Rectangle {
                required property var modelData
                readonly property var item: modelData || ({})
                readonly property int freedTotal: (item.freed_ram_mb || 0) + (item.freed_gpu_mb || 0)
                readonly property string fidLabel: item.fidelity === "high" ? root.tr("shelfFidelityHigh")
                                                   : (item.fidelity === "partial" ? root.tr("shelfFidelityPartial") : root.tr("shelfFidelityLow"))
                width: shelfCol.width
                height: 30
                radius: Style.cornerRadius - 3
                color: shelfRowMa.containsMouse ? root.dimText(0.08) : root.dimText(0.03)
                MouseArea {
                  id: shelfRowMa
                  anchors.fill: parent
                  hoverEnabled: true
                  cursorShape: Qt.PointingHandCursor
                  onClicked: root.wakeShelfEntry(item.id)
                }
                RowLayout {
                  anchors.fill: parent
                  anchors.leftMargin: 8
                  anchors.rightMargin: 6
                  spacing: 6
                  AppIcon { name: item.app || ""; dim: true }
                  Text {
                    textFormat: Text.PlainText
                    Layout.fillWidth: true
                    text: (item.app || "") + (item.title && item.title !== item.app ? "  ·  " + item.title : "")
                    color: Color.popups.text
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                    font.bold: true
                    elide: Text.ElideRight
                  }
                  Pill {
                    label: "WS " + (item.workspace || 1)
                    tint: root.dimText(0.70)
                  }
                  Pill {
                    visible: !!item.tray_alive
                    label: root.tr("shelfTrayTag")
                    tint: Color.warning
                  }
                  Pill {
                    visible: !item.tray_alive
                    label: fidLabel
                    tint: item.fidelity === "high" ? Color.accent : (item.fidelity === "partial" ? Color.warning : root.dimText(0.60))
                  }
                  Text {
                    textFormat: Text.PlainText
                    text: root.fmtMem(freedTotal)
                    color: item.tray_alive ? Color.warning : Color.accent
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                    font.bold: true
                  }
                  RowBtn {
                    visible: !!item.tray_alive
                    glyph: "\uDB80\uDFB4"
                    danger: true
                    onClicked: root.parkQuitTray(item.id, item.tray_pid || 0, item.app || "", !!item.ghost)
                  }
                  RowBtn {
                    glyph: "\uDB80\uDEA0"
                    accent: !!item.ghost
                    onClicked: root.toggleShelfGhost(item.id, !item.ghost)
                  }
                  RowBtn {
                    glyph: "\uDB81\uDC0A"
                    accent: true
                    onClicked: root.wakeShelfEntry(item.id)
                  }
                  RowBtn {
                    glyph: "\uDB80\uDD56"
                    danger: true
                    onClicked: root.dropShelfEntry(item.id)
                  }
                }
              }
            }
          }
        }

        RowLayout {
          visible: !root.prefsOpen && root.activeTab === "processes" && !root.inspectorOpen
          Layout.fillWidth: true
          Layout.fillHeight: false
          Layout.leftMargin: Style.space(8)
          Layout.rightMargin: Style.space(8)
          spacing: Style.space(8)
          Item { Layout.preferredWidth: 14 + 20 + Style.space(8); height: 1 }
          ColHead { key: "name"; alignEnd: false; Layout.fillWidth: true }
          Item { visible: root.pref("sparklines", false); Layout.preferredWidth: 54; height: 1 }
          ColHead { key: "cpu"; cellWidth: root.cpuColW }
          ColHead { key: "ram"; cellWidth: root.ramColW }
          Item { Layout.preferredWidth: 66 + Style.space(12); height: 1 }
        }

        // The list FLEXES: it absorbs leftover card space, so the Activity
        // section and footer pin to the bottom with no dead space.
        // A ListView (not Flickable+Repeater): delegates update IN PLACE
        // from the reconciled ListModel — no destroy/recreate flicker on
        // each 2s poll — and it scrolls natively.
        ListView {
          id: listFlick
          readonly property int scrollGutter: 10
          visible: !root.prefsOpen && root.activeTab === "processes" && !root.inspectorOpen
          Layout.fillWidth: true
          Layout.fillHeight: true
          Layout.minimumHeight: 110
          clip: true
          spacing: Style.space(5)
          boundsBehavior: Flickable.StopAtBounds
          flickableDirection: Flickable.VerticalFlick
          model: appsModel

          // Draggable scrollbar + direct Wayland wheel/touchpad handler.
          FlickScrollBar {
            flick: listFlick
            tint: root.dimText(0.9)
          }

          header: Text {
            textFormat: Text.PlainText
            width: listFlick.width - listFlick.scrollGutter
            // An invisible header still takes its height in a ListView.
            height: visible ? implicitHeight + Style.space(6) : 0
            visible: root.apps.length === 0 && root.background.length === 0 && root.system.length === 0 && root.engineReady
            text: root.filterText !== "" || root.quickFilter !== "all" ? root.tr("noMatch") : root.tr("noApps")
            color: Qt.darker(Color.popups.text, 1.4)
            font.family: Style.font.family
            font.pixelSize: Style.font.body
          }

          delegate: Column {
            required property int index
            // Quickshell's ListView does not inject ListModel roles into
            // delegate context (neither bare names nor a per-item `model`
            // object). Bind content to the reconciled data array instead —
            // reconcileApps() keeps model order == root.apps order, and the
            // binding re-evaluates on every poll without recreating rows.
            property var app: (index >= 0 && index < root.apps.length && root.apps[index]) ? root.apps[index] : ({})
            width: listFlick.width - listFlick.scrollGutter
            spacing: 0

                Rectangle {
                  id: appCard
                  width: parent.width
                  height: row.implicitHeight + Style.space(12)
                  HoverHandler { id: appRowHover }
                  // Keyboard selection highlight (only when the keyboard owns
                  // the popup — pinned cards take no keys).
                  color: (index === root.selIdx && !root.pinned)
                         ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.18)
                         : app.frozen
                           ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.08)
                           : appRowHover.hovered
                             ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.07)
                             : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.03)
                  radius: Style.cornerRadius - 2

                  RowLayout {
                    id: row
                    width: parent.width - Style.space(16)
                    anchors.centerIn: parent
                    spacing: Style.space(8)

                    // Tree expander slot: FIXED WIDTH even when the app has
                    // no subprocesses, so every name starts at the same x.
                    Item {
                      width: 14
                      height: 14
                      Layout.alignment: Qt.AlignVCenter
                      Text {
                        textFormat: Text.PlainText
                        anchors.centerIn: parent
                        visible: app.procs > 1
                        text: root.expandedProcs[app.pid] ? "\uDB80\uDD40" : "\uDB80\uDD42"
                        color: Qt.darker(Color.popups.text, 1.5)
                        font.family: root.iconFont
                        font.pixelSize: Style.font.caption
                      }
                      MouseArea {
                        anchors.fill: parent
                        enabled: app.procs > 1
                        cursorShape: Qt.PointingHandCursor
                        onClicked: root.toggleExpand(app.pid)
                      }
                    }

                    AppIcon {
                      cls: app["class"] || ""
                      name: app.name || ""
                      dim: !!app.frozen
                    }

                    // Click the app name/title to focus its window.
                    MouseArea {
                      Layout.fillWidth: true
                      Layout.preferredHeight: nameCol.implicitHeight
                      cursorShape: Qt.PointingHandCursor
                      onClicked: root.action("focus", app)

                      Column {
                        id: nameCol
                        width: parent.width
                        spacing: Style.space(2)

                        RowLayout {
                          width: parent.width
                          spacing: Style.space(5)
                          readonly property var limInfo: app.unit ? root.govLimitedByUnit[app.unit] : null
                          readonly property var napInfo: app.unit ? root.govNappedByUnit[app.unit] : null
                          Text {
                            textFormat: Text.PlainText
                            Layout.fillWidth: true
                            Layout.maximumWidth: Math.ceil(implicitWidth)
                            text: app.name || ""
                            color: app.frozen ? root.dimText(0.50) : Color.popups.text
                            font.family: Style.font.family
                            font.pixelSize: Style.font.body
                            font.bold: true
                            elide: Text.ElideRight
                          }
                          Pill {
                            id: pausedPill
                            visible: !!app.frozen
                            label: root.tr("pausedTag")
                          }
                          Pill {
                            visible: !app.frozen && !!parent.limInfo
                            tint: Color.warning
                            label: parent.limInfo ? ("≤" + root.fmtMem(parent.limInfo.high_mb || 0)) : ""
                          }
                          Pill {
                            visible: !app.frozen && !!parent.napInfo
                            tint: Color.accent
                            label: (parent.napInfo && parent.napInfo.uclamp !== null && parent.napInfo.uclamp !== undefined)
                                   ? root.tr("tagEco") : root.tr("tagNap")
                          }
                          // Per-app memory rule pill: outlined HOT / EAGER; ghost on hover when Smart.
                          Rectangle {
                            id: rulePill
                            readonly property string curRule: root.memRuleFor(app.name)
                            visible: !app.frozen && !!app.name && (curRule !== "" || appRowHover.hovered)
                            implicitWidth: ruleLbl.implicitWidth + 8
                            implicitHeight: 15
                            radius: 3
                            readonly property color ruleColor: curRule === "pin" ? Color.accent
                                                               : (curRule === "eager" ? Color.warning : root.dimText(0.55))
                            color: ruleMa.containsMouse
                                   ? Qt.rgba(ruleColor.r, ruleColor.g, ruleColor.b, 0.20)
                                   : (curRule !== "" ? Qt.rgba(ruleColor.r, ruleColor.g, ruleColor.b, 0.10) : "transparent")
                            border.color: Qt.rgba(ruleColor.r, ruleColor.g, ruleColor.b, curRule !== "" ? 0.65 : 0.35)
                            border.width: 1
                            Text {
                              id: ruleLbl
                              textFormat: Text.PlainText
                              anchors.centerIn: parent
                              text: rulePill.curRule === "pin" ? root.tr("tagHot")
                                    : (rulePill.curRule === "eager" ? root.tr("tagEager") : root.tr("tagHot"))
                              color: rulePill.ruleColor
                              opacity: rulePill.curRule !== "" ? 1.0 : 0.65
                              font.family: Style.font.family
                              font.pixelSize: Style.font.caption - 2
                              font.bold: rulePill.curRule !== ""
                            }
                            MouseArea {
                              id: ruleMa
                              anchors.fill: parent
                              hoverEnabled: true
                              cursorShape: Qt.PointingHandCursor
                              onClicked: function(me) {
                                me.accepted = true
                                root.cycleMemRule(app.name)
                              }
                            }
                          }
                          Item { Layout.fillWidth: true; height: 1 }
                        }
                        Text {
                          textFormat: Text.PlainText
                          width: parent.width
                          text: (app.title || "")
                                + (app.windows > 1 ? "  ·  " + app.windows + " " + root.tr("windows") : "")
                                + (app.procs > 1 ? "  ·  " + app.procs + " " + root.tr("procs") : "")
                                + ((app.gpu_mb || 0) >= 16 ? "  ·  GPU " + root.fmtMem(app.gpu_mb) : "")
                                + ((app.swap_mb || 0) >= 64
                                   ? "  ·  " + root.trFmt(root.zramBacked ? "memPacked" : "memSwapped", root.fmtMem(app.swap_mb))
                                   : "")
                          color: root.dimText(0.58)
                          font.family: Style.font.family
                          font.pixelSize: Style.font.caption
                          elide: Text.ElideRight
                        }
                      }
                    }

                    // Per-row smooth CPU sparkline (click to inspect; hover ↗ to pop out).
                    RowSparkline {
                      id: sparkCanvas
                      sd: root.sparkFor(app.unit, app.pid, 24 + root.sparkShiftSteps)
                      muted: !!app.frozen
                      onClicked: root.openInspector(app)
                      onPopOutClicked: root.popOutRow(app)
                    }

                    ValueCell {
                      cellWidth: root.cpuColW
                      property real v: root.cpuVal(app.unit, app.pid)
                      text: root.cpuFor(app.unit, app.pid) || "—"
                      color: app.frozen ? root.dimText(0.45) : root.cpuColor(v)
                      MouseArea {
                        anchors.fill: parent
                        cursorShape: Qt.PointingHandCursor
                        onClicked: function(me) { me.accepted = true; root.openInspector(app) }
                      }
                    }
                    ValueCell {
                      cellWidth: root.ramColW
                      property int totalMb: (app.rss_mb || 0) + (app.gpu_mb || 0)
                      text: root.fmtMem(totalMb)
                      color: app.frozen ? root.dimText(0.45) : root.memColor(totalMb)
                      font.pixelSize: Style.font.body
                      font.bold: true
                    }
                    RowBtn {
                      glyph: "\uF187"
                      accent: false
                      onClicked: root.parkApp(app)
                    }
                    RowBtn {
                      glyph: app.frozen ? "\uDB81\uDC0A" : "\uDB80\uDFE4"
                      accent: !!app.frozen
                      onClicked: root.action(app.frozen ? "thaw" : "freeze", app)
                    }
                    RowBtn {
                      glyph: "\uDB80\uDD56"
                      danger: true
                      onClicked: root.action("kill", app)
                    }
                  }
                }

                // Window titles of the expanded app (one row per window).
                Repeater {
                  model: root.expandedProcs[app.pid]
                         ? (app.wins || []).filter(function(w) { return w.title && w.title !== "" }).slice(0, 64)
                         : []
                  Rectangle {
                    id: winRow
                    required property var modelData
                    width: parent ? parent.width - Style.space(32) : 0
                    x: Style.space(32)
                    height: Math.max(winText.implicitHeight, 16) + Style.space(2)
                    color: "transparent"
                    Text {
                      textFormat: Text.PlainText
                      id: winText
                      width: parent.width
                      text: "▸ " + ((winRow.modelData && winRow.modelData.title) || "")
                      color: root.dimText(0.75)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      elide: Text.ElideRight
                    }
                  }
                }

                // Expanded subprocess rows (tree view). Aligned with parent's
                // right inset and RAM column.
                Repeater {
                  model: root.subRows(app.pid)
                  Rectangle {
                    required property var modelData
                    property var proc: modelData || ({})
                    width: parent ? parent.width : 0
                    height: subRow.implicitHeight + Style.space(4)
                    color: proc.state === "T"
                           ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.08)
                           : "transparent"
                    radius: Style.cornerRadius - 2

                    RowLayout {
                      id: subRow
                      width: parent.width - Style.space(16)
                      anchors.centerIn: parent
                      spacing: Style.space(8)

                      Item { Layout.preferredWidth: Style.space(18); height: 1 }
                      Text {
                        textFormat: Text.PlainText
                        Layout.fillWidth: true
                        // Role beats comm: chromium/electron children all
                        // share the parent's comm, the role is the real info
                        // ("renderer" = a tab, "gpu", "network", ...).
                        text: "└ " + (proc.role && proc.role !== "" ? proc.role : proc.comm)
                              + ((proc.gpu_mb || 0) >= 16 ? "  ·  GPU " + root.fmtMem(proc.gpu_mb) : "")
                        color: root.dimText(0.72)
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption
                        elide: Text.ElideRight
                      }
                      Text {
                        textFormat: Text.PlainText
                        text: proc.state
                        color: proc.state === "T" ? Color.accent
                               : (proc.state === "Z" ? Color.urgent
                               : (proc.state === "R" ? Color.warning
                               : root.dimText(0.45)))
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption
                        font.bold: proc.state === "T" || proc.state === "Z" || proc.state === "R"
                      }
                      ValueCell {
                        cellWidth: root.ramColW
                        text: root.fmtMem((proc.rss_mb || 0) + (proc.gpu_mb || 0))
                        color: root.dimText(0.60)
                      }
                      // Single-thread control: signals on this pid only —
                      // the scope freezer would pause the WHOLE family.
                      RowBtn {
                        glyph: proc.state === "T" ? "\uDB81\uDC0A" : "\uDB80\uDFE4"
                        accent: proc.state === "T"
                        onClicked: root.action(proc.state === "T" ? "thaw-pid" : "freeze-pid", proc)
                      }
                      RowBtn {
                        glyph: "\uDB80\uDD56"
                        danger: true
                        onClicked: root.action("kill-pid", proc)
                      }
                    }
                  }
                }
              }
          footer: Column {
            width: listFlick.width - listFlick.scrollGutter
            spacing: Style.space(5)

            // --- background processes (no window), grouped by comm ---
            Item {
              visible: root.background.length > 0
              width: parent.width
              height: visible ? bgHdr.implicitHeight + Style.space(12) : 0
              Rectangle {
                anchors.top: parent.top
                anchors.topMargin: Style.space(6)
                width: parent.width
                height: 1
                color: root.dimText(0.10)
              }
              Text {
                id: bgHdr
                textFormat: Text.PlainText
                anchors.bottom: parent.bottom
                text: root.tr("background") + "  ·  " + root.background.length
                color: root.dimText(0.55)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }
            }

            Repeater {
              id: bgRep
              model: root.background
              Rectangle {
                required property var modelData
                required property int index
                property var bg: modelData
                width: listFlick.width - listFlick.scrollGutter
                height: bgRow.implicitHeight + Style.space(8)
                HoverHandler { id: bgRowHover }
                color: ((root.apps.length + index) === root.selIdx && !root.pinned)
                       ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.18)
                       : bg.frozen
                         ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.08)
                         : bgRowHover.hovered
                           ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.05)
                           : "transparent"
                radius: Style.cornerRadius - 2

                RowLayout {
                  id: bgRow
                  width: parent.width - Style.space(16)
                  anchors.centerIn: parent
                  spacing: Style.space(8)

                  // Fixed slot matching the windowed rows' expander column.
                  Item { width: 14; height: 1 }
                  AppIcon {
                    name: bg.name || ""
                    dim: !!bg.frozen
                  }
                  Column {
                    id: bgNameCol
                    Layout.fillWidth: true
                    spacing: 0
                    RowLayout {
                      width: parent.width
                      spacing: Style.space(5)
                      readonly property var limInfo: bg.unit ? root.govLimitedByUnit[bg.unit] : null
                      readonly property var napInfo: bg.unit ? root.govNappedByUnit[bg.unit] : null
                      Text {
                        textFormat: Text.PlainText
                        Layout.fillWidth: true
                        Layout.maximumWidth: Math.ceil(implicitWidth)
                        text: bg.name || ""
                        color: bg.frozen ? root.dimText(0.45) : Color.popups.text
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption
                        font.bold: true
                        elide: Text.ElideRight
                      }
                      Pill {
                        id: bgPill
                        visible: !!bg.frozen
                        label: root.tr("pausedTag")
                      }
                      Pill {
                        visible: !bg.frozen && !!parent.limInfo
                        tint: Color.warning
                        label: parent.limInfo ? ("≤" + root.fmtMem(parent.limInfo.high_mb || 0)) : ""
                      }
                      Pill {
                        visible: !bg.frozen && !!parent.napInfo
                        tint: Color.accent
                        label: (parent.napInfo && parent.napInfo.uclamp !== null && parent.napInfo.uclamp !== undefined)
                               ? root.tr("tagEco") : root.tr("tagNap")
                      }
                      Item { Layout.fillWidth: true; height: 1 }
                    }
                    Text {
                      textFormat: Text.PlainText
                      width: parent.width
                      visible: text !== ""
                      text: (bg.procs > 1 ? bg.procs + " " + root.tr("procs") : "")
                            + (bg.procs > 1 && bg.unit ? "  ·  " : "")
                            + (bg.unit ? bg.unit : "")
                            + ((bg.procs > 1 || bg.unit) && bg.swap_mb > 0 ? "  ·  " : "")
                            + (bg.swap_mb > 0 ? "swap " + root.fmtMem(bg.swap_mb) : "")
                      color: root.dimText(0.55)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption - 1
                      elide: Text.ElideRight
                    }
                  }
                  // Same smooth sparkline as the windowed rows (click to inspect; hover ↗ to pop out).
                  RowSparkline {
                    sd: root.sparkFor(bg.hkey, bg.pid, 24 + root.sparkShiftSteps)
                    muted: !!bg.frozen
                    onClicked: root.openInspector(bg)
                    onPopOutClicked: root.popOutRow(bg)
                  }
                  ValueCell {
                    cellWidth: root.cpuColW
                    property real v: root.cpuVal(bg.hkey, bg.pid)
                    text: root.cpuFor(bg.hkey, bg.pid) || "—"
                    color: bg.frozen ? root.dimText(0.45) : root.cpuColor(v)
                    MouseArea {
                      anchors.fill: parent
                      cursorShape: Qt.PointingHandCursor
                      onClicked: function(me) { me.accepted = true; root.openInspector(bg) }
                    }
                  }
                  ValueCell {
                    cellWidth: root.ramColW
                    text: root.fmtMemRow(bg)
                    color: bg.frozen ? root.dimText(0.45) : root.memColor((bg.rss_mb || 0) + (bg.gpu_mb || 0))
                    font.bold: true
                  }
                  // Pause (scope or signal fallback) + kill, hidden on protected daemons found via search.
                  RowBtn {
                    visible: !bg.protected
                    glyph: bg.frozen ? "\uDB81\uDC0A" : "\uDB80\uDFE4"
                    accent: bg.frozen
                    onClicked: root.action(bg.frozen ? "thaw" : "freeze", bg)
                  }
                  RowBtn {
                    visible: !bg.protected
                    glyph: "\uDB80\uDD56"
                    danger: true
                    onClicked: root.action("kill", bg)
                  }
                  Item {
                    visible: !!bg.protected
                    Layout.preferredWidth: 44 + Style.space(8)
                    height: 1
                  }
                }
              }
            }

            // --- system daemons (not ours): what eats resources when the
            // machine feels slow. Informational only — we cannot signal
            // foreign pids, so these rows carry no buttons. ---
            Item {
              visible: root.system.length > 0
              width: parent.width
              height: visible ? sysHdr.implicitHeight + Style.space(12) : 0
              Rectangle {
                anchors.top: parent.top
                anchors.topMargin: Style.space(6)
                width: parent.width
                height: 1
                color: root.dimText(0.10)
              }
              Text {
                id: sysHdr
                textFormat: Text.PlainText
                anchors.bottom: parent.bottom
                text: root.tr("system") + "  ·  " + root.system.length
                color: root.dimText(0.55)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }
            }

            Repeater {
              id: sysRep
              model: root.system
              Rectangle {
                required property var modelData
                property var sys: modelData
                width: listFlick.width - listFlick.scrollGutter
                height: sysRow.implicitHeight + Style.space(8)
                color: "transparent"
                radius: Style.cornerRadius - 2

                RowLayout {
                  id: sysRow
                  width: parent.width - Style.space(16)
                  anchors.centerIn: parent
                  spacing: Style.space(8)

                  Item { width: 14; height: 1 }
                  AppIcon {
                    name: sys.name || ""
                    dim: true
                  }
                  Text {
                    textFormat: Text.PlainText
                    Layout.fillWidth: true
                    text: (sys.name || "") + (sys.procs > 1 ? "  ·  " + sys.procs + " " + root.tr("procs") : "")
                    color: Qt.darker(Color.popups.text, 1.6)
                    font.family: Style.font.family
                    font.pixelSize: Style.font.caption
                    elide: Text.ElideRight
                  }
                  // Muted smooth sparkline + CPU%: informational, clickable to inspect / pop out.
                  RowSparkline {
                    sd: root.sparkFor(sys.hkey, sys.pid, 24 + root.sparkShiftSteps)
                    muted: true
                    onClicked: root.openInspector(sys)
                    onPopOutClicked: root.popOutRow(sys)
                  }
                  ValueCell {
                    cellWidth: root.cpuColW
                    text: root.cpuFor(sys.hkey, sys.pid) || "—"
                    color: Qt.darker(Color.popups.text, 1.6)
                    MouseArea {
                      anchors.fill: parent
                      cursorShape: Qt.PointingHandCursor
                      onClicked: function(me) { me.accepted = true; root.openInspector(sys) }
                    }
                  }
                  ValueCell {
                    cellWidth: root.ramColW
                    text: root.fmtMemRow(sys)
                    color: Qt.darker(Color.popups.text, 1.6)
                  }
                  // Same width as the action buttons of the rows above.
                  Item { Layout.preferredWidth: 44 + Style.space(8); height: 1 }
                }
              }
            }
          }
        }

        // --- activity section: historical CPU/RAM (collapsible, yields on tiny windows) ---
        Column {
          id: activitySection
          Layout.fillWidth: true
          spacing: Style.space(4)
          visible: root.pref("showGraphs", true) && !root.prefsOpen && !root.inspectorOpen && root.activeTab === "processes" && popupWin.height >= 460

          RowLayout {
            width: parent.width
            spacing: Style.space(8)
            Text {
              textFormat: Text.PlainText
              text: root.tr("activity")
              color: root.dimText(0.65)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
            }
            // Legend: same dot + name + live value language as the GPU graph.
            Row {
              spacing: 5
              Rectangle {
                anchors.verticalCenter: parent.verticalCenter
                width: 7; height: 7; radius: 3.5
                color: Color.accent
              }
              Text {
                textFormat: Text.PlainText
                text: "CPU"
                color: root.dimText(0.80)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
              }
              Text {
                textFormat: Text.PlainText
                text: root.cpuNow.toFixed(0) + "%"
                color: Color.accent
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }
            }
            Row {
              spacing: 5
              Rectangle {
                anchors.verticalCenter: parent.verticalCenter
                width: 7; height: 7; radius: 3.5
                color: root.dimText(0.55)
              }
              Text {
                textFormat: Text.PlainText
                text: "RAM"
                color: root.dimText(0.80)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
              }
              Text {
                textFormat: Text.PlainText
                text: root.memNow.toFixed(0) + "%"
                color: root.dimText(0.80)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }
            }
            Text {
              textFormat: Text.PlainText
              visible: root.pref("graphDetail", false)
              text: "· " + root.tr("cores")
              color: root.dimText(0.45)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption - 1
            }
            Item { Layout.fillWidth: true; height: 1 }
            // Detail: include per-core CPU lines (chip = cores).
            IconBtn {
              glyph: "\uDB83\uDEE0"
              active: root.pref("graphDetail", false)
              onClicked: root.setPref("graphDetail", !root.pref("graphDetail", false))
            }
            Button {
              iconText: "\u25BE"  // collapse (down = expanded, like the tree rows)
              bordered: false
              onClicked: root.setPref("showGraphs", false)
            }
          }

          ActivityGraph {
            width: parent.width
            spacing: Style.space(4)
            hist: root.hist
            sampleMs: 2000
            animate: root.smoothGraphs
            showCores: root.pref("graphDetail", false)
            textColor: Color.popups.text
            accentColor: Color.accent
            warnColor: Color.warning
            critColor: Color.urgent
            showFrame: root.graphHasBorder
            showFill: root.graphHasFill
            bgColor: Color.popups.background
            showAxis: true
            fontFamily: Style.font.family
            labelSize: Math.max(9, Style.font.caption - 2)
          }
        }

        Row {
          visible: root.frozenCount > 0
          Layout.alignment: Qt.AlignHCenter
          spacing: Style.space(8)
          Button {
            iconText: "▶▶  " + root.tr("resumeAll")
            bordered: true
            onClicked: root.resumeAll()
          }
          // Continuar: keep them paused, dismiss the dialog (reopens in 60s
          // if pressure is still critical and nothing was closed).
          Button {
            iconText: root.tr("continueBtn")
            bordered: true
            onClicked: root.closePopup()
          }
        }

        // Compact bottom footer: essential shortcuts + collapsed activity stub on one row.
        RowLayout {
          Layout.fillWidth: true
          Layout.fillHeight: false
          spacing: Style.space(8)
          Button {
            visible: !root.pref("showGraphs", true) && !root.prefsOpen && root.activeTab === "processes" && popupWin.height >= 460
            iconText: "▴ " + root.tr("activity")
            bordered: false
            onClicked: root.setPref("showGraphs", true)
          }
          Text {
            textFormat: Text.PlainText
            Layout.fillWidth: true
            text: root.activeTab === "gpus"
                  ? (root.gpusData.length > 1 ? root.tr("gpuKeysHintMulti") : root.tr("gpuKeysHint"))
                  : (root.activeTab === "fps" ? root.tr("fpsKeysHint") : root.tr("keysHint"))
            color: root.dimText(0.46)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption - 1
            horizontalAlignment: (!root.pref("showGraphs", true) && !root.prefsOpen && root.activeTab === "processes" && popupWin.height >= 460)
                                 ? Text.AlignRight : Text.AlignHCenter
            elide: Text.ElideRight
          }
        }
      }

      // Resize grip (bottom-right corner, ABOVE the content in z-order).
      // Drag to resize; geometry persists via cardW/cardH prefs.
      Item {
        width: 20
        height: 20
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        anchors.margins: 2
        Text {
          id: resizeGripTxt
          textFormat: Text.PlainText
          x: typo.glyphX(parent.width, resizeGripTxt)
          y: typo.glyphY(parent.height, resizeGripTxt)
          text: "◢"
          color: resizeMa.containsMouse ? Color.popups.text : Qt.darker(Color.popups.text, 1.8)
          font.family: Style.font.family
          font.pixelSize: 11
        }
        MouseArea {
          id: resizeMa
          anchors.fill: parent
          hoverEnabled: true
          acceptedButtons: Qt.NoButton
          cursorShape: Qt.SizeFDiagCursor
        }
        DragHandler {
          target: null
          onActiveChanged: if (active) popupWin.startSystemResize(Qt.RightEdge | Qt.BottomEdge)
        }
      }
    }
  }

  // --- bar pill ---
  Item {
    anchors.fill: parent

    // Centered inside the FIXED-width slot: the slot never resizes, so the
    // cluster is stable across modes and never pushes bar neighbors.
    // (anchors.right broke rendering: the bar slot sizes from implicitWidth
    // and the row collapsed off-slot.)
    Row {
      anchors.centerIn: parent
      spacing: 4
      Text {
        textFormat: Text.PlainText
        text: "\uF0AE"
        color: root.usageColor(Math.max(root.cpuNow, root.memNow))
        font.family: root.faFont
        font.pixelSize: Style.font.body
        anchors.verticalCenter: parent.verticalCenter
      }
      // CPU: microchip + fixed-width % + its OWN sparkline (graph mode).
      Text {
        textFormat: Text.PlainText
        visible: root.barMode !== "off"
        text: "\uF2DB " + ("   " + root.cpuNow.toFixed(0)).slice(-3) + "%"
        color: root.usageColor(root.cpuNow)
        font.family: root.faFont
        font.pixelSize: Style.font.caption
        anchors.verticalCenter: parent.verticalCenter
      }
      Rectangle {
        visible: root.barMode === "graph"
        width: 32
        height: 14
        radius: Math.min(3, Style.cornerRadius)
        clip: true
        anchors.verticalCenter: parent.verticalCenter
        color: root.graphHasFill ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.08) : "transparent"
        border.width: root.graphHasBorder ? 1 : 0
        border.color: root.graphHasBorder ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.24) : "transparent"
        Canvas {
          id: barCpuSpark
          anchors.fill: parent
          property var series: (root.hist && root.hist.cpu) ? root.hist.cpu : []
          property string gStyle: root.graphStyle
          property color acCol: Color.accent
          property color warnCol: Color.warning
          property color critCol: Color.urgent
          onSeriesChanged: requestPaint()
          onGStyleChanged: requestPaint()
          onAcColChanged: requestPaint()
          onPaint: {
            var ctx = getContext("2d")
            ctx.reset()
            var pad = root.graphHasBorder ? 1.5 : 1.0
            var yTop = pad, yBot = height - pad
            if (root.graphHasBorder || root.graphHasFill) {
              ctx.strokeStyle = Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.12)
              ctx.lineWidth = 1
              var mid = Math.round((yTop + yBot) / 2) + 0.5
              ctx.beginPath(); ctx.moveTo(pad, mid); ctx.lineTo(width - pad, mid); ctx.stroke()
            }
            var n = series.length
            if (n < 2) return
            var start = Math.max(0, n - 12)
            var count = n - start
            var step = (width - pad * 2) / 11
            var xs = new Array(count), ys = new Array(count)
            for (var i = 0; i < count; i++) {
              var v = Math.max(0, Math.min(100, series[start + i] || 0)) / 100
              xs[i] = pad + (12 - count + i) * step
              ys[i] = yBot - v * (yBot - yTop)
            }
            var fillG = ctx.createLinearGradient(0, yTop, 0, yBot)
            fillG.addColorStop(0.00, Qt.rgba(critCol.r, critCol.g, critCol.b, 0.32))
            fillG.addColorStop(0.18, Qt.rgba(critCol.r, critCol.g, critCol.b, 0.26))
            fillG.addColorStop(0.32, Qt.rgba(warnCol.r, warnCol.g, warnCol.b, 0.24))
            fillG.addColorStop(0.48, Qt.rgba(acCol.r, acCol.g, acCol.b, 0.20))
            fillG.addColorStop(1.00, Qt.rgba(acCol.r, acCol.g, acCol.b, 0.03))
            ctx.beginPath()
            ctx.moveTo(xs[0], ys[0])
            for (var j = 1; j < count; j++) ctx.lineTo(xs[j], ys[j])
            ctx.lineTo(xs[count - 1], yBot)
            ctx.lineTo(xs[0], yBot)
            ctx.closePath()
            ctx.fillStyle = fillG
            ctx.fill()

            var strokeG = ctx.createLinearGradient(0, yTop, 0, yBot)
            strokeG.addColorStop(0.00, critCol)
            strokeG.addColorStop(0.16, critCol)
            strokeG.addColorStop(0.24, warnCol)
            strokeG.addColorStop(0.38, warnCol)
            strokeG.addColorStop(0.46, acCol)
            strokeG.addColorStop(1.00, acCol)
            ctx.strokeStyle = strokeG
            ctx.lineWidth = 1.4
            ctx.lineJoin = "round"
            ctx.beginPath()
            ctx.moveTo(xs[0], ys[0])
            for (var k = 1; k < count; k++) ctx.lineTo(xs[k], ys[k])
            ctx.stroke()
          }
        }
      }
      // RAM: cubes (blocks) + fixed-width % + its OWN real 0-100% sparkline (graph mode).
      Text {
        textFormat: Text.PlainText
        visible: root.barMode !== "off"
        text: "\uF1B3 " + ("   " + root.memNow.toFixed(0)).slice(-3) + "%"
        color: root.usageColor(root.memNow)
        font.family: root.faFont
        font.pixelSize: Style.font.caption
        anchors.verticalCenter: parent.verticalCenter
      }
      Rectangle {
        visible: root.barMode === "graph"
        width: 32
        height: 14
        radius: Math.min(3, Style.cornerRadius)
        clip: true
        anchors.verticalCenter: parent.verticalCenter
        color: root.graphHasFill ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.08) : "transparent"
        border.width: root.graphHasBorder ? 1 : 0
        border.color: root.graphHasBorder ? Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.24) : "transparent"
        Canvas {
          id: barMemSpark
          anchors.fill: parent
          property var series: (root.hist && root.hist.mem) ? root.hist.mem : []
          property string gStyle: root.graphStyle
          property color acCol: Color.accent
          property color warnCol: Color.warning
          property color critCol: Color.urgent
          onSeriesChanged: requestPaint()
          onGStyleChanged: requestPaint()
          onAcColChanged: requestPaint()
          onPaint: {
            var ctx = getContext("2d")
            ctx.reset()
            var pad = root.graphHasBorder ? 1.5 : 1.0
            var yTop = pad, yBot = height - pad
            if (root.graphHasBorder || root.graphHasFill) {
              ctx.strokeStyle = Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.12)
              ctx.lineWidth = 1
              var mid = Math.round((yTop + yBot) / 2) + 0.5
              ctx.beginPath(); ctx.moveTo(pad, mid); ctx.lineTo(width - pad, mid); ctx.stroke()
            }
            var n = series.length
            if (n < 2) return
            var start = Math.max(0, n - 12)
            var count = n - start
            var step = (width - pad * 2) / 11
            var xs = new Array(count), ys = new Array(count)
            for (var i = 0; i < count; i++) {
              var v = Math.max(0, Math.min(100, series[start + i] || 0)) / 100
              xs[i] = pad + (12 - count + i) * step
              ys[i] = yBot - v * (yBot - yTop)
            }
            var fillG = ctx.createLinearGradient(0, yTop, 0, yBot)
            fillG.addColorStop(0.00, Qt.rgba(critCol.r, critCol.g, critCol.b, 0.32))
            fillG.addColorStop(0.18, Qt.rgba(critCol.r, critCol.g, critCol.b, 0.26))
            fillG.addColorStop(0.32, Qt.rgba(warnCol.r, warnCol.g, warnCol.b, 0.24))
            fillG.addColorStop(0.48, Qt.rgba(acCol.r, acCol.g, acCol.b, 0.20))
            fillG.addColorStop(1.00, Qt.rgba(acCol.r, acCol.g, acCol.b, 0.03))
            ctx.beginPath()
            ctx.moveTo(xs[0], ys[0])
            for (var j = 1; j < count; j++) ctx.lineTo(xs[j], ys[j])
            ctx.lineTo(xs[count - 1], yBot)
            ctx.lineTo(xs[0], yBot)
            ctx.closePath()
            ctx.fillStyle = fillG
            ctx.fill()

            var strokeG = ctx.createLinearGradient(0, yTop, 0, yBot)
            strokeG.addColorStop(0.00, critCol)
            strokeG.addColorStop(0.16, critCol)
            strokeG.addColorStop(0.24, warnCol)
            strokeG.addColorStop(0.38, warnCol)
            strokeG.addColorStop(0.46, acCol)
            strokeG.addColorStop(1.00, acCol)
            ctx.strokeStyle = strokeG
            ctx.lineWidth = 1.4
            ctx.lineJoin = "round"
            ctx.beginPath()
            ctx.moveTo(xs[0], ys[0])
            for (var k = 1; k < count; k++) ctx.lineTo(xs[k], ys[k])
            ctx.stroke()
          }
        }
      }
    }

    Rectangle {
      visible: root.frozenCount > 0
      anchors.right: parent.right
      anchors.top: parent.top
      width: 14; height: 14; radius: 7
      color: "#ff3b30"
      Text {
        id: barBadgeTxt
        textFormat: Text.PlainText
        x: 0
        width: parent.width
        y: typo.capY(parent.height, barBadgeTxt)
        horizontalAlignment: Text.AlignHCenter
        text: root.frozenCount > 9 ? "9+" : String(root.frozenCount)
        color: "#ffffff"
        font.family: Style.font.family
        font.pixelSize: 8
        font.bold: true
      }
    }
  }

  MouseArea {
    anchors.fill: parent
    hoverEnabled: true
    onClicked: function(mouse) {
      if (mouse.button === Qt.LeftButton) {
        root.writePopupState(!root.popupOpen)
        if (root.veilOwner && !root.popupOpen && !root.streamAlive) root.refresh()
      }
    }
  }

  Component.onCompleted: {
    root.veilOwner = Shared.register(root)
    if (root.veilOwner) {
      Quickshell.execDetached([root.lightPath, "popup", Shared.popupOpen ? "1" : "0"])
      root.refresh()
    }
  }
}
