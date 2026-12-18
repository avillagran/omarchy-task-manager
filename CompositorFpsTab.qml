// Live Compositor FPS & Frame-Time Lab tab for Omarchy Task Manager.
// - Zero idle cost: FrameAnimation and hyprctl snapshot polling run ONLY while
//   this tab is visible (`active === true`).
// - Uses QtQuick FrameAnimation (backed by Wayland wl_surface.frame) to measure
//   real compositor frame pacing (FPS, 1% low, p50/p95/max ms, >16.7ms drops).
// - Provides non-destructive runtime Hyprland toggles via `hyprctl eval` (with
//   `hyprctl keyword` fallback) for live A/B performance testing.
import QtQuick 6.11
import QtQuick.Layouts
import Quickshell.Io

Item {
  id: tab

  property bool active: false
  property bool animate: true
  property bool streamFed: false
  property bool streamUp: false
  property string binPath: ""
  property bool engineFull: false
  property string screenName: ""
  onScreenNameChanged: if (tab.active) tab.refreshHypr()
  signal snapshotRequested(int seq)
  property int _optSeq: 0
  property var _pendingOpts: ({})
  property int _probeGen: 0
  property color textColor: "#c0caf5"
  property color accentColor: "#9ece6a"
  property color bgColor: "transparent"
  property color borderColor: "#414868"
  property color warnColor: "#e0af68"
  property color critColor: "#f7768e"
  property string uiFont: "sans-serif"
  property string monoFont: "monospace"
  property int captionSize: 10
  property int bodySize: 12
  property var trFn: function(k) { return k }
  // Keyboard navigation index for Hyprland live toggle chips (-1 = none focused).
  property int selOptIdx: -1
  function handleKey(ev) {
    var n = tab.controlDefs ? tab.controlDefs.length : 0
    if (ev.key === Qt.Key_P) {
      tab.paused = !tab.paused
      ev.accepted = true; return true
    }
    if (ev.key === Qt.Key_C || ev.key === Qt.Key_Backspace) {
      tab.resetTelemetry()
      ev.accepted = true; return true
    }
    if (ev.key === Qt.Key_R && (ev.modifiers & Qt.ShiftModifier)) {
      tab.reloadHyprConfig()
      ev.accepted = true; return true
    }
    if (n > 0 && (ev.key === Qt.Key_Right || ev.key === Qt.Key_Down)) {
      tab.selOptIdx = (tab.selOptIdx < 0) ? 0 : (tab.selOptIdx + 1) % n
      if (scroll.contentHeight > scroll.height)
        scroll.contentY = Math.min(scroll.contentHeight - scroll.height, Math.max(0, ctrlCard.y - 24))
      ev.accepted = true; return true
    }
    if (n > 0 && (ev.key === Qt.Key_Left || ev.key === Qt.Key_Up)) {
      tab.selOptIdx = (tab.selOptIdx <= 0) ? (n - 1) : (tab.selOptIdx - 1)
      if (scroll.contentHeight > scroll.height)
        scroll.contentY = Math.min(scroll.contentHeight - scroll.height, Math.max(0, ctrlCard.y - 24))
      ev.accepted = true; return true
    }
    if (ev.key === Qt.Key_Return || ev.key === Qt.Key_Enter || ev.key === Qt.Key_Space) {
      if (tab.selOptIdx >= 0 && tab.selOptIdx < n) {
        tab.toggleOpt(tab.controlDefs[tab.selOptIdx])
      } else if (ev.key === Qt.Key_Space) {
        tab.paused = !tab.paused
      }
      ev.accepted = true; return true
    }
    return false
  }

  Typo {
    id: typo
    family: tab.uiFont
    dpr: Screen.devicePixelRatio || 1
  }

  function tr(k) { return trFn ? trFn(k) : k }
  function dimText(a) { return Qt.rgba(textColor.r, textColor.g, textColor.b, a) }
  function tint(c, a) { return Qt.rgba(c.r, c.g, c.b, a) }

  // Fritsch-Carlson monotone cubic Hermite tangents (same curve engine as GpuView/ActivityGraph).
  function smoothTangents(ys) {
    var n = ys.length
    var m = new Array(n)
    if (n < 2) { if (n === 1) m[0] = 0; return m }
    var d = new Array(n - 1)
    for (var i = 0; i < n - 1; i++) d[i] = ys[i + 1] - ys[i]
    m[0] = d[0]
    m[n - 1] = d[n - 2]
    for (var j = 1; j < n - 1; j++) {
      if (d[j - 1] * d[j] <= 0) m[j] = 0
      else m[j] = (2 * d[j - 1] * d[j]) / (d[j - 1] + d[j])
    }
    for (var k = 0; k < n - 1; k++) {
      if (Math.abs(d[k]) < 1e-6) {
        m[k] = 0
        m[k + 1] = 0
      } else {
        var a = m[k] / d[k], b = m[k + 1] / d[k]
        var s = a * a + b * b
        if (s > 9) {
          var tau = 3 / Math.sqrt(s)
          m[k] = tau * a * d[k]
          m[k + 1] = tau * b * d[k]
        }
      }
    }
    return m
  }
  function traceHermite(ctx, xAt, ys, m) {
    var n = ys.length
    if (n < 2) return
    ctx.moveTo(xAt(0), ys[0])
    for (var i = 0; i < n - 1; i++) {
      var x0 = xAt(i), x1 = xAt(i + 1), dx3 = (x1 - x0) / 3
      ctx.bezierCurveTo(x0 + dx3, ys[i] + m[i] / 3, x1 - dx3, ys[i + 1] - m[i + 1] / 3, x1, ys[i + 1])
    }
  }
  function hermiteTailY(ys, m, t) {
    var n = ys.length
    if (n === 0) return 0
    if (n === 1) return ys[0]
    var u = Math.max(0, Math.min(1, t))
    var mt = 1 - u
    var y0 = ys[n - 2], y1 = ys[n - 1]
    var c1 = y0 + m[n - 2] / 3, c2 = y1 - m[n - 1] / 3
    return mt * mt * mt * y0 + 3 * mt * mt * u * c1 + 3 * mt * u * u * c2 + u * u * u * y1
  }

  // --- Live FPS & Frame-Time state ------------------------------------------
  readonly property int historySlots: 60
  property bool paused: false
  property real targetHz: 120.0
  property real liveFps: 0.0
  property real avgFps: 0.0
  property real low1Fps: 0.0
  property real p50Ms: 0.0
  property real p95Ms: 0.0
  property real maxMs: 0.0
  property real drop60Pct: 0.0
  property int totalFrames: 0

  // Scrolling 200ms buckets: [{fps, avgMs, maxMs}], max historySlots+1 (61) so left edge glides off smoothly.
  property var history: []
  property real slideT: 1.0
  property double _lastSmoothPaintMs: 0
  property var _rollingDts: []
  property var _bucketDts: []
  property real _bucketElapsedMs: 0.0
  property bool _skipFirst: true

  function resetTelemetry() {
    history = []
    slideT = 1.0
    _lastSmoothPaintMs = 0
    _rollingDts = []
    _bucketDts = []
    _bucketElapsedMs = 0.0
    _skipFirst = true
    liveFps = 0.0
    avgFps = 0.0
    low1Fps = 0.0
    p50Ms = 0.0
    p95Ms = 0.0
    maxMs = 0.0
    drop60Pct = 0.0
    totalFrames = 0
    fpsCanvas.requestPaint()
    ftCanvas.requestPaint()
  }

  function fpsColor(v) {
    if (v <= 0) return dimText(0.6)
    var ratio = v / Math.max(30.0, targetHz)
    if (ratio >= 0.85) return accentColor
    if (ratio >= 0.55) return warnColor
    return critColor
  }

  function msColor(ms) {
    var budget = 1000.0 / Math.max(30.0, targetHz)
    if (ms <= budget * 1.15) return accentColor
    if (ms <= 16.8) return warnColor
    return critColor
  }

  onActiveChanged: {
    if (active) {
      _skipFirst = true
      _bucketDts = []
      _bucketElapsedMs = 0.0
      slideT = 1.0
      _lastSmoothPaintMs = 0
      refreshHypr()
    } else {
      slideT = 1.0
    }
  }
  onAnimateChanged: {
    if (!animate) {
      slideT = 1.0
      fpsCanvas.requestPaint()
      ftCanvas.requestPaint()
    }
  }
  onPausedChanged: {
    if (paused) {
      slideT = 1.0
      fpsCanvas.requestPaint()
      ftCanvas.requestPaint()
    }
  }

  FrameAnimation {
    id: frameTicker
    running: tab.active && !tab.paused
    onTriggered: {
      if (tab._skipFirst) {
        tab._skipFirst = false
        return
      }
      var dt = frameTime * 1000.0
      if (!(dt > 0.5 && dt < 500.0)) return

      tab._bucketDts.push(dt)
      tab._bucketElapsedMs += dt
      tab._rollingDts.push(dt)
      if (tab._rollingDts.length > 240) tab._rollingDts.shift()
      tab.totalFrames += 1

      if (tab._bucketElapsedMs >= 200.0 && tab._bucketDts.length > 0) {
        var bSum = 0.0
        var bMax = 0.0
        for (var i = 0; i < tab._bucketDts.length; i++) {
          var v = tab._bucketDts[i]
          bSum += v
          if (v > bMax) bMax = v
        }
        var bAvg = bSum / tab._bucketDts.length
        var bFps = bAvg > 0 ? (1000.0 / bAvg) : 0.0

        var nextHist = tab.history.slice()
        nextHist.push({ fps: bFps, avgMs: bAvg, maxMs: bMax })
        if (nextHist.length > tab.historySlots + 1) nextHist.shift()
        tab.history = nextHist
        tab.liveFps = bFps

        // Rolling stats over last <=240 frames
        var r = tab._rollingDts.slice().sort(function(a, b) { return a - b })
        var n = r.length
        if (n > 0) {
          var rSum = 0.0
          var over16 = 0
          for (var j = 0; j < n; j++) {
            rSum += r[j]
            if (r[j] > 16.7) over16++
          }
          tab.avgFps = 1000.0 / (rSum / n)
          tab.p50Ms = r[Math.min(n - 1, Math.floor(n * 0.50))]
          tab.p95Ms = r[Math.min(n - 1, Math.floor(n * 0.95))]
          tab.maxMs = r[n - 1]
          tab.drop60Pct = (over16 * 100.0) / n
          var worstCount = Math.max(1, Math.ceil(n * 0.01))
          var worstSum = 0.0
          for (var k = n - worstCount; k < n; k++) worstSum += r[k]
          tab.low1Fps = 1000.0 / (worstSum / worstCount)
        }

        tab._bucketDts = []
        tab._bucketElapsedMs = 0.0
        tab.slideT = tab.animate ? 0.0 : 1.0
        tab._lastSmoothPaintMs = Date.now()
        fpsCanvas.requestPaint()
        ftCanvas.requestPaint()
      } else if (tab.animate && tab.history.length >= 2) {
        // Continuous liquid oscilloscope scroll between 200ms buckets (~60fps cap).
        tab.slideT = Math.max(0.0, Math.min(1.0, tab._bucketElapsedMs / 200.0))
        var nowMs = Date.now()
        if ((nowMs - tab._lastSmoothPaintMs) >= 16) {
          tab._lastSmoothPaintMs = nowMs
          fpsCanvas.requestPaint()
          ftCanvas.requestPaint()
        }
      }
    }
  }

  // --- Hyprland runtime toggles & live snapshot -----------------------------
  property var optState: ({
    "debug:overlay": false,
    "debug:damage_blink": false,
    "decoration:blur:enabled": true,
    "decoration:blur:xray": false,
    "decoration:shadow:enabled": true,
    "render:cm_enabled": true,
    "render:direct_scanout": false,
    "render:new_render_scheduling": false,
    "animations:enabled": true
  })
  property string monitorSummary: ""
  property var pluginsList: []
  property var layersList: []
  property string statusToast: ""
  property bool hyprBusy: false
  property bool _rescanQueued: false

  readonly property var controlDefs: [
    { key: "debug:overlay",                labelKey: "fpsOptOverlay",   type: "bool",  luaTpl: "hl.config({ debug = { overlay = %V } })" },
    { key: "debug:damage_blink",           labelKey: "fpsOptDamage",    type: "bool",  luaTpl: "hl.config({ debug = { damage_blink = %V } })" },
    { key: "decoration:blur:enabled",      labelKey: "fpsOptBlur",      type: "bool",  luaTpl: "hl.config({ decoration = { blur = { enabled = %V } } })" },
    { key: "decoration:blur:xray",         labelKey: "fpsOptXray",      type: "bool",  luaTpl: "hl.config({ decoration = { blur = { xray = %V } } })" },
    { key: "decoration:shadow:enabled",    labelKey: "fpsOptShadow",    type: "bool",  luaTpl: "hl.config({ decoration = { shadow = { enabled = %V } } })" },
    { key: "render:cm_enabled",            labelKey: "fpsOptCm",        type: "bool",  luaTpl: "hl.config({ render = { cm_enabled = %V } })" },
    { key: "render:direct_scanout",        labelKey: "fpsOptScanout",   type: "int01", luaTpl: "hl.config({ render = { direct_scanout = %V } })" },
    { key: "render:new_render_scheduling", labelKey: "fpsOptSched",     type: "bool",  luaTpl: "hl.config({ render = { new_render_scheduling = %V } })" },
    { key: "animations:enabled",           labelKey: "fpsOptAnim",      type: "bool",  luaTpl: "hl.config({ animations = { enabled = %V } })" }
  ]

  function capped(bytes, seconds, argv) {
    return ["sh", "-c", "set -o pipefail; timeout -k 1 " + seconds + " \"$@\" 2>/dev/null | head -c " + (bytes + 1),
            "sh"].concat(argv)
  }

  function refreshHypr() {
    if (!tab.active) return
    if (tab.streamFed) {
      // Request a fresh snapshot without bumping _optSeq so in-flight toggleOpt
      // pending entries are never cleared prematurely by a manual refresh.
      tab.snapshotRequested(0)
      return
    }
    // When the owner NDJSON stream is already live, `f1` delivers the initial
    // snapshot in <1 ms — skip an unnecessary fallback fork.
    if (tab.streamUp) return
    if (probeProc.running) {
      tab._rescanQueued = true
      return
    }
    tab._probeGen = tab._probeGen + 1
    probeProc.running = true
  }

  function applySnapshot(d, ack) {
    if (!d || typeof d !== "object") return
    var mon = null
    if (tab.screenName && Array.isArray(d.monitors)) {
      for (var i = 0; i < d.monitors.length; i++) {
        if (d.monitors[i] && d.monitors[i].name === tab.screenName) {
          mon = d.monitors[i]
          break
        }
      }
    }
    if (!mon) mon = d.monitor
    if (mon) {
      var hz = Number(mon.hz) || 60.0
      if (hz >= 24.0 && hz <= 500.0) tab.targetHz = hz
      tab.monitorSummary = mon.name + " · " + mon.w + "×" + mon.h
        + " @ " + Math.round(hz) + " Hz · " + mon.scale + "×"
    }
    if (d.opts) {
      var now = Date.now()
      var st = Object.assign({}, tab.optState)
      var pend = Object.assign({}, tab._pendingOpts)
      var ackNum = (typeof ack === "number" && isFinite(ack)) ? ack : 0
      // Expire stale pending entries even if Hyprland omitted that option key.
      for (var pk in pend) {
        if ((now - pend[pk].ts) >= 3000) delete pend[pk]
      }
      for (var k in d.opts) {
        var p = pend[k]
        if (p) {
          if (ackNum >= p.seq) {
            delete pend[k]
            st[k] = !!d.opts[k]
          }
          // Still awaiting ack for optimistic toggle: keep optimistic chip state.
        } else {
          st[k] = !!d.opts[k]
        }
      }
      tab._pendingOpts = pend
      tab.optState = st
    }
    tab.pluginsList = Array.isArray(d.plugins) ? d.plugins.slice(0, 12) : []
    tab.layersList = Array.isArray(d.layers) ? d.layers.slice(0, 8) : []
  }

  function toggleOpt(def) {
    if (!def || toggleProc.running) return
    var next = !tab.optState[def.key]
    var luaVal = def.type === "int01" ? (next ? "1" : "0") : (next ? "true" : "false")
    var kwVal = def.type === "int01" ? (next ? "1" : "0") : (next ? "true" : "false")
    var luaExpr = def.luaTpl.replace("%V", luaVal)
    // Optimistic UI update guarded by monotonic optSeq & probeGen so in-flight
    // probes or stream frames sampled before `hyprctl eval` finishes never flip back.
    tab._optSeq = tab._optSeq + 1
    tab._probeGen = tab._probeGen + 1
    var pend = Object.assign({}, tab._pendingOpts)
    pend[def.key] = { seq: tab._optSeq, ts: Date.now() }
    tab._pendingOpts = pend
    var st = Object.assign({}, tab.optState)
    st[def.key] = next
    tab.optState = st
    tab.hyprBusy = true
    toggleProc.command = tab.capped(4096, 4, [
      "sh", "-c",
      "out=$(hyprctl eval \"$1\" 2>/dev/null); case \"$out\" in ok*) exit 0;; *) hyprctl keyword \"$2\" \"$3\" >/dev/null 2>&1;; esac",
      "sh", luaExpr, def.key, kwVal
    ])
    toggleProc.running = true
  }

  function reloadHyprConfig() {
    if (toggleProc.running) return
    tab.hyprBusy = true
    tab.statusToast = tab.tr("fpsReloading")
    tab._optSeq = tab._optSeq + 1
    tab._probeGen = tab._probeGen + 1
    tab._pendingOpts = ({})
    toggleProc.command = tab.capped(4096, 6, ["hyprctl", "reload", "config-only"])
    toggleProc.running = true
  }

  Timer {
    interval: 2500
    repeat: true
    running: tab.active && !tab.streamFed && !tab.streamUp
    onTriggered: tab.refreshHypr()
  }

  Timer {
    id: toastClear
    interval: 2200
    onTriggered: tab.statusToast = ""
  }

  Process {
    id: toggleProc
    running: false
    stdout: StdioCollector { waitForEnd: true }
    onExited: {
      tab.hyprBusy = false
      if (tab.statusToast !== "") toastClear.restart()
      if (tab.streamFed) {
        tab.snapshotRequested(tab._optSeq)
      } else {
        tab._probeGen = tab._probeGen + 1
        tab.refreshHypr()
      }
    }
  }

  // Fallback read-only snapshot (only when NDJSON stream is unavailable):
  // uses pure-Rust `task-manager fps` (~0.08 ms, 1 binary) when available,
  // keeping the Python probe only for the legacy Python-only fallback.
  Process {
    id: probeProc
    running: false
    property int startedGen: 0
    property int startedSeq: 0
    onRunningChanged: {
      if (running) {
        startedGen = tab._probeGen
        startedSeq = tab._optSeq
      }
    }
    command: (tab.engineFull && tab.binPath !== "")
      ? tab.capped(65536, 4, [tab.binPath, "fps"])
      : tab.capped(65536, 4, [
      "/usr/bin/python3", "-I", "-B", "-c",
      "import json, os, select, signal, subprocess, time\n" +
      "def run(args, cap=262144, secs=2.0):\n" +
      "  try:\n" +
      "    p = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, close_fds=True, start_new_session=True)\n" +
      "  except OSError:\n" +
      "    return ''\n" +
      "  fd = p.stdout.fileno(); os.set_blocking(fd, False); buf = bytearray(); end = time.monotonic() + secs\n" +
      "  try:\n" +
      "    while len(buf) < cap:\n" +
      "      rem = end - time.monotonic()\n" +
      "      if rem <= 0: break\n" +
      "      r, _, _ = select.select([fd], [], [], min(0.05, rem))\n" +
      "      if not r:\n" +
      "        if p.poll() is not None: break\n" +
      "        continue\n" +
      "      chunk = os.read(fd, min(16384, cap - len(buf)))\n" +
      "      if not chunk: break\n" +
      "      buf.extend(chunk)\n" +
      "  except OSError:\n" +
      "    pass\n" +
      "  finally:\n" +
      "    try: p.stdout.close()\n" +
      "    except OSError: pass\n" +
      "    if p.poll() is None:\n" +
      "      try: os.killpg(p.pid, signal.SIGKILL)\n" +
      "      except OSError: pass\n" +
      "    try: p.wait(timeout=0.5)\n" +
      "    except Exception: pass\n" +
      "  return buf.decode('utf-8', 'replace') if p.returncode == 0 else ''\n" +
      "out = {'monitor': None, 'opts': {}, 'plugins': [], 'layers': []}\n" +
      "try:\n" +
      "  mons = json.loads(run(['hyprctl', 'monitors', '-j']) or '[]')\n" +
      "  m = next((x for x in mons if x.get('focused')), mons[0] if mons else None)\n" +
      "  if m:\n" +
      "    out['monitor'] = {'name': m.get('name',''), 'w': m.get('width',0), 'h': m.get('height',0), 'hz': m.get('refreshRate',60.0), 'scale': m.get('scale',1)}\n" +
      "except Exception:\n" +
      "  pass\n" +
      "for k in ['debug:overlay','debug:damage_blink','decoration:blur:enabled','decoration:blur:xray','decoration:shadow:enabled','render:cm_enabled','render:direct_scanout','render:new_render_scheduling','animations:enabled']:\n" +
      "  try:\n" +
      "    j = json.loads(run(['hyprctl', 'getoption', k, '-j']) or '{}')\n" +
      "    if 'bool' in j: out['opts'][k] = bool(j['bool'])\n" +
      "    elif 'int' in j: out['opts'][k] = int(j['int']) != 0\n" +
      "  except Exception:\n" +
      "    pass\n" +
      "pl = run(['hyprctl', 'plugin', 'list'])\n" +
      "for line in pl.splitlines():\n" +
      "  s = line.strip()\n" +
      "  if s.startswith('Plugin '):\n" +
      "    name = s[7:].split(' by ', 1)[0].strip()\n" +
      "    if name: out['plugins'].append(name)\n" +
      "try:\n" +
      "  ld = json.loads(run(['hyprctl', 'layers', '-j']) or '{}')\n" +
      "  mon_name = out['monitor']['name'] if out['monitor'] else ''\n" +
      "  mv = ld.get(mon_name) or (next(iter(ld.values())) if ld else {})\n" +
      "  rows = []\n" +
      "  for lvl, items in (mv.get('levels') or {}).items():\n" +
      "    for s in items:\n" +
      "      w = int(s.get('w') or 0); h = int(s.get('h') or 0)\n" +
      "      rows.append({'ns': str(s.get('namespace') or ''), 'w': w, 'h': h, 'lvl': str(lvl), 'area': w*h})\n" +
      "  rows.sort(key=lambda r: -r['area'])\n" +
      "  out['layers'] = rows[:8]\n" +
      "except Exception:\n" +
      "  pass\n" +
      "print(json.dumps(out))\n"
    ])
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var raw = (text || "").trim()
        if (!tab.streamFed && raw.length > 0 && raw.length <= 65536 && probeProc.startedGen === tab._probeGen) {
          try {
            tab.applySnapshot(JSON.parse(raw), probeProc.startedSeq)
          } catch (e) {}
        }
        if (tab._rescanQueued) {
          tab._rescanQueued = false
          Qt.callLater(tab.refreshHypr)
        }
      }
    }
  }

  // --- Layout ---------------------------------------------------------------
  Flickable {
    id: scroll
    anchors.fill: parent
    clip: true
    contentWidth: width
    contentHeight: contentCol.implicitHeight + 6
    boundsBehavior: Flickable.StopAtBounds
    flickableDirection: Flickable.VerticalFlick

    Column {
      id: contentCol
      width: scroll.width - (scroll.contentHeight > scroll.height + 1 ? 10 : 0)
      spacing: 8

      // 1) KPI Strip (4 compact metric tiles)
      GridLayout {
        width: parent.width
        columns: 4
        columnSpacing: 6
        rowSpacing: 6

        component KpiTile: Rectangle {
          id: tile
          property string label: ""
          property string value: "—"
          property string sub: ""
          property color valColor: tab.textColor
          Layout.fillWidth: true
          implicitHeight: tileCol.implicitHeight + 14
          radius: 7
          color: Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.05)
          border.width: 1
          border.color: Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.55)
          Column {
            id: tileCol
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            anchors.leftMargin: 8
            anchors.rightMargin: 8
            spacing: 2
            Text {
              textFormat: Text.PlainText
              text: tile.label
              color: tab.dimText(0.58)
              font.family: tab.uiFont
              font.pixelSize: Math.max(9, tab.captionSize - 1)
              font.bold: true
            }
            Text {
              textFormat: Text.PlainText
              text: tile.value
              color: tile.valColor
              font.family: tab.monoFont
              font.pixelSize: tab.bodySize + 3
              font.bold: true
            }
            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: tile.sub
              color: tab.dimText(0.55)
              font.family: tab.uiFont
              font.pixelSize: Math.max(9, tab.captionSize - 1)
              elide: Text.ElideRight
            }
          }
        }

        KpiTile {
          label: tab.tr("fpsKpiLive")
          value: tab.totalFrames > 0 ? tab.liveFps.toFixed(1) : "—"
          sub: tab.totalFrames > 0 ? (tab.tr("fpsAvg") + " " + tab.avgFps.toFixed(1) + " / " + Math.round(tab.targetHz) + "Hz") : (Math.round(tab.targetHz) + " Hz")
          valColor: tab.fpsColor(tab.liveFps)
        }
        KpiTile {
          label: "1% LOW"
          value: tab.totalFrames > 0 ? tab.low1Fps.toFixed(1) : "—"
          sub: tab.totalFrames > 0 ? (tab.tr("fpsMaxSpike") + " " + tab.maxMs.toFixed(1) + "ms") : "—"
          valColor: tab.fpsColor(tab.low1Fps)
        }
        KpiTile {
          label: "P50 / P95"
          value: tab.totalFrames > 0 ? (tab.p50Ms.toFixed(1) + "ms") : "—"
          sub: tab.totalFrames > 0 ? ("p95 " + tab.p95Ms.toFixed(1) + "ms · " + (1000.0 / tab.targetHz).toFixed(1) + "ms") : "—"
          valColor: tab.totalFrames > 0 ? tab.msColor(tab.p50Ms) : tab.dimText(0.6)
        }
        KpiTile {
          label: "> 16.7 MS"
          value: tab.totalFrames > 0 ? (tab.drop60Pct.toFixed(0) + "%") : "—"
          sub: tab.totalFrames + " " + tab.tr("fpsFrames")
          valColor: tab.totalFrames === 0 ? tab.dimText(0.6)
                    : (tab.drop60Pct > 10 ? tab.critColor : (tab.drop60Pct > 2 ? tab.warnColor : tab.accentColor))
        }
      }

      // 2) Dual Live Graph Card (FPS + Frame Time ms)
      Rectangle {
        width: parent.width
        implicitHeight: graphCardCol.implicitHeight + 16
        radius: 8
        color: Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.04)
        border.width: 1
        border.color: Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.55)

        Column {
          id: graphCardCol
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.top: parent.top
          anchors.margins: 8
          spacing: 6

          // Header + Pause / Reset actions
          RowLayout {
            width: parent.width
            spacing: 6
            Text {
              textFormat: Text.PlainText
              text: tab.tr("fpsGraphTitle")
              color: tab.dimText(0.85)
              font.family: tab.uiFont
              font.pixelSize: 11
              font.bold: true
            }
            Text {
              textFormat: Text.PlainText
              Layout.fillWidth: true
              text: tab.monitorSummary
              color: tab.dimText(0.55)
              font.family: tab.monoFont
              font.pixelSize: 10
              elide: Text.ElideRight
            }
            // Pause / Resume chip
            Rectangle {
              readonly property int padX: 7
              implicitHeight: Math.max(20, Math.round(tab.captionSize * 2.0))
              implicitWidth: Math.ceil(pauseLbl.implicitWidth) + 2 * padX
              radius: 4
              color: tab.paused
                     ? Qt.rgba(tab.warnColor.r, tab.warnColor.g, tab.warnColor.b, 0.22)
                     : pauseMa.containsMouse ? Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.12)
                                             : Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.06)
              border.width: 1
              border.color: tab.paused ? tab.warnColor : Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.5)
              Text {
                id: pauseLbl
                textFormat: Text.PlainText
                x: parent.padX
                width: Math.max(0, parent.width - 2 * parent.padX)
                y: typo.capY(parent.height, pauseLbl)
                horizontalAlignment: Text.AlignHCenter
                text: tab.paused ? tab.tr("fpsResume") : tab.tr("fpsPause")
                color: tab.paused ? tab.warnColor : tab.dimText(0.85)
                font.family: tab.uiFont
                font.pixelSize: tab.captionSize
              }
              MouseArea {
                id: pauseMa
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: {
                  tab.paused = !tab.paused
                  if (!tab.paused) tab._skipFirst = true
                }
              }
            }
            // Reset graph chip
            Rectangle {
              readonly property int padX: 7
              implicitHeight: Math.max(20, Math.round(tab.captionSize * 2.0))
              implicitWidth: Math.ceil(rstLbl.implicitWidth) + 2 * padX
              radius: 4
              color: rstMa.containsMouse ? Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.12)
                                         : Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.06)
              border.width: 1
              border.color: Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.5)
              Text {
                id: rstLbl
                textFormat: Text.PlainText
                x: parent.padX
                width: Math.max(0, parent.width - 2 * parent.padX)
                y: typo.capY(parent.height, rstLbl)
                horizontalAlignment: Text.AlignHCenter
                text: tab.tr("fpsReset")
                color: tab.dimText(0.85)
                font.family: tab.uiFont
                font.pixelSize: tab.captionSize
              }
              MouseArea {
                id: rstMa
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: tab.resetTelemetry()
              }
            }
          }

          // FPS Canvas — GPU-style smooth Monotone Hermite oscilloscope
          Canvas {
            id: fpsCanvas
            width: parent.width
            height: 92
            onWidthChanged: requestPaint()
            onPaint: {
              var ctx = getContext("2d")
              ctx.reset()
              var w = width, h = height
              if (w <= 8 || h <= 12) return
              var fg = tab.textColor
              var ac = tab.accentColor
              var bg = tab.bgColor
              var wn = tab.warnColor
              var cr = tab.critColor
              var maxFps = Math.max(125.0, Math.ceil(tab.targetHz * 1.08))
              var y0 = 7, y1 = Math.max(y0 + 1, h - 1.5)
              var xr = Math.max(2, w - 6)
              var slots = tab.historySlots
              var xStep = xr / Math.max(1, slots - 1)

              function yOf(v) { return y1 - Math.min(maxFps, Math.max(0, v)) / maxFps * (y1 - y0) }

              // Crisp horizontal rules (0% baseline strongest, quarters faint)
              ctx.lineWidth = 1
              for (var g = 0; g <= 4; g++) {
                var gy = Math.round(yOf(maxFps * g / 4)) + 0.5
                ctx.strokeStyle = tab.tint(fg, g === 0 ? 0.26 : ((g === 2 || g === 4) ? 0.11 : 0.055))
                ctx.beginPath(); ctx.moveTo(0, gy); ctx.lineTo(w, gy); ctx.stroke()
              }
              // Vertical time divisions every 3s (15 buckets @ 200ms)
              ctx.strokeStyle = tab.tint(fg, 0.05)
              for (var d = 15; d < slots; d += 15) {
                var gx = Math.round(xr - d * xStep) + 0.5
                ctx.beginPath(); ctx.moveTo(gx, y0); ctx.lineTo(gx, y1); ctx.stroke()
              }

              // Reference dashed lines: targetHz + 60Hz
              ctx.setLineDash([4, 4])
              var yTarget = Math.round(yOf(tab.targetHz)) + 0.5
              ctx.strokeStyle = tab.tint(ac, 0.50)
              ctx.beginPath(); ctx.moveTo(0, yTarget); ctx.lineTo(xr, yTarget); ctx.stroke()
              if (tab.targetHz > 75) {
                var y60 = Math.round(yOf(60)) + 0.5
                ctx.strokeStyle = tab.tint(wn, 0.45)
                ctx.beginPath(); ctx.moveTo(0, y60); ctx.lineTo(xr, y60); ctx.stroke()
              }
              ctx.setLineDash([])

              // Reference labels (placed clear of the top rule and curve)
              ctx.font = "10px " + tab.monoFont
              ctx.textAlign = "left"
              ctx.textBaseline = "top"
              ctx.fillStyle = tab.tint(ac, 0.85)
              ctx.fillText(Math.round(tab.targetHz) + " FPS", 4, yTarget < 14 ? yTarget + 3 : yTarget - 13)
              if (tab.targetHz > 75) {
                ctx.fillStyle = tab.tint(wn, 0.85)
                ctx.fillText("60 FPS", 4, yOf(60) - 13)
              }

              var arr = tab.history || []
              var n = arr.length
              if (n < 2) return
              var shift = (1.0 - tab.slideT) * xStep
              var xAt = function(i) { return xr - (n - 1 - i) * xStep + shift }

              var ys = new Array(n)
              for (var i = 0; i < n; i++) ys[i] = yOf(arr[i].fps)
              var m = tab.smoothTangents(ys)

              // Inverted threshold gradient for FPS: high (>=85% targetHz) is accent,
              // mid dips (55-80% targetHz) turn warning, severe dips (<50%) turn urgent.
              var stopOf = function(fpsVal) {
                return Math.max(0.0, Math.min(1.0, (yOf(fpsVal) - y0) / Math.max(1, y1 - y0)))
              }
              var sHigh = stopOf(tab.targetHz * 0.85)
              var sMidTop = Math.max(sHigh + 0.02, stopOf(tab.targetHz * 0.76))
              var sMidBot = Math.max(sMidTop + 0.02, stopOf(tab.targetHz * 0.56))
              var sLow = Math.max(sMidBot + 0.02, stopOf(tab.targetHz * 0.46))

              var grad = ctx.createLinearGradient(0, y0, 0, y1)
              grad.addColorStop(0.0, tab.tint(ac, 0.34))
              grad.addColorStop(Math.min(0.95, sHigh), tab.tint(ac, 0.24))
              grad.addColorStop(Math.min(0.97, sMidBot), tab.tint(wn, 0.16))
              grad.addColorStop(1.0, tab.tint(cr, 0.04))

              var fpsStroke = ctx.createLinearGradient(0, y0, 0, y1)
              fpsStroke.addColorStop(0.0, ac)
              fpsStroke.addColorStop(Math.min(0.92, sHigh), ac)
              fpsStroke.addColorStop(Math.min(0.95, sMidTop), wn)
              fpsStroke.addColorStop(Math.min(0.97, sMidBot), wn)
              fpsStroke.addColorStop(Math.min(0.99, sLow), cr)
              fpsStroke.addColorStop(1.0, cr)

              ctx.save()
              ctx.beginPath()
              ctx.rect(0, 0, xr + 0.5, h)
              ctx.clip()

              // Smooth gradient area under curve
              ctx.beginPath()
              tab.traceHermite(ctx, xAt, ys, m)
              ctx.lineTo(xAt(n - 1), y1)
              ctx.lineTo(xAt(0), y1)
              ctx.closePath()
              ctx.fillStyle = grad
              ctx.fill()

              // Main smooth FPS stroke (only dips turn yellow/red)
              ctx.strokeStyle = fpsStroke
              ctx.lineWidth = 2
              ctx.lineJoin = "round"
              ctx.beginPath()
              tab.traceHermite(ctx, xAt, ys, m)
              ctx.stroke()

              // Highlight severe dips (<55% of refresh)
              for (var k = 0; k < n; k++) {
                if (arr[k].fps < tab.targetHz * 0.55) {
                  ctx.fillStyle = arr[k].fps < tab.targetHz * 0.4 ? cr : wn
                  ctx.beginPath()
                  ctx.arc(xAt(k), ys[k], 2.5, 0, Math.PI * 2, false)
                  ctx.fill()
                }
              }
              ctx.restore()

              // Live glowing tip marker glued to curve tip at x = xr
              var ly = tab.hermiteTailY(ys, m, tab.slideT)
              var tipCol = tab.fpsColor(tab.liveFps > 0 ? tab.liveFps : arr[n - 1].fps)
              ctx.fillStyle = tab.tint(tipCol, 0.22)
              ctx.beginPath(); ctx.arc(xr, ly, 6.5, 0, Math.PI * 2, false); ctx.fill()
              if (bg.a > 0) {
                ctx.fillStyle = bg
                ctx.beginPath(); ctx.arc(xr, ly, 4.2, 0, Math.PI * 2, false); ctx.fill()
              }
              ctx.fillStyle = tipCol
              ctx.beginPath(); ctx.arc(xr, ly, 2.9, 0, Math.PI * 2, false); ctx.fill()
            }
          }

          // Frame Time (ms) Canvas: smooth Hermite avg curve + spike stems
          RowLayout {
            width: parent.width
            Text {
              textFormat: Text.PlainText
              text: tab.tr("fpsFrameTimeTitle")
              color: tab.dimText(0.65)
              font.family: tab.uiFont
              font.pixelSize: 10
            }
            Item { Layout.fillWidth: true; height: 1 }
            Text {
              textFormat: Text.PlainText
              text: "● avg   │ max spike"
              color: tab.dimText(0.5)
              font.family: tab.monoFont
              font.pixelSize: 9
            }
          }

          Canvas {
            id: ftCanvas
            width: parent.width
            height: 76
            onWidthChanged: requestPaint()
            onPaint: {
              var ctx = getContext("2d")
              ctx.reset()
              var w = width, h = height
              if (w <= 8 || h <= 12) return
              var fg = tab.textColor
              var ac = tab.accentColor
              var bg = tab.bgColor
              var wn = tab.warnColor
              var cr = tab.critColor
              var maxScale = 45.0
              var arr = tab.history || []
              var n = arr.length
              for (var mi = 0; mi < n; mi++) {
                if (arr[mi].maxMs > maxScale) maxScale = Math.min(100.0, Math.ceil(arr[mi].maxMs / 10.0) * 10.0)
              }
              var y0 = 6, y1 = Math.max(y0 + 1, h - 1.5)
              var xr = Math.max(2, w - 6)
              var slots = tab.historySlots
              var xStep = xr / Math.max(1, slots - 1)

              function yOf(ms) { return y1 - Math.min(maxScale, Math.max(0, ms)) / maxScale * (y1 - y0) }

              // Horizontal rules + baseline
              ctx.lineWidth = 1
              for (var g = 0; g <= 2; g++) {
                var gy = Math.round(yOf(maxScale * g / 2)) + 0.5
                ctx.strokeStyle = tab.tint(fg, g === 0 ? 0.26 : 0.08)
                ctx.beginPath(); ctx.moveTo(0, gy); ctx.lineTo(w, gy); ctx.stroke()
              }
              // Vertical time divisions matching FPS graph above
              ctx.strokeStyle = tab.tint(fg, 0.05)
              for (var d = 15; d < slots; d += 15) {
                var gx = Math.round(xr - d * xStep) + 0.5
                ctx.beginPath(); ctx.moveTo(gx, y0); ctx.lineTo(gx, y1); ctx.stroke()
              }

              var budget = 1000.0 / Math.max(30.0, tab.targetHz)
              ctx.setLineDash([4, 4])
              ctx.strokeStyle = tab.tint(ac, 0.48)
              var yb = Math.round(yOf(budget)) + 0.5
              ctx.beginPath(); ctx.moveTo(0, yb); ctx.lineTo(xr, yb); ctx.stroke()
              ctx.strokeStyle = tab.tint(wn, 0.48)
              var y16 = Math.round(yOf(16.67)) + 0.5
              ctx.beginPath(); ctx.moveTo(0, y16); ctx.lineTo(xr, y16); ctx.stroke()
              ctx.setLineDash([])

              ctx.font = "9px " + tab.monoFont
              ctx.textBaseline = "top"
              ctx.textAlign = "left"
              ctx.fillStyle = tab.tint(wn, 0.85)
              ctx.fillText("16.7ms", 4, Math.max(2, y16 - 12))
              ctx.textAlign = "right"
              ctx.fillStyle = tab.tint(fg, 0.52)
              ctx.fillText(Math.round(maxScale) + "ms", xr - 2, y0 + 2)
              ctx.textAlign = "left"

              if (n < 2) return
              var shift = (1.0 - tab.slideT) * xStep
              var xAt = function(i) { return xr - (n - 1 - i) * xStep + shift }

              var ys = new Array(n)
              for (var i = 0; i < n; i++) ys[i] = yOf(arr[i].avgMs)
              var m = tab.smoothTangents(ys)

              var grad = ctx.createLinearGradient(0, y0, 0, y1)
              grad.addColorStop(0.0, tab.tint(fg, 0.16))
              grad.addColorStop(1.0, tab.tint(fg, 0.01))

              ctx.save()
              ctx.beginPath()
              ctx.rect(0, 0, xr + 0.5, h)
              ctx.clip()

              // Spike stems from avgMs up to maxMs
              for (var s = 0; s < n; s++) {
                var sx = xAt(s)
                var yAvg = ys[s]
                var yMax = yOf(arr[s].maxMs)
                if (arr[s].maxMs > arr[s].avgMs + 1.5) {
                  ctx.strokeStyle = tab.tint(cr, 0.55)
                  ctx.lineWidth = 1.4
                  ctx.beginPath(); ctx.moveTo(sx, yAvg); ctx.lineTo(sx, yMax); ctx.stroke()
                  ctx.fillStyle = arr[s].maxMs > 25 ? cr : wn
                  ctx.beginPath(); ctx.arc(sx, yMax, arr[s].maxMs > 25 ? 2.6 : 1.8, 0, Math.PI * 2, false); ctx.fill()
                }
              }

              // Soft fill under smooth avg frame-time curve
              ctx.beginPath()
              tab.traceHermite(ctx, xAt, ys, m)
              ctx.lineTo(xAt(n - 1), y1)
              ctx.lineTo(xAt(0), y1)
              ctx.closePath()
              ctx.fillStyle = grad
              ctx.fill()

              // Smooth avg frame-time stroke
              ctx.strokeStyle = tab.tint(fg, 0.82)
              ctx.lineWidth = 1.8
              ctx.lineJoin = "round"
              ctx.beginPath()
              tab.traceHermite(ctx, xAt, ys, m)
              ctx.stroke()
              ctx.restore()

              // Live tip marker on avg frame-time curve
              var ly = tab.hermiteTailY(ys, m, tab.slideT)
              var ftCol = tab.msColor(arr[n - 1].avgMs)
              ctx.fillStyle = tab.tint(ftCol, 0.22)
              ctx.beginPath(); ctx.arc(xr, ly, 5.2, 0, Math.PI * 2, false); ctx.fill()
              if (bg.a > 0) {
                ctx.fillStyle = bg
                ctx.beginPath(); ctx.arc(xr, ly, 3.4, 0, Math.PI * 2, false); ctx.fill()
              }
              ctx.fillStyle = ftCol
              ctx.beginPath(); ctx.arc(xr, ly, 2.3, 0, Math.PI * 2, false); ctx.fill()
            }
          }
        }
      }

      // 3) Live Hyprland Runtime Toggles (A/B debug & render options)
      Rectangle {
        id: ctrlCard
        width: parent.width
        implicitHeight: ctrlCol.implicitHeight + 16
        radius: 8
        color: Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.04)
        border.width: 1
        border.color: Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.55)

        Column {
          id: ctrlCol
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.top: parent.top
          anchors.margins: 8
          spacing: 8

          RowLayout {
            width: parent.width
            spacing: 6
            Text {
              textFormat: Text.PlainText
              text: tab.tr("fpsControlsTitle")
              color: tab.dimText(0.85)
              font.family: tab.uiFont
              font.pixelSize: 11
              font.bold: true
            }
            Text {
              textFormat: Text.PlainText
              Layout.fillWidth: true
              text: tab.statusToast !== "" ? tab.statusToast : tab.tr("fpsControlsHint")
              color: tab.statusToast !== "" ? tab.accentColor : tab.dimText(0.50)
              font.family: tab.uiFont
              font.pixelSize: 10
              elide: Text.ElideRight
            }
            // Reload saved Hyprland config (restores all runtime toggles)
            Rectangle {
              readonly property int padX: 7
              implicitHeight: Math.max(20, Math.round(tab.captionSize * 2.0))
              implicitWidth: Math.ceil(relLbl.implicitWidth) + 2 * padX
              radius: 4
              color: relMa.containsMouse ? Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.12)
                                         : Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.06)
              border.width: 1
              border.color: Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.5)
              Text {
                id: relLbl
                textFormat: Text.PlainText
                x: parent.padX
                width: Math.max(0, parent.width - 2 * parent.padX)
                y: typo.capY(parent.height, relLbl)
                horizontalAlignment: Text.AlignHCenter
                text: tab.tr("fpsRestoreConfig")
                color: tab.dimText(0.82)
                font.family: tab.uiFont
                font.pixelSize: tab.captionSize
              }
              MouseArea {
                id: relMa
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: tab.reloadHyprConfig()
              }
            }
          }

          Flow {
            width: parent.width
            spacing: 6
            Repeater {
              model: tab.controlDefs
              delegate: Rectangle {
                id: optChip
                required property var modelData
                required property int index
                readonly property bool isOn: !!tab.optState[modelData.key]
                readonly property bool isFocused: index === tab.selOptIdx
                readonly property bool isDebug: modelData.key.indexOf("debug:") === 0
                readonly property color tint: isDebug ? tab.warnColor : tab.accentColor
                readonly property int padX: 9
                implicitHeight: Math.max(26, Math.round((tab.captionSize + 1) * 2.35))
                implicitWidth: chipDot.width + 6 + Math.ceil(optLbl.implicitWidth) + 2 * padX
                radius: 6
                color: optChip.isOn
                       ? Qt.rgba(optChip.tint.r, optChip.tint.g, optChip.tint.b, (chipMa.containsMouse || optChip.isFocused) ? 0.26 : 0.16)
                       : Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, (chipMa.containsMouse || optChip.isFocused) ? 0.13 : 0.05)
                border.width: optChip.isFocused ? 2 : 1
                border.color: optChip.isFocused
                              ? tab.accentColor
                              : (optChip.isOn ? Qt.rgba(optChip.tint.r, optChip.tint.g, optChip.tint.b, 0.7)
                                              : Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.5))
                Rectangle {
                  id: chipDot
                  x: optChip.padX
                  y: typo.snap(typo.capMidY(optLbl) - height / 2)
                  width: 7; height: 7; radius: 3.5
                  color: optChip.isOn ? optChip.tint : tab.dimText(0.28)
                }
                Text {
                  id: optLbl
                  textFormat: Text.PlainText
                  x: chipDot.x + chipDot.width + 6
                  y: typo.capY(optChip.height, optLbl)
                  text: tab.tr(optChip.modelData.labelKey)
                  color: optChip.isOn ? tab.textColor : tab.dimText(0.68)
                  font.family: tab.uiFont
                  font.pixelSize: tab.captionSize + 1
                  font.bold: optChip.isOn
                }
                MouseArea {
                  id: chipMa
                  anchors.fill: parent
                  hoverEnabled: true
                  cursorShape: Qt.PointingHandCursor
                  onClicked: tab.toggleOpt(optChip.modelData)
                }
              }
            }
          }
        }
      }

      // 4) Live Compositor Snapshot: Plugins & Largest Layer Surfaces
      Rectangle {
        width: parent.width
        implicitHeight: snapCol.implicitHeight + 16
        radius: 8
        color: Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.04)
        border.width: 1
        border.color: Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.55)

        Column {
          id: snapCol
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.top: parent.top
          anchors.margins: 8
          spacing: 6

          // Plugins row
          RowLayout {
            width: parent.width
            spacing: 6
            Text {
              textFormat: Text.PlainText
              text: tab.tr("fpsPlugins")
              color: tab.dimText(0.62)
              font.family: tab.uiFont
              font.pixelSize: 10
              font.bold: true
            }
            Text {
              textFormat: Text.PlainText
              Layout.fillWidth: true
              text: tab.pluginsList.length > 0 ? tab.pluginsList.join(" · ") : tab.tr("fpsNone")
              color: tab.dimText(0.85)
              font.family: tab.monoFont
              font.pixelSize: 10
              elide: Text.ElideRight
            }
          }

          // Layers header
          Text {
            textFormat: Text.PlainText
            text: tab.tr("fpsLayersTitle")
            color: tab.dimText(0.62)
            font.family: tab.uiFont
            font.pixelSize: 10
            font.bold: true
          }

          Repeater {
            model: tab.layersList
            delegate: RowLayout {
              required property var modelData
              width: snapCol.width
              spacing: 8
              Text {
                textFormat: Text.PlainText
                Layout.fillWidth: true
                text: modelData.ns
                color: tab.dimText(0.82)
                font.family: tab.monoFont
                font.pixelSize: 10
                elide: Text.ElideRight
              }
              Text {
                textFormat: Text.PlainText
                text: "L" + modelData.lvl
                color: tab.dimText(0.45)
                font.family: tab.monoFont
                font.pixelSize: 10
              }
              Text {
                textFormat: Text.PlainText
                text: modelData.w + "×" + modelData.h
                color: (modelData.w * modelData.h > 800000 && modelData.ns !== "omarchy-background")
                       ? tab.warnColor : tab.dimText(0.70)
                font.family: tab.monoFont
                font.pixelSize: 10
                font.bold: modelData.w * modelData.h > 800000 && modelData.ns !== "omarchy-background"
              }
            }
          }
        }
      }
    }

    FlickScrollBar {
      flick: scroll
      tint: tab.dimText(0.9)
    }
  }
}
