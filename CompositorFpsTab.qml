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
  property color textColor: "#c0caf5"
  property color accentColor: "#9ece6a"
  property color borderColor: "#414868"
  property color warnColor: "#e0af68"
  property color critColor: "#f7768e"
  property string uiFont: "sans-serif"
  property string monoFont: "monospace"
  property var trFn: function(k) { return k }

  function tr(k) { return trFn ? trFn(k) : k }
  function dimText(a) { return Qt.rgba(textColor.r, textColor.g, textColor.b, a) }

  // --- Live FPS & Frame-Time state ------------------------------------------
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

  // Scrolling 200ms buckets: [{fps, avgMs, maxMs}], max 60 samples (12s)
  property var history: []
  property var _rollingDts: []
  property var _bucketDts: []
  property real _bucketElapsedMs: 0.0
  property bool _skipFirst: true

  function resetTelemetry() {
    history = []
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
      refreshHypr()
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
        if (nextHist.length > 60) nextHist.shift()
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
        fpsCanvas.requestPaint()
        ftCanvas.requestPaint()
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
    if (probeProc.running) {
      tab._rescanQueued = true
      return
    }
    probeProc.running = true
  }

  function toggleOpt(def) {
    if (!def || toggleProc.running) return
    var next = !tab.optState[def.key]
    var luaVal = def.type === "int01" ? (next ? "1" : "0") : (next ? "true" : "false")
    var kwVal = def.type === "int01" ? (next ? "1" : "0") : (next ? "true" : "false")
    var luaExpr = def.luaTpl.replace("%V", luaVal)
    // Optimistic UI update, confirmed immediately by probeProc on completion.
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
    toggleProc.command = tab.capped(4096, 6, ["hyprctl", "reload", "config-only"])
    toggleProc.running = true
  }

  Timer {
    interval: 2500
    repeat: true
    running: tab.active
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
      tab.refreshHypr()
    }
  }

  // Single batched read-only snapshot of Hyprland monitors, options, plugins & layers.
  Process {
    id: probeProc
    running: false
    command: tab.capped(65536, 4, [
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
        if (raw.length > 0 && raw.length <= 65536) {
          try {
            var d = JSON.parse(raw)
            if (d.monitor) {
              var hz = Number(d.monitor.hz) || 60.0
              if (hz >= 24.0 && hz <= 500.0) tab.targetHz = hz
              tab.monitorSummary = d.monitor.name + " · " + d.monitor.w + "×" + d.monitor.h
                + " @ " + Math.round(hz) + " Hz · " + d.monitor.scale + "×"
            }
            if (d.opts) {
              var st = Object.assign({}, tab.optState)
              for (var k in d.opts) st[k] = !!d.opts[k]
              tab.optState = st
            }
            tab.pluginsList = Array.isArray(d.plugins) ? d.plugins.slice(0, 12) : []
            tab.layersList = Array.isArray(d.layers) ? d.layers.slice(0, 8) : []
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

    Column {
      id: contentCol
      width: scroll.width - (scroll.contentHeight > scroll.height ? 8 : 0)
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
          implicitHeight: 54
          radius: 7
          color: Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.05)
          border.width: 1
          border.color: Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.55)
          Column {
            anchors.fill: parent
            anchors.margins: 7
            spacing: 2
            Text {
              textFormat: Text.PlainText
              text: tile.label
              color: tab.dimText(0.58)
              font.family: tab.uiFont
              font.pixelSize: 9
              font.bold: true
            }
            Text {
              textFormat: Text.PlainText
              text: tile.value
              color: tile.valColor
              font.family: tab.monoFont
              font.pixelSize: 15
              font.bold: true
            }
            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: tile.sub
              color: tab.dimText(0.55)
              font.family: tab.uiFont
              font.pixelSize: 9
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
              implicitWidth: pauseLbl.implicitWidth + 12
              implicitHeight: 20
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
                anchors.centerIn: parent
                text: tab.paused ? tab.tr("fpsResume") : tab.tr("fpsPause")
                color: tab.paused ? tab.warnColor : tab.dimText(0.85)
                font.family: tab.uiFont
                font.pixelSize: 10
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
              implicitWidth: rstLbl.implicitWidth + 12
              implicitHeight: 20
              radius: 4
              color: rstMa.containsMouse ? Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.12)
                                         : Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.06)
              border.width: 1
              border.color: Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.5)
              Text {
                id: rstLbl
                textFormat: Text.PlainText
                anchors.centerIn: parent
                text: tab.tr("fpsReset")
                color: tab.dimText(0.85)
                font.family: tab.uiFont
                font.pixelSize: 10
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

          // FPS Canvas
          Canvas {
            id: fpsCanvas
            width: parent.width
            height: 92
            onWidthChanged: requestPaint()
            onPaint: {
              var ctx = getContext("2d")
              ctx.reset()
              var w = width, h = height
              if (w <= 4 || h <= 4) return
              var fg = tab.textColor
              var ac = tab.accentColor
              var wn = tab.warnColor
              var cr = tab.critColor
              var maxFps = Math.max(125.0, Math.ceil(tab.targetHz * 1.08))

              function yOf(v) { return h - 4 - Math.min(maxFps, Math.max(0, v)) / maxFps * (h - 10) }

              // Subtle grid
              ctx.strokeStyle = Qt.rgba(fg.r, fg.g, fg.b, 0.10)
              ctx.lineWidth = 1
              for (var g = 1; g < 4; g++) {
                var gy = Math.round(h * g / 4) + 0.5
                ctx.beginPath(); ctx.moveTo(0, gy); ctx.lineTo(w, gy); ctx.stroke()
              }

              // Reference dashed lines: targetHz + 60Hz
              ctx.setLineDash([4, 4])
              var yTarget = yOf(tab.targetHz)
              ctx.strokeStyle = Qt.rgba(ac.r, ac.g, ac.b, 0.55)
              ctx.beginPath(); ctx.moveTo(0, yTarget); ctx.lineTo(w, yTarget); ctx.stroke()
              if (tab.targetHz > 75) {
                var y60 = yOf(60)
                ctx.strokeStyle = Qt.rgba(wn.r, wn.g, wn.b, 0.50)
                ctx.beginPath(); ctx.moveTo(0, y60); ctx.lineTo(w, y60); ctx.stroke()
              }
              ctx.setLineDash([])

              // Reference labels
              ctx.font = "10px " + tab.monoFont
              ctx.fillStyle = Qt.rgba(ac.r, ac.g, ac.b, 0.85)
              ctx.fillText(Math.round(tab.targetHz) + " FPS", 4, Math.max(10, yTarget - 3))
              if (tab.targetHz > 75) {
                ctx.fillStyle = Qt.rgba(wn.r, wn.g, wn.b, 0.85)
                ctx.fillText("60 FPS", 4, yOf(60) - 3)
              }

              var arr = tab.history || []
              if (arr.length < 2) return
              var slots = 60
              var xStep = w / (slots - 1)
              var xStart = (slots - arr.length) * xStep

              // Fill area
              ctx.beginPath()
              ctx.moveTo(xStart, h - 4)
              for (var i = 0; i < arr.length; i++) {
                ctx.lineTo(xStart + i * xStep, yOf(arr[i].fps))
              }
              ctx.lineTo(xStart + (arr.length - 1) * xStep, h - 4)
              ctx.closePath()
              ctx.fillStyle = Qt.rgba(ac.r, ac.g, ac.b, 0.14)
              ctx.fill()

              // Main FPS stroke
              ctx.strokeStyle = ac
              ctx.lineWidth = 2
              ctx.beginPath()
              for (var j = 0; j < arr.length; j++) {
                var px = xStart + j * xStep
                var py = yOf(arr[j].fps)
                if (j === 0) ctx.moveTo(px, py)
                else ctx.lineTo(px, py)
              }
              ctx.stroke()

              // Highlight severe dips (<55% of refresh)
              for (var k = 0; k < arr.length; k++) {
                if (arr[k].fps < tab.targetHz * 0.55) {
                  ctx.fillStyle = arr[k].fps < tab.targetHz * 0.4 ? cr : wn
                  ctx.beginPath()
                  ctx.arc(xStart + k * xStep, yOf(arr[k].fps), 2.5, 0, Math.PI * 2)
                  ctx.fill()
                }
              }
            }
          }

          // Frame Time (ms) Canvas: avg line + spike stems to maxMs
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
              if (w <= 4 || h <= 4) return
              var fg = tab.textColor
              var ac = tab.accentColor
              var wn = tab.warnColor
              var cr = tab.critColor
              var maxScale = 45.0
              var arr = tab.history || []
              for (var m = 0; m < arr.length; m++) {
                if (arr[m].maxMs > maxScale) maxScale = Math.min(100.0, Math.ceil(arr[m].maxMs / 10.0) * 10.0)
              }

              function yOf(ms) { return h - 4 - Math.min(maxScale, Math.max(0, ms)) / maxScale * (h - 10) }

              ctx.strokeStyle = Qt.rgba(fg.r, fg.g, fg.b, 0.10)
              ctx.lineWidth = 1
              for (var g = 1; g < 3; g++) {
                var gy = Math.round(h * g / 3) + 0.5
                ctx.beginPath(); ctx.moveTo(0, gy); ctx.lineTo(w, gy); ctx.stroke()
              }

              var budget = 1000.0 / Math.max(30.0, tab.targetHz)
              ctx.setLineDash([4, 4])
              ctx.strokeStyle = Qt.rgba(ac.r, ac.g, ac.b, 0.50)
              ctx.beginPath(); ctx.moveTo(0, yOf(budget)); ctx.lineTo(w, yOf(budget)); ctx.stroke()
              ctx.strokeStyle = Qt.rgba(wn.r, wn.g, wn.b, 0.50)
              ctx.beginPath(); ctx.moveTo(0, yOf(16.67)); ctx.lineTo(w, yOf(16.67)); ctx.stroke()
              ctx.setLineDash([])

              ctx.font = "9px " + tab.monoFont
              ctx.fillStyle = Qt.rgba(wn.r, wn.g, wn.b, 0.85)
              ctx.fillText("16.7ms", 4, Math.max(9, yOf(16.67) - 2))
              ctx.fillStyle = Qt.rgba(fg.r, fg.g, fg.b, 0.45)
              ctx.fillText(Math.round(maxScale) + "ms", w - 30, 10)

              if (arr.length < 2) return
              var slots = 60
              var xStep = w / (slots - 1)
              var xStart = (slots - arr.length) * xStep

              // Spike stems from avgMs up to maxMs
              for (var i = 0; i < arr.length; i++) {
                var sx = xStart + i * xStep
                var yAvg = yOf(arr[i].avgMs)
                var yMax = yOf(arr[i].maxMs)
                if (arr[i].maxMs > arr[i].avgMs + 1.5) {
                  ctx.strokeStyle = Qt.rgba(cr.r, cr.g, cr.b, 0.55)
                  ctx.lineWidth = 1.4
                  ctx.beginPath(); ctx.moveTo(sx, yAvg); ctx.lineTo(sx, yMax); ctx.stroke()
                  ctx.fillStyle = arr[i].maxMs > 25 ? cr : wn
                  ctx.beginPath(); ctx.arc(sx, yMax, arr[i].maxMs > 25 ? 2.6 : 1.8, 0, Math.PI * 2); ctx.fill()
                }
              }

              // Avg frame-time line
              ctx.strokeStyle = Qt.rgba(fg.r, fg.g, fg.b, 0.82)
              ctx.lineWidth = 1.8
              ctx.beginPath()
              for (var j = 0; j < arr.length; j++) {
                var ax = xStart + j * xStep
                var ay = yOf(arr[j].avgMs)
                if (j === 0) ctx.moveTo(ax, ay)
                else ctx.lineTo(ax, ay)
              }
              ctx.stroke()
            }
          }
        }
      }

      // 3) Live Hyprland Runtime Toggles (A/B debug & render options)
      Rectangle {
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
              implicitWidth: relLbl.implicitWidth + 12
              implicitHeight: 20
              radius: 4
              color: relMa.containsMouse ? Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.12)
                                         : Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, 0.06)
              border.width: 1
              border.color: Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.5)
              Text {
                id: relLbl
                textFormat: Text.PlainText
                anchors.centerIn: parent
                text: tab.tr("fpsRestoreConfig")
                color: tab.dimText(0.82)
                font.family: tab.uiFont
                font.pixelSize: 10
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
                readonly property bool isOn: !!tab.optState[modelData.key]
                readonly property bool isDebug: modelData.key.indexOf("debug:") === 0
                readonly property color tint: isDebug ? tab.warnColor : tab.accentColor
                implicitWidth: chipRow.implicitWidth + 14
                implicitHeight: 26
                radius: 6
                color: optChip.isOn
                       ? Qt.rgba(optChip.tint.r, optChip.tint.g, optChip.tint.b, chipMa.containsMouse ? 0.24 : 0.16)
                       : Qt.rgba(tab.textColor.r, tab.textColor.g, tab.textColor.b, chipMa.containsMouse ? 0.10 : 0.05)
                border.width: 1
                border.color: optChip.isOn ? Qt.rgba(optChip.tint.r, optChip.tint.g, optChip.tint.b, 0.7)
                                           : Qt.rgba(tab.borderColor.r, tab.borderColor.g, tab.borderColor.b, 0.5)
                Row {
                  id: chipRow
                  anchors.centerIn: parent
                  spacing: 6
                  Rectangle {
                    width: 7; height: 7; radius: 3.5
                    anchors.verticalCenter: parent.verticalCenter
                    color: optChip.isOn ? optChip.tint : tab.dimText(0.28)
                  }
                  Text {
                    textFormat: Text.PlainText
                    anchors.verticalCenter: parent.verticalCenter
                    text: tab.tr(optChip.modelData.labelKey)
                    color: optChip.isOn ? tab.textColor : tab.dimText(0.68)
                    font.family: tab.uiFont
                    font.pixelSize: 11
                    font.bold: optChip.isOn
                  }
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
  }
}
