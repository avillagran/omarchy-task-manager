// 100% visual, theme-reactive, Vitro-friendly system monitor windows.
// Each instance is a real Wayland toplevel (FloatingWindow) that scales
// cleanly to any aspect ratio and hides all chrome unless hovered.
//
// Five distinct graphical views fed directly by the Task Manager's live
// history & state (zero extra processes, zero network, zero disk writes):
//   - "rings"   : Orbital concentric gauges (RAM + zram + CPU + PSI + per-core ticks)
//   - "pulse"   : Live gradient oscilloscope waveform (CPU + RAM + memory strata)
//   - "cores"   : Segmented VU equalizer matrix with gravity peak-hold caps
//   - "horizon" : Dual-wave liquid memory tank (fill = RAM, wave motion = CPU)
//   - "radar"   : Polar per-core radar polygon with live Omi mascot telemetry
import QtQuick 6.11
import Quickshell

FloatingWindow {
  id: win

  // Canonical launcher slot identity (restored whenever this window re-opens)
  property string slotMode: "rings"
  // Active visual style of this monitor window: "rings" | "pulse" | "cores" | "horizon" | "radar"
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
    "radar": "Core Radar"
  })
  property string tipSurface: "Surface"
  property string tipLabels: "Numbers"
  property string tipClose: "Close"

  signal closeRequested()
  signal surfaceCycled(string nextSurface)
  signal labelsToggled(bool nextLabels)

  readonly property var modes: ["rings", "pulse", "cores", "horizon", "radar"]
  readonly property string modeTitle: (modeLabels && modeLabels[viewMode]) ? modeLabels[viewMode] : viewMode

  title: "Omarchy Monitor · " + modeTitle
  color: "transparent"
  minimumSize: Qt.size(160, 120)
  implicitWidth: viewMode === "pulse" ? 380 : (viewMode === "cores" ? 320 : (viewMode === "horizon" ? 250 : 270))
  implicitHeight: viewMode === "pulse" ? 190 : (viewMode === "cores" ? 210 : (viewMode === "horizon" ? 270 : 270))

  onClosed: win.closeRequested()

  // Smoothed visual metrics (so gauges & fluid glide instead of jumping)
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

  // Per-core latest slice + smooth peak-hold state for VU bars & radar
  property var coreTargets: []
  property var coreLevels: []
  property var corePeaks: []
  property real phase: 0.0
  property real radarAngle: 0.0

  function refreshCores() {
    var cs = (hist && hist.cores && hist.cores.length > 0) ? hist.cores[hist.cores.length - 1] : null
    if (!cs || !cs.length) {
      // Fallback synthetic 4-bar pulse from overall CPU before first history sample arrives
      coreTargets = [cpuPct, cpuPct * 0.85, cpuPct * 0.92, cpuPct * 0.78]
    } else {
      var out = []
      for (var i = 0; i < cs.length; i++) out.push(Math.max(0, Math.min(100, Number(cs[i]) || 0)))
      coreTargets = out
    }
    if (coreLevels.length !== coreTargets.length) {
      coreLevels = coreTargets.slice()
      corePeaks = coreTargets.slice()
    }
  }

  onHistChanged: { refreshCores(); stageCanvas.requestPaint() }
  onCpuPctChanged: { if (!hist || !hist.cores || !hist.cores.length) refreshCores() }
  onSCpuChanged: if (visible) stageCanvas.requestPaint()
  onSMemChanged: if (visible) stageCanvas.requestPaint()
  onSPsiChanged: if (visible) stageCanvas.requestPaint()
  onSSwapPctChanged: if (visible) stageCanvas.requestPaint()
  onViewModeChanged: if (visible) stageCanvas.requestPaint()
  onSurfaceModeChanged: if (visible) stageCanvas.requestPaint()
  onShowLabelsChanged: if (visible) stageCanvas.requestPaint()
  onBgColorChanged: if (visible) stageCanvas.requestPaint()
  onTextColorChanged: if (visible) stageCanvas.requestPaint()
  onAccentColorChanged: if (visible) stageCanvas.requestPaint()
  onVisibleChanged: {
    if (visible) {
      viewMode = slotMode
      refreshCores()
      stageCanvas.requestPaint()
    }
  }

  // Lightweight 20 fps animation clock — runs ONLY while this window is visible.
  Timer {
    id: animClock
    interval: 50
    running: win.visible
    repeat: true
    onTriggered: {
      // Wave & radar speed react organically to live CPU load
      var speed = 0.045 + Math.min(100, win.sCpu) * 0.0022
      win.phase = (win.phase + speed) % (Math.PI * 200)
      win.radarAngle = (win.radarAngle + 0.035 + Math.min(100, win.sCpu) * 0.0009) % (Math.PI * 2)

      // Smooth core bar interpolation + gravity peak-hold decay
      var n = win.coreTargets.length
      if (n > 0) {
        var lv = win.coreLevels
        var pk = win.corePeaks
        if (lv.length !== n) { lv = win.coreTargets.slice(); pk = win.coreTargets.slice() }
        for (var i = 0; i < n; i++) {
          var t = win.coreTargets[i]
          lv[i] = lv[i] + (t - lv[i]) * 0.24
          if (lv[i] >= pk[i]) pk[i] = lv[i]
          else pk[i] = Math.max(lv[i], pk[i] - 0.85)
        }
        win.coreLevels = lv
        win.corePeaks = pk
      }
      stageCanvas.requestPaint()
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

    // Keyboard shortcuts when window has focus (1-5 switch style, G surface, L labels, Esc close)
    focus: true
    Keys.onPressed: function(ev) {
      if (ev.key === Qt.Key_1) { win.viewMode = "rings"; ev.accepted = true }
      else if (ev.key === Qt.Key_2) { win.viewMode = "pulse"; ev.accepted = true }
      else if (ev.key === Qt.Key_3) { win.viewMode = "cores"; ev.accepted = true }
      else if (ev.key === Qt.Key_4) { win.viewMode = "horizon"; ev.accepted = true }
      else if (ev.key === Qt.Key_5) { win.viewMode = "radar"; ev.accepted = true }
      else if (ev.key === Qt.Key_Right || ev.key === Qt.Key_Tab) { win.cycleMode(1); ev.accepted = true }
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

    // Main vector visualization stage
    Canvas {
      id: stageCanvas
      anchors.fill: parent
      anchors.margins: 10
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
        else drawRadar(ctx, w, h)
      }

      function rgba(c, a) {
        return "rgba(" + Math.round(c.r * 255) + "," + Math.round(c.g * 255) + "," + Math.round(c.b * 255) + "," + a + ")"
      }

      // ---- 1. ORBITAL RINGS ------------------------------------------------
      function drawRings(ctx, w, h) {
        var cx = w * 0.5, cy = h * 0.5
        var s = Math.min(w, h)
        var fg = win.textColor, ac = win.accentColor, st = win.stateTint, wn = win.warnColor
        var startA = -Math.PI * 0.5

        // Outer constellation: per-core radial ticks orbiting the gauge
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

        // Ring 1 (Outer): RAM % + zram/swap halo
        var rMem = s * 0.365
        var lwMem = Math.max(5, s * 0.052)
        ctx.strokeStyle = rgba(fg, 0.11)
        ctx.lineWidth = lwMem
        ctx.lineCap = "round"
        ctx.beginPath()
        ctx.arc(cx, cy, rMem, 0, Math.PI * 2)
        ctx.stroke()

        // Compressed zram/swap secondary arc (trailing behind RAM arc)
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

        // Active RAM arc + soft halo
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

        // Luminous leading bead on RAM arc
        var mx = cx + Math.cos(startA + memAng) * rMem
        var my = cy + Math.sin(startA + memAng) * rMem
        ctx.fillStyle = rgba(fg, 0.95)
        ctx.beginPath()
        ctx.arc(mx, my, lwMem * 0.34, 0, Math.PI * 2)
        ctx.fill()

        // Ring 2 (Middle): CPU %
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

        // Ring 3 (Inner breathing core): Pressure / PSI pulse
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
          // Pure visual center emblem: crisp status dot + frozen pips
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

        // Subtle horizon grid lines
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
          // Area fill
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

          // Ridge stroke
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

        // Back wave: RAM (warm/state tinted)
        drawSmoothSeries(memSer, rgba(st, 0.70), rgba(st, 0.24), rgba(st, 0.02), 1.8, false)
        // Front wave: CPU (vibrant accent + live pulsing tip)
        drawSmoothSeries(cpuSer, rgba(ac, 0.96), rgba(ac, 0.34), rgba(ac, 0.03), 2.4, true)

        // Bottom proportional Memory Strata ribbon: Active RAM | zram | Free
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

        // Bottom sleek RAM + zram bar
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

        // Subtle tank interior backdrop
        ctx.fillStyle = rgba(fg, 0.05)
        ctx.fillRect(pad, pad, tw, th)

        // Fill level from bottom = sMem %
        var levelFrac = Math.max(0.06, Math.min(0.96, win.sMem / 100.0))
        var surfaceY = pad + th * (1.0 - levelFrac)
        var amp = Math.max(3, Math.min(12, th * (0.02 + 0.032 * (win.sCpu / 100.0))))

        // Back wave (deeper translucent layer)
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

        // Front wave (primary RAM fluid with vertical gradient)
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

        // Glowing crest line on front wave
        ctx.strokeStyle = rgba(fg, 0.45)
        ctx.lineWidth = 1.5
        ctx.beginPath()
        for (var x3 = 0; x3 <= tw; x3 += 4) {
          var wy3 = surfaceY + Math.sin(x3 * 0.034 + win.phase * 1.15) * amp
          if (x3 === 0) ctx.moveTo(pad + x3, wy3)
          else ctx.lineTo(pad + x3, wy3)
        }
        ctx.stroke()

        // Dense bottom stratum representing zram/swap compressed pool
        if (win.sSwapPct > 0.5) {
          var swapH = Math.min(th * 0.26, th * (win.sSwapPct / 100.0) * 0.45)
          ctx.fillStyle = rgba(wn, 0.34)
          ctx.fillRect(pad, pad + th - swapH, tw, swapH)
        }

        // Rising bubbles proportional to CPU load / pressure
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

        // Subtle glass gauge ticks along right wall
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

        // Outer glass rim
        ctx.strokeStyle = rgba(fg, 0.16)
        ctx.lineWidth = 1.2
        roundRect(ctx, pad, pad, tw, th, r)
        ctx.stroke()
      }

      // ---- 5. POLAR CORE RADAR + OMI ---------------------------------------
      function drawRadar(ctx, w, h) {
        var cx = w * 0.5, cy = h * 0.5
        var s = Math.min(w, h)
        var maxR = s * 0.43
        var fg = win.textColor, ac = win.accentColor, st = win.stateTint

        // Outer RAM perimeter arc
        var startA = -Math.PI * 0.5
        var rOuter = s * 0.47
        ctx.strokeStyle = rgba(fg, 0.10)
        ctx.lineWidth = Math.max(3, s * 0.022)
        ctx.beginPath()
        ctx.arc(cx, cy, rOuter, 0, Math.PI * 2)
        ctx.stroke()
        ctx.strokeStyle = rgba(st, 0.85)
        ctx.lineCap = "round"
        ctx.beginPath()
        ctx.arc(cx, cy, rOuter, startA, startA + Math.max(0.02, Math.min(1.0, win.sMem / 100.0)) * Math.PI * 2)
        ctx.stroke()

        // Concentric radar rings
        ctx.strokeStyle = rgba(fg, 0.10)
        ctx.lineWidth = 1
        for (var k = 1; k <= 3; k++) {
          ctx.beginPath()
          ctx.arc(cx, cy, maxR * (k / 3), 0, Math.PI * 2)
          ctx.stroke()
        }

        // Rotating radar sweep wedge
        var sw = win.radarAngle
        ctx.fillStyle = rgba(ac, 0.08)
        ctx.beginPath()
        ctx.moveTo(cx, cy)
        ctx.arc(cx, cy, maxR, sw - 0.55, sw)
        ctx.closePath()
        ctx.fill()
        ctx.strokeStyle = rgba(ac, 0.42)
        ctx.lineWidth = 1.2
        ctx.beginPath()
        ctx.moveTo(cx, cy)
        ctx.lineTo(cx + Math.cos(sw) * maxR, cy + Math.sin(sw) * maxR)
        ctx.stroke()

        // Spokes + living core polygon
        var cores = win.coreLevels
        var n = Math.max(3, cores.length)
        var pts = []
        for (var i = 0; i < n; i++) {
          var a = startA + (i / n) * Math.PI * 2
          ctx.strokeStyle = rgba(fg, 0.08)
          ctx.lineWidth = 1
          ctx.beginPath()
          ctx.moveTo(cx, cy)
          ctx.lineTo(cx + Math.cos(a) * maxR, cy + Math.sin(a) * maxR)
          ctx.stroke()

          var v = i < cores.length ? cores[i] : win.sCpu
          var rr = maxR * (0.24 + 0.74 * Math.max(0, Math.min(1, v / 100.0)))
          pts.push({ x: cx + Math.cos(a) * rr, y: cy + Math.sin(a) * rr })
        }

        ctx.fillStyle = rgba(ac, 0.24)
        ctx.strokeStyle = rgba(ac, 0.92)
        ctx.lineWidth = 2
        ctx.beginPath()
        for (var j = 0; j < pts.length; j++) {
          if (j === 0) ctx.moveTo(pts[j].x, pts[j].y)
          else ctx.lineTo(pts[j].x, pts[j].y)
        }
        ctx.closePath()
        ctx.fill()
        ctx.stroke()

        for (var m = 0; m < pts.length; m++) {
          ctx.fillStyle = rgba(fg, 0.92)
          ctx.beginPath()
          ctx.arc(pts[m].x, pts[m].y, 2.4, 0, Math.PI * 2)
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

    // Living Omi mascot in the center of Radar mode — loaded ONLY while this
    // radar window is visible so hidden delegates never run blink timers.
    Loader {
      active: win.visible && win.viewMode === "radar"
      anchors.centerIn: parent
      sourceComponent: OmiFace {
        width: Math.max(26, Math.min(54, Math.min(shell.width, shell.height) * 0.20))
        height: width
        tint: win.stateTint
        cursorX: stageHover.mouseX
        cursorY: stageHover.mouseY
        cursorValid: stageHover.containsMouse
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

    // Corner minimal pills for pulse / cores / radar when labels are enabled
    Row {
      visible: win.showLabels && (win.viewMode === "pulse" || win.viewMode === "cores" || win.viewMode === "radar")
      anchors.left: parent.left
      anchors.top: parent.top
      anchors.margins: 12
      spacing: 8
      opacity: stageHover.containsMouse ? 0.15 : 0.88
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

    // Hover & interaction layer (scroll/double-click cycles styles; hover reveals micro-controls)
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

    // Auto-hiding hover control pill (zero permanent chrome for clean Vitro widgets)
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
      opacity: (stageHover.containsMouse || chromeHover.hovered) ? 1.0 : 0.0
      visible: opacity > 0.01
      Behavior on opacity { NumberAnimation { duration: 150; easing.type: Easing.OutCubic } }

      HoverHandler { id: chromeHover }

      // Left: 5 visual style dots
      Row {
        anchors.left: parent.left
        anchors.leftMargin: 8
        anchors.verticalCenter: parent.verticalCenter
        spacing: 5
        Repeater {
          model: win.modes
          Rectangle {
            required property string modelData
            property bool active: win.viewMode === modelData
            width: active ? 16 : 8
            height: 8
            radius: 4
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
        spacing: 4

        Rectangle {
          width: 20; height: 18; radius: 6
          color: surfMa.containsMouse ? Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.16) : "transparent"
          Text {
            textFormat: Text.PlainText
            anchors.centerIn: parent
            text: win.surfaceMode === "clear" ? "○" : (win.surfaceMode === "glass" ? "◐" : "●")
            color: win.textColor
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
          width: 20; height: 18; radius: 6
          color: lblMa.containsMouse ? Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.16) : "transparent"
          Text {
            textFormat: Text.PlainText
            anchors.centerIn: parent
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
          width: 20; height: 18; radius: 6
          color: clsMa.containsMouse ? Qt.rgba(win.critColor.r, win.critColor.g, win.critColor.b, 0.25) : "transparent"
          Text {
            textFormat: Text.PlainText
            anchors.centerIn: parent
            text: "×"
            color: clsMa.containsMouse ? win.critColor : win.textColor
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
  }
}
