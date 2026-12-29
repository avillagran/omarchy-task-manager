// 100% visual, theme-reactive, Vitro-friendly system monitor windows.
// Each instance is a real Wayland toplevel (FloatingWindow) that scales
// cleanly to any aspect ratio and hides all chrome unless hovered.
//
// Eight distinct graphical views fed directly by the Task Manager's live
// history & state (zero extra processes, zero network, zero disk writes):
//   - "rings"   : Orbital concentric gauges (RAM + zram + CPU + PSI + per-core ticks)
//   - "pulse"   : Live gradient oscilloscope waveform (CPU + RAM + memory strata)
//   - "cores"   : Segmented VU equalizer matrix with gravity peak-hold caps
//   - "horizon" : Dual-wave liquid memory tank (fill = RAM, wave motion = CPU)
//   - "dial"    : Precision 270-deg analog chrono dial (RAM needle + CPU sub-dial + zram arc)
//   - "matrix"  : Scrolling temporal per-core thermal heatmap + RAM/PSI ribbons
//   - "orbit"   : Kinetic orbital system (RAM core sphere + per-core satellite trails)
//   - "strata"  : Swiss 10x10 hardware memory cell bank + live CPU micro-bar strip
import QtQuick 6.11
import Quickshell
import Quickshell.Io

FloatingWindow {
  id: win

  property string binDir: ""
  property bool placing: true

  // Canonical launcher slot identity (restored whenever this window re-opens)
  property string slotMode: "rings"
  // Active visual style of this monitor window
  property string viewMode: "rings"
  // Surface style: "glass" | "solid" | "clear"
  property string surfaceMode: "glass"
  // Toggle tiny numeric overlays (false = 100% pure graphic, zero text)
  property bool showLabels: true

  // Live telemetry fed from BarWidget
  property real cpuPct: 0.0
  property real memPct: 0.0
  property int memAvailMb: 0
  property int memTotalMb: 0
  property int swapUsedMb: 0
  property int swapTotalMb: 0
  property real psiSome10: 0.0
  property bool pressureCritical: false
  property string governorLevel: "calm"
  property int frozenCount: 0
  property var hist: ({})

  // Theme colors & fonts
  property color bgColor: "#1a1b26"
  property color textColor: "#c0caf5"
  property color accentColor: "#9ece6a"
  property color borderColor: "#414868"
  property color warnColor: "#e0af68"
  property color critColor: "#f7768e"
  property string uiFont: "sans-serif"
  property string monoFont: "JetBrainsMono Nerd Font"

  // Localized mode labels (passed from BarWidget)
  property var modeLabels: ({
    "rings": "Orbital Rings",
    "pulse": "Pulse Wave",
    "cores": "Core Matrix",
    "horizon": "Liquid Tank",
    "dial": "Chrono Dial",
    "matrix": "Thermal Grid",
    "orbit": "Core Orbits",
    "strata": "Memory Bank"
  })

  signal closeRequested()
  signal surfaceCycled(string nextSurface)
  signal labelsToggled(bool nextLabels)

  readonly property var modes: ["rings", "pulse", "cores", "horizon", "dial", "matrix", "orbit", "strata"]
  readonly property string modeTitle: (modeLabels && modeLabels[viewMode]) ? modeLabels[viewMode] : viewMode

  title: "Omarchy Monitor · " + modeTitle
  color: "transparent"
  minimumSize: Qt.size(160, 120)
  readonly property int baseW: (viewMode === "pulse" || viewMode === "matrix") ? 380
                               : (viewMode === "cores" ? 320 : (viewMode === "horizon" ? 250 : 270))
  readonly property int baseH: (viewMode === "pulse" || viewMode === "matrix") ? 195
                               : (viewMode === "cores" ? 210 : (viewMode === "horizon" ? 270 : 270))
  // 3 one-click size presets on the drag bar: 0 = S (compact), 1 = M (default), 2 = L (large).
  property int sizePreset: 1
  readonly property string sizeLabel: sizePreset === 0 ? "S" : (sizePreset === 2 ? "L" : "M")
  readonly property real sizeScale: sizePreset === 0 ? 0.78 : (sizePreset === 2 ? 1.38 : 1.0)
  function applySizePreset() {
    var nw = Math.max(160, Math.round(baseW * sizeScale))
    var nh = Math.max(120, Math.round(baseH * sizeScale))
    win.implicitWidth = nw
    win.implicitHeight = nh
    win.width = nw
    win.height = nh
  }
  function cycleSizePreset() {
    sizePreset = (sizePreset + 1) % 3
    applySizePreset()
  }
  implicitWidth: Math.max(160, Math.round(baseW * sizeScale))
  implicitHeight: Math.max(120, Math.round(baseH * sizeScale))

  onClosed: win.closeRequested()

  Timer {
    id: monPlaceRetry
    interval: 40
    repeat: true
    property int attempts: 0
    onRunningChanged: if (running) attempts = 0
    onTriggered: {
      if (monPlaceProc.running) return
      if (win.binDir === "" || ++attempts > 50) {
        stop()
        win.placing = false
        return
      }
      monPlaceProc.running = true
    }
  }
  Process {
    id: monPlaceProc
    command: ["sh", "-c", "set -o pipefail; timeout -k 1 6 \"$@\" 2>/dev/null | head -c 2049", "sh",
              "python3", "-I", "-S", win.binDir + "/task-manager-place.py",
              String(win.implicitWidth), String(win.implicitHeight), win.title, "160", "120"]
    onExited: function(code) {
      if (code === 0) {
        monPlaceRetry.stop()
        win.placing = false
      }
    }
  }
  Component.onCompleted: {
    if (win.visible) {
      win.placing = true
      monPlaceRetry.restart()
    }
  }

  // Smoothed visual metrics (so gauges, needles & fluid glide instead of jumping)
  property real sCpu: cpuPct
  property real sMem: memPct
  property real sPsi: psiSome10
  property real sSwapPct: (memTotalMb > 0 && swapUsedMb > 0) ? Math.min(100, swapUsedMb * 100.0 / memTotalMb) : 0.0
  Behavior on sCpu { NumberAnimation { duration: 480; easing.type: Easing.OutCubic } }
  Behavior on sMem { NumberAnimation { duration: 520; easing.type: Easing.OutCubic } }
  Behavior on sPsi { NumberAnimation { duration: 420; easing.type: Easing.OutCubic } }
  Behavior on sSwapPct { NumberAnimation { duration: 520; easing.type: Easing.OutCubic } }

  // Active status tint: accent when calm, amber on elevated, coral on critical
  readonly property color stateTint: {
    if (pressureCritical || governorLevel === "critical" || sMem >= 90) return critColor
    if (governorLevel === "elevated" || sMem >= 75 || sPsi >= 10) return warnColor
    return accentColor
  }

  // Per-core latest slice + smooth peak-hold + orbital angles
  property var coreTargets: []
  property var coreLevels: []
  property var corePeaks: []
  property var orbitAngles: []
  property real phase: 0.0

  function refreshCores() {
    var cs = (hist && hist.cores && hist.cores.length > 0) ? hist.cores[hist.cores.length - 1] : null
    if (!cs || !cs.length) {
      coreTargets = [cpuPct, cpuPct * 0.85, cpuPct * 0.92, cpuPct * 0.78]
    } else {
      var out = []
      for (var i = 0; i < cs.length; i++) out.push(Math.max(0, Math.min(100, Number(cs[i]) || 0)))
      coreTargets = out
    }
    if (coreLevels.length !== coreTargets.length) {
      coreLevels = coreTargets.slice()
      corePeaks = coreTargets.slice()
      var angs = []
      for (var j = 0; j < coreTargets.length; j++) angs.push((j / coreTargets.length) * Math.PI * 2)
      orbitAngles = angs
    } else if (!needsContinuousAnim) {
      // Non-animated views (rings, pulse, dial, matrix, strata) update straight
      // on each telemetry sample with zero background timer ticks.
      coreLevels = coreTargets.slice()
      corePeaks = coreTargets.slice()
    }
  }

  // Only fluid/orbital/VU-peak styles need a background frame clock; the other
  // 5 views run at 0 fps between telemetry samples (zero GPU/CPU churn).
  readonly property bool needsContinuousAnim: viewMode === "horizon" || viewMode === "orbit" || viewMode === "cores"

  onHistChanged: { refreshCores(); stageCanvas.requestPaint() }
  onCpuPctChanged: { if (!hist || !hist.cores || !hist.cores.length) refreshCores() }
  onSCpuChanged: if (visible) stageCanvas.requestPaint()
  onSMemChanged: if (visible) stageCanvas.requestPaint()
  onSPsiChanged: if (visible) stageCanvas.requestPaint()
  onSSwapPctChanged: if (visible) stageCanvas.requestPaint()
  onViewModeChanged: {
    applySizePreset()
    if (visible) stageCanvas.requestPaint()
  }
  onSurfaceModeChanged: if (visible) stageCanvas.requestPaint()
  onShowLabelsChanged: if (visible) stageCanvas.requestPaint()
  onBgColorChanged: if (visible) stageCanvas.requestPaint()
  onTextColorChanged: if (visible) stageCanvas.requestPaint()
  onAccentColorChanged: if (visible) stageCanvas.requestPaint()
  onVisibleChanged: {
    if (visible) {
      win.placing = true
      monPlaceRetry.restart()
      viewMode = slotMode
      refreshCores()
      stageCanvas.requestPaint()
    } else {
      monPlaceRetry.stop()
    }
  }

  // Low-power ~6 fps clock — runs ONLY for visible continuously-animated views
  // (horizon, orbit, cores). Rings/pulse/dial/matrix/strata run at 0 fps at rest.
  Timer {
    id: animClock
    interval: 160
    running: win.visible && win.needsContinuousAnim
    repeat: true
    onTriggered: {
      var changed = (win.viewMode === "horizon" || win.viewMode === "orbit")
      var speed = 0.14 + Math.min(100, win.sCpu) * 0.0065
      if (win.viewMode === "horizon") {
        win.phase = (win.phase + speed) % (Math.PI * 200)
      }

      var n = win.coreTargets.length
      if (n > 0) {
        var lv = win.coreLevels
        var pk = win.corePeaks
        var oa = win.orbitAngles
        if (lv.length !== n) {
          lv = win.coreTargets.slice()
          pk = win.coreTargets.slice()
          oa = []
          for (var j = 0; j < n; j++) oa.push((j / n) * Math.PI * 2)
          changed = true
        }
        for (var i = 0; i < n; i++) {
          var t = win.coreTargets[i]
          var prevL = lv[i], prevP = pk[i]
          lv[i] = lv[i] + (t - lv[i]) * 0.42
          if (Math.abs(lv[i] - t) < 0.25) lv[i] = t
          if (lv[i] >= pk[i]) pk[i] = lv[i]
          else pk[i] = Math.max(lv[i], pk[i] - 2.2)
          if (Math.abs(lv[i] - prevL) > 0.15 || Math.abs(pk[i] - prevP) > 0.15) changed = true
          if (win.viewMode === "orbit") {
            var dir = (i % 2 === 0) ? 1 : -1
            oa[i] = (oa[i] + dir * (0.045 + (lv[i] / 100.0) * 0.22)) % (Math.PI * 2)
          }
        }
        win.coreLevels = lv
        win.corePeaks = pk
        win.orbitAngles = oa
      }
      if (changed) stageCanvas.requestPaint()
    }
  }

  function cycleMode(step) {
    var idx = modes.indexOf(viewMode)
    if (idx < 0) idx = 0
    viewMode = modes[(idx + step + modes.length) % modes.length]
  }
  function cycleSurface() {
    var next = surfaceMode === "glass" ? "solid" : (surfaceMode === "solid" ? "clear" : "glass")
    surfaceCycled(next)
  }

  Rectangle {
    id: shell
    opacity: win.placing ? 0 : 1
    anchors.fill: parent
    radius: win.surfaceMode === "clear" ? 16 : 18
    color: {
      var bg = win.bgColor
      if (win.surfaceMode === "solid") return Qt.rgba(bg.r, bg.g, bg.b, 0.96)
      if (win.surfaceMode === "clear") return Qt.rgba(bg.r, bg.g, bg.b, 0.14)
      return Qt.rgba(bg.r, bg.g, bg.b, 0.72)
    }
    border.width: win.surfaceMode === "clear" ? 0 : 1
    border.color: {
      var bd = win.borderColor
      var st = win.stateTint
      if (win.pressureCritical || win.governorLevel === "critical")
        return Qt.rgba(st.r, st.g, st.b, 0.65)
      return Qt.rgba(bd.r, bd.g, bd.b, win.surfaceMode === "solid" ? 0.85 : 0.45)
    }
    clip: true

    // Keyboard shortcuts when window has focus (1-8 switch style, G surface, L labels, Esc close)
    focus: true
    Keys.onPressed: function(ev) {
      if (ev.key >= Qt.Key_1 && ev.key <= Qt.Key_8) {
        var idx = ev.key - Qt.Key_1
        if (idx < win.modes.length) win.viewMode = win.modes[idx]
        ev.accepted = true
      } else if (ev.key === Qt.Key_Right || ev.key === Qt.Key_Tab) { win.cycleMode(1); ev.accepted = true }
      else if (ev.key === Qt.Key_Left) { win.cycleMode(-1); ev.accepted = true }
      else if (ev.key === Qt.Key_G) { win.cycleSurface(); ev.accepted = true }
      else if (ev.key === Qt.Key_L) { win.labelsToggled(!win.showLabels); ev.accepted = true }
      else if (ev.key === Qt.Key_Escape) { win.closeRequested(); ev.accepted = true }
    }

    // Subtle ambient top highlight on glass/solid surfaces
    Rectangle {
      anchors.left: parent.left
      anchors.right: parent.right
      anchors.top: parent.top
      height: Math.min(48, parent.height * 0.25)
      radius: parent.radius
      visible: win.surfaceMode !== "clear"
      gradient: Gradient {
        GradientStop { position: 0.0; color: Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.06) }
        GradientStop { position: 1.0; color: "transparent" }
      }
    }

    // Main vector visualization stage: Canvas.Image avoids EGL FBO churn
    // on unified-memory GPUs (e.g. Apple Silicon / Mesa AGX).
    Canvas {
      id: stageCanvas
      anchors.fill: parent
      anchors.margins: 10
      renderTarget: Canvas.Image
      renderStrategy: Canvas.Cooperative
      onWidthChanged: requestPaint()
      onHeightChanged: requestPaint()

      onPaint: {
        var ctx = getContext("2d")
        ctx.reset()
        var w = width, h = height
        if (w < 24 || h < 24) return
        if (win.viewMode === "rings") drawRings(ctx, w, h)
        else if (win.viewMode === "pulse") drawPulse(ctx, w, h)
        else if (win.viewMode === "cores") drawCores(ctx, w, h)
        else if (win.viewMode === "horizon") drawHorizon(ctx, w, h)
        else if (win.viewMode === "dial") drawDial(ctx, w, h)
        else if (win.viewMode === "matrix") drawMatrix(ctx, w, h)
        else if (win.viewMode === "orbit") drawOrbit(ctx, w, h)
        else drawStrata(ctx, w, h)
      }

      function rgba(c, a) {
        return "rgba(" + Math.round(c.r * 255) + "," + Math.round(c.g * 255) + "," + Math.round(c.b * 255) + "," + a + ")"
      }

      function lerpColor(c1, c2, t, a) {
        t = Math.max(0, Math.min(1, t))
        var r = Math.round((c1.r + (c2.r - c1.r) * t) * 255)
        var g = Math.round((c1.g + (c2.g - c1.g) * t) * 255)
        var b = Math.round((c1.b + (c2.b - c1.b) * t) * 255)
        return "rgba(" + r + "," + g + "," + b + "," + a + ")"
      }

      // ---- 1. ORBITAL RINGS ------------------------------------------------
      function drawRings(ctx, w, h) {
        var cx = w * 0.5, cy = h * 0.5
        var s = Math.min(w, h)
        var fg = win.textColor, ac = win.accentColor, st = win.stateTint, wn = win.warnColor
        var startA = -Math.PI * 0.5

        var cores = win.coreLevels
        var nCores = cores.length
        var rTickIn = s * 0.435
        var rTickMax = s * 0.485
        if (nCores > 0) {
          for (var i = 0; i < nCores; i++) {
            var a = startA + (i / nCores) * Math.PI * 2
            var frac = Math.max(0.08, Math.min(1.0, cores[i] / 100.0))
            var r2 = rTickIn + (rTickMax - rTickIn) * frac
            ctx.strokeStyle = cores[i] > 80 ? rgba(win.critColor, 0.85) : (cores[i] > 50 ? rgba(wn, 0.78) : rgba(ac, 0.58))
            ctx.lineWidth = Math.max(2, s * 0.015)
            ctx.lineCap = "round"
            ctx.beginPath()
            ctx.moveTo(cx + Math.cos(a) * rTickIn, cy + Math.sin(a) * rTickIn)
            ctx.lineTo(cx + Math.cos(a) * r2, cy + Math.sin(a) * r2)
            ctx.stroke()
          }
        }

        var rMem = s * 0.365
        var lwMem = Math.max(5, s * 0.052)
        ctx.strokeStyle = rgba(fg, 0.11)
        ctx.lineWidth = lwMem
        ctx.lineCap = "round"
        ctx.beginPath()
        ctx.arc(cx, cy, rMem, 0, Math.PI * 2)
        ctx.stroke()

        var memAng = Math.max(0.02, Math.min(1.0, win.sMem / 100.0)) * Math.PI * 2
        if (win.sSwapPct > 0.5) {
          var swapAng = Math.min(Math.PI * 2 - memAng, (win.sSwapPct / 100.0) * Math.PI * 2)
          if (swapAng > 0.02) {
            ctx.strokeStyle = rgba(wn, 0.42)
            ctx.lineWidth = lwMem * 0.65
            ctx.beginPath()
            ctx.arc(cx, cy, rMem, startA + memAng, startA + memAng + swapAng)
            ctx.stroke()
          }
        }

        ctx.strokeStyle = rgba(st, 0.22)
        ctx.lineWidth = lwMem * 1.65
        ctx.beginPath()
        ctx.arc(cx, cy, rMem, startA, startA + memAng)
        ctx.stroke()

        ctx.strokeStyle = rgba(st, 0.95)
        ctx.lineWidth = lwMem
        ctx.beginPath()
        ctx.arc(cx, cy, rMem, startA, startA + memAng)
        ctx.stroke()

        var mx = cx + Math.cos(startA + memAng) * rMem
        var my = cy + Math.sin(startA + memAng) * rMem
        ctx.fillStyle = rgba(fg, 0.95)
        ctx.beginPath()
        ctx.arc(mx, my, lwMem * 0.34, 0, Math.PI * 2)
        ctx.fill()

        var rCpu = s * 0.275
        var lwCpu = Math.max(4, s * 0.042)
        ctx.strokeStyle = rgba(fg, 0.09)
        ctx.lineWidth = lwCpu
        ctx.beginPath()
        ctx.arc(cx, cy, rCpu, 0, Math.PI * 2)
        ctx.stroke()

        var cpuAng = Math.max(0.02, Math.min(1.0, win.sCpu / 100.0)) * Math.PI * 2
        ctx.strokeStyle = rgba(ac, 0.20)
        ctx.lineWidth = lwCpu * 1.6
        ctx.beginPath()
        ctx.arc(cx, cy, rCpu, startA, startA + cpuAng)
        ctx.stroke()

        ctx.strokeStyle = rgba(ac, 0.92)
        ctx.lineWidth = lwCpu
        ctx.beginPath()
        ctx.arc(cx, cy, rCpu, startA, startA + cpuAng)
        ctx.stroke()

        var pulse = 0.5 + 0.5 * Math.sin(win.phase * 1.1)
        var rCore = s * (0.175 + 0.012 * pulse * (0.3 + Math.min(1, win.sPsi / 30.0)))
        var g = ctx.createRadialGradient(cx, cy, rCore * 0.1, cx, cy, rCore)
        g.addColorStop(0.0, rgba(st, 0.24 + 0.10 * pulse))
        g.addColorStop(1.0, rgba(st, 0.0))
        ctx.fillStyle = g
        ctx.beginPath()
        ctx.arc(cx, cy, rCore, 0, Math.PI * 2)
        ctx.fill()

        if (!win.showLabels) {
          ctx.fillStyle = rgba(st, 0.9)
          ctx.beginPath()
          ctx.arc(cx, cy, Math.max(3, s * 0.025), 0, Math.PI * 2)
          ctx.fill()
        }
      }

      // ---- 2. OSCILLOSCOPE / PULSE WAVE ------------------------------------
      function drawPulse(ctx, w, h) {
        var fg = win.textColor, ac = win.accentColor, st = win.stateTint, wn = win.warnColor
        var padX = 4, padTop = 8
        var ribbonH = Math.max(8, Math.min(14, h * 0.09))
        var gw = w - padX * 2
        var gh = h - padTop - ribbonH - 12
        if (gh < 24) return

        ctx.strokeStyle = rgba(fg, 0.09)
        ctx.lineWidth = 1
        for (var g = 1; g <= 3; g++) {
          var gy = padTop + gh * (g / 4)
          ctx.beginPath()
          ctx.moveTo(padX, gy)
          ctx.lineTo(padX + gw, gy)
          ctx.stroke()
        }

        var cpuSer = (win.hist && win.hist.cpu && win.hist.cpu.length >= 2) ? win.hist.cpu : [win.sCpu, win.sCpu]
        var memSer = (win.hist && win.hist.mem && win.hist.mem.length >= 2) ? win.hist.mem : [win.sMem, win.sMem]

        function drawSmoothSeries(series, strokeCol, fillTop, fillBot, lw, withBead) {
          var n = series.length
          if (n < 2) return
          var step = gw / (n - 1)
          var pts = []
          for (var i = 0; i < n; i++) {
            var val = Math.max(0, Math.min(100, Number(series[i]) || 0))
            pts.push({ x: padX + i * step, y: padTop + gh - (val / 100.0) * (gh - 4) - 2 })
          }
          var grad = ctx.createLinearGradient(0, padTop, 0, padTop + gh)
          grad.addColorStop(0.0, fillTop)
          grad.addColorStop(1.0, fillBot)
          ctx.fillStyle = grad
          ctx.beginPath()
          ctx.moveTo(pts[0].x, padTop + gh)
          ctx.lineTo(pts[0].x, pts[0].y)
          for (var j = 1; j < n - 1; j++) {
            var mx = (pts[j].x + pts[j + 1].x) * 0.5
            var my = (pts[j].y + pts[j + 1].y) * 0.5
            ctx.quadraticCurveTo(pts[j].x, pts[j].y, mx, my)
          }
          ctx.lineTo(pts[n - 1].x, pts[n - 1].y)
          ctx.lineTo(pts[n - 1].x, padTop + gh)
          ctx.closePath()
          ctx.fill()

          ctx.strokeStyle = strokeCol
          ctx.lineWidth = lw
          ctx.lineCap = "round"
          ctx.lineJoin = "round"
          ctx.beginPath()
          ctx.moveTo(pts[0].x, pts[0].y)
          for (var k = 1; k < n - 1; k++) {
            var mx2 = (pts[k].x + pts[k + 1].x) * 0.5
            var my2 = (pts[k].y + pts[k + 1].y) * 0.5
            ctx.quadraticCurveTo(pts[k].x, pts[k].y, mx2, my2)
          }
          ctx.lineTo(pts[n - 1].x, pts[n - 1].y)
          ctx.stroke()

          if (withBead) {
            var last = pts[n - 1]
            var pulse = 0.5 + 0.5 * Math.sin(win.phase * 1.8)
            ctx.fillStyle = rgba(ac, 0.28 + 0.2 * pulse)
            ctx.beginPath()
            ctx.arc(last.x, last.y, 4.5 + 2.5 * pulse, 0, Math.PI * 2)
            ctx.fill()
            ctx.fillStyle = rgba(fg, 0.96)
            ctx.beginPath()
            ctx.arc(last.x, last.y, 2.6, 0, Math.PI * 2)
            ctx.fill()
          }
        }

        drawSmoothSeries(memSer, rgba(st, 0.70), rgba(st, 0.24), rgba(st, 0.02), 1.8, false)
        drawSmoothSeries(cpuSer, rgba(ac, 0.96), rgba(ac, 0.34), rgba(ac, 0.03), 2.4, true)

        var ry = padTop + gh + 8
        var rr = ribbonH * 0.5
        ctx.fillStyle = rgba(fg, 0.10)
        roundRect(ctx, padX, ry, gw, ribbonH, rr)
        ctx.fill()

        var memW = Math.max(rr * 2, gw * Math.min(1.0, win.sMem / 100.0))
        ctx.fillStyle = rgba(st, 0.88)
        roundRect(ctx, padX, ry, memW, ribbonH, rr)
        ctx.fill()

        if (win.sSwapPct > 0.5 && memW < gw - 4) {
          var swW = Math.min(gw - memW, gw * (win.sSwapPct / 100.0) * 0.5)
          if (swW > 3) {
            ctx.fillStyle = rgba(wn, 0.62)
            roundRect(ctx, padX + memW + 2, ry + 1.5, Math.max(2, swW - 2), ribbonH - 3, rr * 0.7)
            ctx.fill()
          }
        }
      }

      // ---- 3. CORE MATRIX / VU EQUALIZER -----------------------------------
      function drawCores(ctx, w, h) {
        var fg = win.textColor, ac = win.accentColor, st = win.stateTint, wn = win.warnColor, cr = win.critColor
        var cores = win.coreLevels
        var peaks = win.corePeaks
        var n = Math.max(1, cores.length)
        var padX = 6, padTop = 8
        var barAreaH = h - padTop - 22
        if (barAreaH < 28) return

        var gap = Math.max(3, Math.min(10, (w - padX * 2) / (n * 5.2)))
        var colW = Math.max(4, ((w - padX * 2) - gap * (n - 1)) / n)
        var segs = Math.max(6, Math.min(18, Math.floor(barAreaH / 9)))
        var segGap = 2.5
        var segH = (barAreaH - segGap * (segs - 1)) / segs

        for (var i = 0; i < n; i++) {
          var x = padX + i * (colW + gap)
          var val = Math.max(0, Math.min(100, cores[i] || 0))
          var lit = Math.round((val / 100.0) * segs)
          var pk = Math.max(0, Math.min(100, (peaks && peaks[i]) || val))
          var pkIdx = Math.min(segs - 1, Math.floor((pk / 100.0) * segs))

          for (var s = 0; s < segs; s++) {
            var y = padTop + barAreaH - (s + 1) * segH - s * segGap
            var frac = (s + 1) / segs
            var segCol = frac > 0.82 ? cr : (frac > 0.58 ? wn : ac)
            if (s < lit) {
              ctx.fillStyle = rgba(segCol, 0.90)
            } else if (s === pkIdx && pk > 4) {
              ctx.fillStyle = rgba(fg, 0.80)
            } else {
              ctx.fillStyle = rgba(fg, 0.08)
            }
            roundRect(ctx, x, y, colW, Math.max(2, segH), Math.min(3, segH * 0.35))
            ctx.fill()
          }
        }

        var ry = padTop + barAreaH + 10
        var rh = 8
        ctx.fillStyle = rgba(fg, 0.11)
        roundRect(ctx, padX, ry, w - padX * 2, rh, 4)
        ctx.fill()
        var rw = Math.max(8, (w - padX * 2) * Math.min(1.0, win.sMem / 100.0))
        ctx.fillStyle = rgba(st, 0.90)
        roundRect(ctx, padX, ry, rw, rh, 4)
        ctx.fill()
      }

      // ---- 4. LIQUID TANK / HORIZON ----------------------------------------
      function drawHorizon(ctx, w, h) {
        var fg = win.textColor, ac = win.accentColor, st = win.stateTint, wn = win.warnColor
        var pad = 4
        var tw = w - pad * 2, th = h - pad * 2
        var r = Math.min(20, Math.min(tw, th) * 0.12)

        ctx.save()
        roundRect(ctx, pad, pad, tw, th, r)
        ctx.clip()

        ctx.fillStyle = rgba(fg, 0.05)
        ctx.fillRect(pad, pad, tw, th)

        var levelFrac = Math.max(0.06, Math.min(0.96, win.sMem / 100.0))
        var surfaceY = pad + th * (1.0 - levelFrac)
        var amp = Math.max(3, Math.min(12, th * (0.02 + 0.032 * (win.sCpu / 100.0))))

        ctx.beginPath()
        ctx.moveTo(pad, pad + th)
        for (var x = 0; x <= tw; x += 4) {
          var wy = surfaceY - 3 + Math.sin(x * 0.028 - win.phase * 0.85 + 1.3) * (amp * 0.85)
          ctx.lineTo(pad + x, wy)
        }
        ctx.lineTo(pad + tw, pad + th)
        ctx.closePath()
        ctx.fillStyle = rgba(ac, 0.28)
        ctx.fill()

        var fgGrad = ctx.createLinearGradient(0, surfaceY - amp, 0, pad + th)
        fgGrad.addColorStop(0.0, rgba(st, 0.78))
        fgGrad.addColorStop(0.65, rgba(st, 0.46))
        fgGrad.addColorStop(1.0, rgba(ac, 0.58))
        ctx.beginPath()
        ctx.moveTo(pad, pad + th)
        for (var x2 = 0; x2 <= tw; x2 += 4) {
          var wy2 = surfaceY + Math.sin(x2 * 0.034 + win.phase * 1.15) * amp
          ctx.lineTo(pad + x2, wy2)
        }
        ctx.lineTo(pad + tw, pad + th)
        ctx.closePath()
        ctx.fillStyle = fgGrad
        ctx.fill()

        ctx.strokeStyle = rgba(fg, 0.45)
        ctx.lineWidth = 1.5
        ctx.beginPath()
        for (var x3 = 0; x3 <= tw; x3 += 4) {
          var wy3 = surfaceY + Math.sin(x3 * 0.034 + win.phase * 1.15) * amp
          if (x3 === 0) ctx.moveTo(pad + x3, wy3)
          else ctx.lineTo(pad + x3, wy3)
        }
        ctx.stroke()

        if (win.sSwapPct > 0.5) {
          var swapH = Math.min(th * 0.26, th * (win.sSwapPct / 100.0) * 0.45)
          ctx.fillStyle = rgba(wn, 0.34)
          ctx.fillRect(pad, pad + th - swapH, tw, swapH)
        }

        var nb = win.sCpu > 45 ? 7 : (win.sCpu > 18 ? 4 : 2)
        for (var b = 0; b < nb; b++) {
          var seed = (b * 0.37 + 0.13) % 1.0
          var bx = pad + tw * (0.14 + 0.72 * ((seed * 3.17) % 1.0)) + Math.sin(win.phase * 0.7 + b * 2.1) * 6
          var prog = ((win.phase * (0.09 + b * 0.015) + seed * 5.0) % 1.0)
          var by = pad + th - prog * (pad + th - surfaceY - 6)
          if (by > surfaceY + 6) {
            ctx.fillStyle = rgba(fg, 0.25 * (1.0 - prog))
            ctx.beginPath()
            ctx.arc(bx, by, 2.0 + (b % 3) * 1.1, 0, Math.PI * 2)
            ctx.fill()
          }
        }

        ctx.strokeStyle = rgba(fg, 0.18)
        ctx.lineWidth = 1
        for (var t = 1; t <= 3; t++) {
          var ty = pad + th * (t / 4)
          ctx.beginPath()
          ctx.moveTo(pad + tw - 10, ty)
          ctx.lineTo(pad + tw - 3, ty)
          ctx.stroke()
        }

        ctx.restore()

        ctx.strokeStyle = rgba(fg, 0.16)
        ctx.lineWidth = 1.2
        roundRect(ctx, pad, pad, tw, th, r)
        ctx.stroke()
      }

      // ---- 5. CHRONO DIAL / ANALOG TACHOMETER ------------------------------
      function drawDial(ctx, w, h) {
        var cx = w * 0.5, cy = h * 0.53
        var s = Math.min(w, h)
        var r = s * 0.43
        var fg = win.textColor, ac = win.accentColor, st = win.stateTint, wn = win.warnColor, cr = win.critColor
        var a0 = Math.PI * 0.75   // 135 deg (bottom-left)
        var sweep = Math.PI * 1.5 // 270 deg clockwise to 405 deg (bottom-right)

        // Dial face subtle ring
        ctx.strokeStyle = rgba(fg, 0.10)
        ctx.lineWidth = 1.2
        ctx.beginPath()
        ctx.arc(cx, cy, r * 1.04, 0, Math.PI * 2)
        ctx.stroke()

        // Base track + redline zone (80..100%)
        ctx.strokeStyle = rgba(fg, 0.11)
        ctx.lineWidth = Math.max(4, s * 0.032)
        ctx.lineCap = "round"
        ctx.beginPath()
        ctx.arc(cx, cy, r * 0.90, a0, a0 + sweep)
        ctx.stroke()

        ctx.strokeStyle = rgba(cr, 0.35)
        ctx.lineWidth = Math.max(4, s * 0.032)
        ctx.beginPath()
        ctx.arc(cx, cy, r * 0.90, a0 + sweep * 0.80, a0 + sweep)
        ctx.stroke()

        // Active swept RAM glow arc
        var memFrac = Math.max(0.01, Math.min(1.0, win.sMem / 100.0))
        ctx.strokeStyle = rgba(st, 0.88)
        ctx.lineWidth = Math.max(4, s * 0.032)
        ctx.beginPath()
        ctx.arc(cx, cy, r * 0.90, a0, a0 + sweep * memFrac)
        ctx.stroke()

        // Precision graduated ticks (every 5%, major every 10%)
        for (var t = 0; t <= 20; t++) {
          var tf = t / 20.0
          var ta = a0 + sweep * tf
          var major = (t % 2 === 0)
          var rIn = r * (major ? 0.74 : 0.79)
          var rOut = r * 0.84
          ctx.strokeStyle = tf >= 0.80 ? rgba(cr, major ? 0.9 : 0.55) : rgba(fg, major ? 0.55 : 0.25)
          ctx.lineWidth = major ? 1.8 : 1.0
          ctx.beginPath()
          ctx.moveTo(cx + Math.cos(ta) * rIn, cy + Math.sin(ta) * rIn)
          ctx.lineTo(cx + Math.cos(ta) * rOut, cy + Math.sin(ta) * rOut)
          ctx.stroke()
        }

        // Bottom zram/swap mini fuel arc (spanning the 90 deg gap at the bottom)
        var swA0 = Math.PI * 0.32
        var swSpan = Math.PI * 0.36
        ctx.strokeStyle = rgba(fg, 0.12)
        ctx.lineWidth = Math.max(3, s * 0.018)
        ctx.beginPath()
        ctx.arc(cx, cy, r * 0.82, swA0, swA0 + swSpan)
        ctx.stroke()
        if (win.sSwapPct > 0.5) {
          ctx.strokeStyle = rgba(wn, 0.82)
          ctx.beginPath()
          ctx.arc(cx, cy, r * 0.82, swA0, swA0 + swSpan * Math.min(1.0, win.sSwapPct / 100.0))
          ctx.stroke()
        }

        // Nested sub-dial for CPU (positioned inside lower-right quadrant)
        var scx = cx + r * 0.28, scy = cy + r * 0.24, sr = r * 0.27
        ctx.fillStyle = rgba(fg, 0.06)
        ctx.beginPath()
        ctx.arc(scx, scy, sr, 0, Math.PI * 2)
        ctx.fill()
        ctx.strokeStyle = rgba(fg, 0.18)
        ctx.lineWidth = 1
        ctx.stroke()
        var cpuAng = a0 + sweep * Math.max(0.0, Math.min(1.0, win.sCpu / 100.0))
        ctx.strokeStyle = rgba(ac, 0.90)
        ctx.lineWidth = 2.2
        ctx.beginPath()
        ctx.arc(scx, scy, sr * 0.84, a0, cpuAng)
        ctx.stroke()
        // Sub-dial mini needle
        ctx.strokeStyle = rgba(fg, 0.90)
        ctx.lineWidth = 1.6
        ctx.beginPath()
        ctx.moveTo(scx, scy)
        ctx.lineTo(scx + Math.cos(cpuAng) * sr * 0.72, scy + Math.sin(cpuAng) * sr * 0.72)
        ctx.stroke()
        ctx.fillStyle = rgba(ac, 0.95)
        ctx.beginPath()
        ctx.arc(scx, scy, 2.5, 0, Math.PI * 2)
        ctx.fill()

        // Main counterweighted RAM needle
        var na = a0 + sweep * memFrac
        var tail = na + Math.PI
        ctx.strokeStyle = rgba(st, 0.30)
        ctx.lineWidth = Math.max(4, s * 0.028)
        ctx.beginPath()
        ctx.moveTo(cx + Math.cos(tail) * r * 0.16, cy + Math.sin(tail) * r * 0.16)
        ctx.lineTo(cx + Math.cos(na) * r * 0.76, cy + Math.sin(na) * r * 0.76)
        ctx.stroke()

        ctx.strokeStyle = rgba(fg, 0.96)
        ctx.lineWidth = Math.max(2, s * 0.013)
        ctx.beginPath()
        ctx.moveTo(cx + Math.cos(tail) * r * 0.18, cy + Math.sin(tail) * r * 0.18)
        ctx.lineTo(cx + Math.cos(na) * r * 0.78, cy + Math.sin(na) * r * 0.78)
        ctx.stroke()

        // Center watchmaker pivot jewel
        ctx.fillStyle = rgba(st, 0.96)
        ctx.beginPath()
        ctx.arc(cx, cy, Math.max(4.5, s * 0.032), 0, Math.PI * 2)
        ctx.fill()
        ctx.fillStyle = rgba(win.bgColor, 0.95)
        ctx.beginPath()
        ctx.arc(cx, cy, Math.max(2, s * 0.013), 0, Math.PI * 2)
        ctx.fill()
      }

      // ---- 6. THERMAL HEATMAP GRID -----------------------------------------
      function drawMatrix(ctx, w, h) {
        var fg = win.textColor, ac = win.accentColor, st = win.stateTint, wn = win.warnColor, cr = win.critColor
        var padX = 4, padTop = 8
        var ribbonH = 8
        var gridH = h - padTop - ribbonH - 12
        var gridW = w - padX * 2
        if (gridH < 24 || gridW < 24) return

        var histCores = (win.hist && win.hist.cores && win.hist.cores.length > 0) ? win.hist.cores : null
        var nRows = (histCores && histCores[histCores.length - 1]) ? Math.max(1, histCores[histCores.length - 1].length)
                    : Math.max(4, win.coreLevels.length)
        var cols = Math.max(12, Math.min(36, Math.floor(gridW / 10)))
        var gapX = 2.5, gapY = 2.5
        var cellW = (gridW - gapX * (cols - 1)) / cols
        var cellH = (gridH - gapY * (nRows - 1)) / nRows
        var rad = Math.min(3.5, Math.min(cellW, cellH) * 0.35)

        for (var c = 0; c < cols; c++) {
          var sample = null
          if (histCores && histCores.length > 0) {
            var idx = histCores.length - cols + c
            if (idx >= 0 && idx < histCores.length) sample = histCores[idx]
          }
          for (var r = 0; r < nRows; r++) {
            var val = 0
            if (sample && r < sample.length) val = Number(sample[r]) || 0
            else if (c === cols - 1 && r < win.coreLevels.length) val = win.coreLevels[r]

            var norm = Math.max(0, Math.min(1, val / 100.0))
            // Subtle live shimmer on the rightmost column
            var liveBoost = (c === cols - 1) ? (0.08 + 0.06 * Math.sin(win.phase * 1.6 + r)) : 0
            var x = padX + c * (cellW + gapX)
            var y = padTop + r * (cellH + gapY)

            if (norm < 0.04) {
              ctx.fillStyle = rgba(fg, 0.07 + liveBoost * 0.3)
            } else if (norm < 0.50) {
              var t1 = norm / 0.50
              ctx.fillStyle = lerpColor(ac, wn, t1 * 0.35, 0.25 + 0.65 * t1 + liveBoost)
            } else {
              var t2 = (norm - 0.50) / 0.50
              ctx.fillStyle = lerpColor(wn, cr, t2, 0.78 + 0.22 * t2)
            }
            roundRect(ctx, x, y, Math.max(2, cellW), Math.max(2, cellH), rad)
            ctx.fill()
          }
        }

        // Bottom RAM + zram thermal bar
        var ry = padTop + gridH + 8
        ctx.fillStyle = rgba(fg, 0.10)
        roundRect(ctx, padX, ry, gridW, ribbonH, 4)
        ctx.fill()
        var mw = Math.max(8, gridW * Math.min(1.0, win.sMem / 100.0))
        ctx.fillStyle = rgba(st, 0.90)
        roundRect(ctx, padX, ry, mw, ribbonH, 4)
        ctx.fill()
      }

      // ---- 7. CORE ORBITS / KINETIC SOLAR SYSTEM ---------------------------
      function drawOrbit(ctx, w, h) {
        var cx = w * 0.5, cy = h * 0.5
        var s = Math.min(w, h)
        var fg = win.textColor, ac = win.accentColor, st = win.stateTint, wn = win.warnColor, cr = win.critColor

        // Outer subtle zram dust halo
        var rDust = s * 0.465
        ctx.strokeStyle = rgba(wn, win.sSwapPct > 1 ? (0.18 + 0.35 * Math.min(1, win.sSwapPct / 60)) : 0.08)
        ctx.lineWidth = 1.5
        ctx.beginPath()
        ctx.arc(cx, cy, rDust, 0, Math.PI * 2)
        ctx.stroke()

        // Central breathing RAM sphere
        var pulse = 0.5 + 0.5 * Math.sin(win.phase * 1.2)
        var rCore = s * (0.10 + 0.11 * Math.min(1.0, win.sMem / 100.0))
        var halo = ctx.createRadialGradient(cx, cy, rCore * 0.2, cx, cy, rCore * 1.9)
        halo.addColorStop(0.0, rgba(st, 0.55 + 0.15 * pulse))
        halo.addColorStop(0.5, rgba(st, 0.18))
        halo.addColorStop(1.0, rgba(st, 0.0))
        ctx.fillStyle = halo
        ctx.beginPath()
        ctx.arc(cx, cy, rCore * 1.9, 0, Math.PI * 2)
        ctx.fill()

        var coreGrad = ctx.createRadialGradient(cx - rCore * 0.25, cy - rCore * 0.25, rCore * 0.1, cx, cy, rCore)
        coreGrad.addColorStop(0.0, rgba(fg, 0.55))
        coreGrad.addColorStop(0.35, rgba(st, 0.92))
        coreGrad.addColorStop(1.0, rgba(st, 0.62))
        ctx.fillStyle = coreGrad
        ctx.beginPath()
        ctx.arc(cx, cy, rCore, 0, Math.PI * 2)
        ctx.fill()

        // Concentric core orbits with kinetic satellites + glowing trails
        var cores = win.coreLevels
        var angs = win.orbitAngles
        var n = Math.max(1, cores.length)
        var rMin = rCore + s * 0.055
        var rMax = s * 0.44
        for (var i = 0; i < n; i++) {
          var frac = n === 1 ? 0.5 : (i / (n - 1))
          var ro = rMin + (rMax - rMin) * frac
          var load = Math.max(0, Math.min(100, cores[i] || 0))
          var ang = (angs && i < angs.length) ? angs[i] : (i * 1.2)
          var dir = (i % 2 === 0) ? 1 : -1

          // Faint orbit track
          ctx.strokeStyle = rgba(fg, 0.08)
          ctx.lineWidth = 1
          ctx.beginPath()
          ctx.arc(cx, cy, ro, 0, Math.PI * 2)
          ctx.stroke()

          // Glowing comet trail proportional to that core's load
          var trailSpan = 0.22 + (load / 100.0) * 1.25
          var col = load > 80 ? cr : (load > 50 ? wn : ac)
          ctx.strokeStyle = rgba(col, 0.30 + 0.55 * (load / 100.0))
          ctx.lineWidth = Math.max(1.8, s * 0.011 + (load / 100.0) * 2.0)
          ctx.lineCap = "round"
          ctx.beginPath()
          if (dir > 0) ctx.arc(cx, cy, ro, ang - trailSpan, ang)
          else ctx.arc(cx, cy, ro, ang, ang + trailSpan)
          ctx.stroke()

          // Satellite planet dot
          var sx = cx + Math.cos(ang) * ro
          var sy = cy + Math.sin(ang) * ro
          var sr = Math.max(2.2, s * 0.014 + (load / 100.0) * (s * 0.012))
          ctx.fillStyle = rgba(col, 0.95)
          ctx.beginPath()
          ctx.arc(sx, sy, sr, 0, Math.PI * 2)
          ctx.fill()
          ctx.fillStyle = rgba(fg, 0.85)
          ctx.beginPath()
          ctx.arc(sx, sy, sr * 0.42, 0, Math.PI * 2)
          ctx.fill()
        }
      }

      // ---- 8. MEMORY BANK / SWISS WAFFLE STRATA ----------------------------
      function drawStrata(ctx, w, h) {
        var fg = win.textColor, ac = win.accentColor, st = win.stateTint, wn = win.warnColor
        var padX = 6, padTop = 8
        var sparkH = Math.max(18, Math.min(34, h * 0.16))
        var bankW = w - padX * 2
        var bankH = h - padTop - sparkH - 12
        if (bankH < 36 || bankW < 36) return

        // 10x10 hardware memory cell bank (each cell = 1% of RAM)
        var cols = 10, rows = 10
        var gap = Math.max(2.5, Math.min(5, Math.min(bankW, bankH) * 0.02))
        var cw = (bankW - gap * (cols - 1)) / cols
        var ch = (bankH - gap * (rows - 1)) / rows
        var cr = Math.min(5, Math.min(cw, ch) * 0.28)

        var memCells = Math.round(Math.max(0, Math.min(100, win.sMem)))
        var swapCells = Math.min(100 - memCells, Math.round(Math.max(0, win.sSwapPct * 0.5)))
        var shimmer = 0.5 + 0.5 * Math.sin(win.phase * 2.0)

        for (var r = 0; r < rows; r++) {
          for (var c = 0; c < cols; c++) {
            // Fill bottom-up, left-to-right like a physical memory rack
            var idx = (rows - 1 - r) * cols + c
            var x = padX + c * (cw + gap)
            var y = padTop + r * (ch + gap)
            if (idx < memCells) {
              var isEdge = (idx >= memCells - 2)
              ctx.fillStyle = rgba(st, isEdge ? (0.72 + 0.26 * shimmer) : 0.86)
            } else if (idx < memCells + swapCells) {
              ctx.fillStyle = rgba(wn, 0.58)
            } else {
              ctx.fillStyle = rgba(fg, 0.09)
            }
            roundRect(ctx, x, y, Math.max(2, cw), Math.max(2, ch), cr)
            ctx.fill()
          }
        }

        // Bottom live CPU micro-bar spark strip
        var sy = padTop + bankH + 10
        var cpuSer = (win.hist && win.hist.cpu && win.hist.cpu.length > 0) ? win.hist.cpu : [win.sCpu]
        var bars = Math.max(16, Math.min(40, Math.floor(bankW / 6)))
        var bgap = 2
        var bw = (bankW - bgap * (bars - 1)) / bars
        for (var b = 0; b < bars; b++) {
          var si = cpuSer.length - bars + b
          var v = (si >= 0 && si < cpuSer.length) ? Math.max(0, Math.min(100, Number(cpuSer[si]) || 0)) : 0
          var bh = Math.max(2, (v / 100.0) * sparkH)
          var bx = padX + b * (bw + bgap)
          var by = sy + sparkH - bh
          ctx.fillStyle = v > 75 ? rgba(win.critColor, 0.88) : (v > 45 ? rgba(wn, 0.84) : rgba(ac, 0.78))
          roundRect(ctx, bx, by, Math.max(1.5, bw), bh, Math.min(2, bw * 0.4))
          ctx.fill()
        }
      }

      function roundRect(ctx, x, y, w, h, r) {
        r = Math.min(r, w * 0.5, h * 0.5)
        ctx.beginPath()
        ctx.moveTo(x + r, y)
        ctx.arcTo(x + w, y, x + w, y + h, r)
        ctx.arcTo(x + w, y + h, x, y + h, r)
        ctx.arcTo(x, y + h, x, y, r)
        ctx.arcTo(x, y, x + w, y, r)
        ctx.closePath()
      }
    }

    // Optional minimal numeric telemetry (hidden completely when showLabels === false)
    Column {
      visible: win.showLabels && (win.viewMode === "rings" || win.viewMode === "horizon")
      anchors.centerIn: parent
      spacing: 1
      Text {
        textFormat: Text.PlainText
        anchors.horizontalCenter: parent.horizontalCenter
        text: Math.round(win.sMem) + "%"
        color: win.textColor
        font.family: win.monoFont
        font.pixelSize: Math.max(15, Math.min(34, Math.min(shell.width, shell.height) * 0.135))
        font.bold: true
      }
      Text {
        textFormat: Text.PlainText
        anchors.horizontalCenter: parent.horizontalCenter
        text: "CPU " + Math.round(win.sCpu) + "%"
        color: Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.72)
        font.family: win.monoFont
        font.pixelSize: Math.max(9, Math.min(13, Math.min(shell.width, shell.height) * 0.05))
      }
    }

    // Corner minimal pills for non-centered styles when labels are enabled
    Row {
      visible: win.showLabels && (win.viewMode === "pulse" || win.viewMode === "cores"
                                  || win.viewMode === "dial" || win.viewMode === "matrix"
                                  || win.viewMode === "orbit" || win.viewMode === "strata")
      anchors.left: parent.left
      anchors.top: parent.top
      anchors.margins: 12
      spacing: 8
      opacity: (stageHover.containsMouse || chromeHover.hovered) ? 0.12 : 0.88
      Behavior on opacity { NumberAnimation { duration: 160 } }

      Text {
        textFormat: Text.PlainText
        text: "CPU " + Math.round(win.sCpu) + "%"
        color: win.accentColor
        font.family: win.monoFont
        font.pixelSize: 11
        font.bold: true
      }
      Text {
        textFormat: Text.PlainText
        text: "RAM " + Math.round(win.sMem) + "%"
        color: win.stateTint
        font.family: win.monoFont
        font.pixelSize: 11
        font.bold: true
      }
    }

    // Hover & interaction layer (scroll/double-click cycles styles; hover reveals grab + controls)
    MouseArea {
      id: stageHover
      anchors.fill: parent
      hoverEnabled: true
      acceptedButtons: Qt.LeftButton | Qt.RightButton
      onDoubleClicked: win.cycleMode(1)
      onClicked: function(ev) {
        if (ev.button === Qt.RightButton) win.cycleMode(1)
      }
      onWheel: function(ev) {
        if (ev.angleDelta.y > 0) win.cycleMode(-1)
        else if (ev.angleDelta.y < 0) win.cycleMode(1)
      }
    }

    // Auto-hiding hover control pill with dedicated GRAB-TO-MOVE handle
    Rectangle {
      id: chromeBar
      anchors.top: parent.top
      anchors.left: parent.left
      anchors.right: parent.right
      anchors.margins: 8
      height: 26
      radius: 13
      color: Qt.rgba(win.bgColor.r, win.bgColor.g, win.bgColor.b, 0.88)
      border.width: 1
      border.color: Qt.rgba(win.borderColor.r, win.borderColor.g, win.borderColor.b, 0.55)
      opacity: (stageHover.containsMouse || chromeHover.hovered || resizeHover.hovered) ? 1.0 : 0.0
      visible: opacity > 0.01
      Behavior on opacity { NumberAnimation { duration: 150; easing.type: Easing.OutCubic } }

      HoverHandler { id: chromeHover }

      // Entire background of the hover bar acts as a smooth Wayland move handle
      MouseArea {
        anchors.fill: parent
        acceptedButtons: Qt.NoButton
        cursorShape: Qt.OpenHandCursor
      }
      DragHandler {
        target: null
        onActiveChanged: if (active) win.startSystemMove()
      }

      // Left: explicit ⠿ grab grip + 8 visual style dots
      Row {
        id: leftControls
        anchors.left: parent.left
        anchors.leftMargin: 7
        anchors.verticalCenter: parent.verticalCenter
        spacing: 5

        // Explicit drag grab indicator (drag anywhere on it or the bar to move)
        Text {
          textFormat: Text.PlainText
          text: "\u28BF"  // ⠿
          color: Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.72)
          font.family: win.monoFont
          font.pixelSize: 12
          anchors.verticalCenter: parent.verticalCenter
        }

        Repeater {
          model: win.modes
          Rectangle {
            required property string modelData
            property bool active: win.viewMode === modelData
            width: active ? 13 : 6
            height: 6
            radius: 3
            anchors.verticalCenter: parent.verticalCenter
            color: active ? win.accentColor : Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.32)
            Behavior on width { NumberAnimation { duration: 150; easing.type: Easing.OutCubic } }
            MouseArea {
              anchors.fill: parent
              anchors.margins: -3
              cursorShape: Qt.PointingHandCursor
              onClicked: win.viewMode = modelData
            }
          }
        }
      }

      // Right: surface toggle (G), numbers toggle (L), close (×)
      Row {
        anchors.right: parent.right
        anchors.rightMargin: 6
        anchors.verticalCenter: parent.verticalCenter
        spacing: 3

        Typo {
          id: monTypo
          family: win.monoFont
          dpr: Screen.devicePixelRatio || 1
        }
        // 3 predefined widget sizes: click cycles S -> M -> L -> S
        Rectangle {
          width: 19; height: 18; radius: 6
          color: sizeMa.containsMouse
                 ? Qt.rgba(win.accentColor.r, win.accentColor.g, win.accentColor.b, 0.22)
                 : (win.sizePreset !== 1 ? Qt.rgba(win.accentColor.r, win.accentColor.g, win.accentColor.b, 0.12) : "transparent")
          border.width: win.sizePreset !== 1 ? 1 : 0
          border.color: Qt.rgba(win.accentColor.r, win.accentColor.g, win.accentColor.b, 0.45)
          Text {
            id: sizeTxt
            textFormat: Text.PlainText
            width: parent.width
            y: monTypo.capY(parent.height, sizeTxt)
            horizontalAlignment: Text.AlignHCenter
            text: win.sizeLabel
            color: (sizeMa.containsMouse || win.sizePreset !== 1) ? win.accentColor : win.textColor
            font.family: win.monoFont
            font.pixelSize: 10
            font.bold: true
          }
          MouseArea {
            id: sizeMa
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: win.cycleSizePreset()
          }
        }
        Rectangle {
          width: 19; height: 18; radius: 6
          color: surfMa.containsMouse ? Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.16) : "transparent"
          Text {
            id: surfTxt
            textFormat: Text.PlainText
            x: monTypo.glyphX(parent.width, surfTxt)
            y: monTypo.glyphY(parent.height, surfTxt)
            text: win.surfaceMode === "clear" ? "○" : (win.surfaceMode === "glass" ? "◐" : "●")
            color: win.textColor
            font.family: win.monoFont
            font.pixelSize: 11
          }
          MouseArea {
            id: surfMa
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: win.cycleSurface()
          }
        }

        Rectangle {
          width: 19; height: 18; radius: 6
          color: lblMa.containsMouse ? Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.16) : "transparent"
          Text {
            id: lblTxt
            textFormat: Text.PlainText
            width: parent.width
            y: monTypo.capY(parent.height, lblTxt)
            horizontalAlignment: Text.AlignHCenter
            text: "#"
            color: win.showLabels ? win.accentColor : Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.45)
            font.family: win.monoFont
            font.pixelSize: 11
            font.bold: true
          }
          MouseArea {
            id: lblMa
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: win.labelsToggled(!win.showLabels)
          }
        }

        Rectangle {
          width: 19; height: 18; radius: 6
          color: clsMa.containsMouse ? Qt.rgba(win.critColor.r, win.critColor.g, win.critColor.b, 0.25) : "transparent"
          Text {
            id: clsTxt
            textFormat: Text.PlainText
            x: monTypo.glyphX(parent.width, clsTxt)
            y: monTypo.glyphY(parent.height, clsTxt)
            text: "×"
            color: clsMa.containsMouse ? win.critColor : win.textColor
            font.family: win.monoFont
            font.pixelSize: 13
            font.bold: true
          }
          MouseArea {
            id: clsMa
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: win.closeRequested()
          }
        }
      }
    }

    // Subtle bottom-right resize corner grip (appears only on hover)
    Item {
      anchors.right: parent.right
      anchors.bottom: parent.bottom
      width: 18
      height: 18
      opacity: (stageHover.containsMouse || chromeHover.hovered || resizeHover.hovered) ? 0.65 : 0.0
      visible: opacity > 0.01
      Behavior on opacity { NumberAnimation { duration: 150 } }

      HoverHandler { id: resizeHover }
      MouseArea {
        anchors.fill: parent
        acceptedButtons: Qt.NoButton
        cursorShape: Qt.SizeFDiagCursor
      }
      DragHandler {
        target: null
        onActiveChanged: if (active) win.startSystemResize(Qt.RightEdge | Qt.BottomEdge)
      }
      Canvas {
        anchors.fill: parent
        renderTarget: Canvas.Image
        onPaint: {
          var ctx = getContext("2d")
          ctx.reset()
          var fg = win.textColor
          ctx.strokeStyle = "rgba(" + Math.round(fg.r * 255) + "," + Math.round(fg.g * 255) + "," + Math.round(fg.b * 255) + ",0.7)"
          ctx.lineWidth = 1.4
          ctx.lineCap = "round"
          ctx.beginPath()
          ctx.moveTo(7, 14); ctx.lineTo(14, 7)
          ctx.moveTo(11, 14); ctx.lineTo(14, 11)
          ctx.stroke()
        }
      }
    }
  }
}
