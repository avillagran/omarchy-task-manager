// Graphical multi-GPU monitor tab for Omarchy Task Manager.
// Supports NVIDIA (multi-GPU discrete), Apple Silicon AGX (unified memory),
// AMD (amdgpu), Intel (i915/xe), and generic DRM/GEM drivers.
//
// Layout, top to bottom: GPU switcher cards (2+ GPUs), hero telemetry (radial
// load gauge, memory bar, KPI cards), activity graph + engine bars, and the
// GPU process table. Sections yield by priority on small cards.
//
// Standalone (QtQuick only, colors passed in). Smooth conveyor-belt graph
// scrolling and eased gauge/bar transitions run ONLY while the tab is visible
// (zero idle cost when closed or on another tab), capped at ~60 fps.
pragma ComponentBehavior: Bound
import QtQuick 6.11
import QtQuick.Layouts

Item {
  id: gv

  // Data fed by BarWidget.qml (`task-manager gpus` every 1s while tab is active).
  property var gpus: []
  property var gpuProcs: []
  // { gpuId: { util: [], mem: [], power: [], temp: [], fan: [], jobs: [], clock: [] } }
  property var gpuHistory: ({})
  property string selectedGpuId: ""
  property bool loading: false
  // Poll cadence, monotonic sample counter, and ring-buffer length behind gpuHistory.
  property real sampleSeconds: 1
  property int sampleSeq: 0
  property int historySlots: 60
  property bool animate: true

  // Smooth animation state (strictly gated on gv.visible && gv.animate -> zero idle CPU).
  property real slideT: 1.0
  property real animUtilPct: gv.utilPct
  property string _lastAnimGpuId: ""
  property double _lastSlidePaintMs: 0
  property double _lastGaugePaintMs: 0
  signal slideTick()

  Behavior on animUtilPct {
    enabled: gv.visible && gv.animate
    NumberAnimation { duration: 680; easing.type: Easing.OutCubic }
  }
  // Glide stepped by a ~10 fps Timer instead of a vsync-driven animation:
  // the curve moves about one sample width per second, so higher rates
  // only re-rasterize the Canvas (software, at the output scale) for no
  // visible gain. On a 120 Hz HiDPI panel the animation cost ~90% CPU.
  Timer {
    id: slideAnim
    interval: 100
    repeat: true
    property double t0: 0
    function begin() { t0 = Date.now(); restart() }
    onTriggered: {
      let f = Math.min(1, (Date.now() - t0) / Math.max(250, Math.round(gv.sampleSeconds * 1000)))
      gv.slideT = f
      if (f >= 1) stop()
    }
  }

  // Theme & typography tokens passed from BarWidget (Omarchy Commons.Color / Style).
  property color textColor: "#c0caf5"
  property color accentColor: "#9ece6a"
  property color warningColor: "#e0af68"
  property color urgentColor: "#f7768e"
  property color mutedColor: "#787c99"
  property color bgColor: "#1a1b26"
  property color borderColor: "#292e42"
  property string fontFamily: "sans-serif"
  property string monoFamily: "monospace"
  // Explicit Nerd Font family: the PUA glyphs below render as tofu otherwise.
  property string iconFamily: "JetBrainsMono Nerd Font"
  property int cornerRadius: 8
  property int bodySize: 13
  property int captionSize: 11
  property int titleSize: 15

  Typo {
    id: typo
    family: gv.monoFamily
    dpr: Screen.devicePixelRatio || 1
  }

  // Callbacks & translations supplied by BarWidget.
  property var trFn: function(k) { return k }
  property var fmtMemFn: function(mb) { return mb >= 1024 ? (mb / 1024).toFixed(1) + " GB" : Math.round(mb) + " MB" }
  property var usageColorFn: function(pct) {
    if (pct >= 90) return gv.urgentColor
    if (pct >= 75) return gv.warningColor
    return gv.accentColor
  }

  signal killPidRequested(int pid)
  signal refreshRequested()

  property string procSort: "gpu"     // "gpu" | "mem"

  // Activity graph series toggles (legend pills).
  property bool showUtil: true
  property bool showMem: true
  property bool showPower: false
  property bool showTemp: false

  readonly property int cap1: Math.max(9, gv.captionSize - 1)
  readonly property int cap2: Math.max(9, gv.captionSize - 2)

  // Material Design glyphs present in every Nerd Font (explicit family above).
  readonly property string glyphGpu: "󰢮"     // expansion card
  readonly property string glyphPower: "󰉁"   // flash
  readonly property string glyphTemp: "󰔏"    // thermometer
  readonly property string glyphFan: "󰈐"     // fan
  readonly property string glyphClock: "󰓅"   // speedometer
  readonly property string glyphJobs: "󰐰"    // pulse
  readonly property string glyphKill: "󰅖"    // close

  // --- responsive layout flags ---------------------------------------------
  readonly property bool multi: !!gv.gpus && gv.gpus.length > 1
  readonly property bool wide: gv.width >= 620
  readonly property bool compactCols: gv.width < 540
  // Height of the always-on blocks (switcher + full hero). Sections yield in
  // this order as the card gets shorter: engines, graph, KPI cards.
  readonly property real fixedTop: (gv.multi ? 66 : 0) + (gv.wide ? 176 : 214)
  readonly property bool showKpis: gv.height >= gv.fixedTop + 112
  readonly property bool showGraph: gv.height >= gv.fixedTop + 272
  readonly property bool hasEngines: !!gv.activeGpu && !!gv.activeGpu.engines && gv.activeGpu.engines.length > 0
  readonly property bool showEngines: gv.hasEngines && gv.showGraph && (gv.wide || gv.height >= gv.fixedTop + 360)
  readonly property int graphH: Math.max(132, Math.min(184, Math.round(gv.height * 0.215)))
  readonly property int typeColW: 40
  readonly property int gpuColW: gv.compactCols ? 40 : 104
  readonly property int memColW: gv.compactCols ? 64 : 116

  // --- helpers ---------------------------------------------------------------
  function dim(a) {
    return Qt.rgba(gv.textColor.r, gv.textColor.g, gv.textColor.b, a)
  }
  function tint(c, a) {
    return Qt.rgba(c.r, c.g, c.b, a)
  }
  // Opaque blend from a to b (canvas gradients without alpha seams).
  function mix(a, b, t) {
    return Qt.rgba(a.r + (b.r - a.r) * t, a.g + (b.g - a.g) * t, a.b + (b.b - a.b) * t, 1)
  }
  function has(v) {
    return v !== null && v !== undefined
  }
  function clampPct(v) {
    return Math.max(0, Math.min(100, v || 0))
  }
  function groupNum(v) {
    return String(Math.round(v || 0)).replace(/\B(?=(\d{3})+(?!\d))/g, ",")
  }
  function peakOf(arr) {
    let m = 0
    if (!arr) return 0
    for (let i = 0; i < arr.length; i++) if (arr[i] > m) m = arr[i]
    return m
  }

  function shortGpuName(name) {
    if (!name) return "GPU"
    return name
      .replace(/^NVIDIA GeForce\s+/i, "")
      .replace(/^NVIDIA\s+/i, "")
      .replace(/^AMD Radeon\s+/i, "Radeon ")
      .replace(/^Intel\(R\)\s+/i, "Intel ")
  }

  readonly property var activeGpu: {
    if (!gv.gpus || gv.gpus.length === 0) return null
    for (let i = 0; i < gv.gpus.length; i++) {
      if (gv.gpus[i].id === gv.selectedGpuId) return gv.gpus[i]
    }
    return gv.gpus[0]
  }

  readonly property var activeHist: {
    let h = (gv.activeGpu && gv.gpuHistory) ? gv.gpuHistory[gv.activeGpu.id] : null
    return h || ({ util: [], mem: [], power: [], temp: [], fan: [], jobs: [], clock: [] })
  }

  readonly property var filteredProcs: {
    if (!gv.activeGpu || !gv.gpuProcs) return []
    let gid = gv.activeGpu.id
    let list = []
    for (let i = 0; i < gv.gpuProcs.length; i++) {
      if (gv.gpuProcs[i].gpu_id === gid) list.push(gv.gpuProcs[i])
    }
    list.sort(function(a, b) {
      if (gv.procSort === "mem") {
        if ((b.mem_mb || 0) !== (a.mem_mb || 0)) return (b.mem_mb || 0) - (a.mem_mb || 0)
        return (b.gpu_pct || 0) - (a.gpu_pct || 0)
      }
      if ((b.gpu_pct || 0) !== (a.gpu_pct || 0)) return (b.gpu_pct || 0) - (a.gpu_pct || 0)
      return (b.mem_mb || 0) - (a.mem_mb || 0)
    })
    return list
  }

  // Keyboard navigation state for GPU process table + series toggles.
  property int selIdx: -1
  onFilteredProcsChanged: {
    if (gv.filteredProcs.length === 0) gv.selIdx = -1
    else if (gv.selIdx >= gv.filteredProcs.length) gv.selIdx = gv.filteredProcs.length - 1
  }
  function handleKey(ev) {
    let n = gv.filteredProcs.length
    if (ev.key === Qt.Key_Down) {
      if (n > 0) {
        gv.selIdx = (gv.selIdx < 0) ? 0 : Math.min(n - 1, gv.selIdx + 1)
        procList.positionViewAtIndex(gv.selIdx, ListView.Contain)
      }
      ev.accepted = true; return true
    }
    if (ev.key === Qt.Key_Up) {
      if (n > 0) {
        gv.selIdx = (gv.selIdx <= 0) ? 0 : gv.selIdx - 1
        procList.positionViewAtIndex(gv.selIdx, ListView.Contain)
      }
      ev.accepted = true; return true
    }
    if ((ev.key === Qt.Key_X || ev.key === Qt.Key_Delete) && gv.selIdx >= 0 && gv.selIdx < n) {
      let p = gv.filteredProcs[gv.selIdx]
      if (p && p.pid > 0) gv.killPidRequested(p.pid)
      ev.accepted = true; return true
    }
    if (ev.key === Qt.Key_S) {
      gv.procSort = (gv.procSort === "gpu") ? "mem" : "gpu"
      ev.accepted = true; return true
    }
    if (ev.key === Qt.Key_U) { gv.showUtil = !gv.showUtil; ev.accepted = true; return true }
    if (ev.key === Qt.Key_M) { gv.showMem = !gv.showMem; ev.accepted = true; return true }
    if (ev.key === Qt.Key_P) { gv.showPower = !gv.showPower; ev.accepted = true; return true }
    if (ev.key === Qt.Key_T) { gv.showTemp = !gv.showTemp; ev.accepted = true; return true }
    return false
  }

  readonly property real utilPct: gv.activeGpu ? gv.clampPct(gv.activeGpu.util_pct) : 0

  readonly property real memPct: {
    let g = gv.activeGpu
    if (!g || !g.mem_total_mb || g.mem_total_mb <= 0) return 0
    return gv.clampPct((g.mem_used_mb / g.mem_total_mb) * 100)
  }

  // Scale for the power gauge: the driver's limit when it reports one, else a
  // round ceiling above the peak seen in the history window.
  readonly property bool powerLimited: !!gv.activeGpu && gv.activeGpu.power_limit_w > 0
  readonly property real powerCap: {
    let g = gv.activeGpu
    if (!g) return 1
    if (gv.powerLimited) return g.power_limit_w
    let peak = Math.max(gv.peakOf(gv.activeHist.power), g.power_w || 0)
    if (g.unified) return Math.max(30, Math.ceil(peak / 10) * 10)
    return Math.max(50, Math.ceil(peak * 1.1 / 25) * 25)
  }
  readonly property real powerPct: {
    let g = gv.activeGpu
    if (!g || !gv.has(g.power_w)) return 0
    return gv.clampPct((g.power_w / gv.powerCap) * 100)
  }

  readonly property real tempPct: {
    let g = gv.activeGpu
    if (!g || !gv.has(g.temp_c)) return 0
    return gv.clampPct(((g.temp_c - 25) / 70) * 100)
  }

  function tempColor(c) {
    if (c >= 82) return gv.urgentColor
    if (c >= 68) return gv.warningColor
    return gv.accentColor
  }

  function engineSummary(p) {
    if (!p || !p.engines) return ""
    let keys = Object.keys(p.engines)
    if (keys.length === 0) return ""
    let parts = []
    for (let i = 0; i < keys.length; i++) {
      let k = keys[i], v = p.engines[k]
      if (v >= 0.5) parts.push(k + " " + Math.round(v) + "%")
    }
    return parts.join(" · ")
  }

  // Fritsch-Carlson monotone cubic Hermite tangents for uniformly spaced samples:
  // passes through every data point exactly and never overshoots [0, 100%].
  function smoothTangents(ys) {
    let n = ys.length
    let m = new Array(n)
    if (n < 2) { if (n === 1) m[0] = 0; return m }
    let d = new Array(n - 1)
    for (let i = 0; i < n - 1; i++) d[i] = ys[i + 1] - ys[i]
    m[0] = d[0]
    m[n - 1] = d[n - 2]
    for (let i = 1; i < n - 1; i++) {
      if (d[i - 1] * d[i] <= 0) m[i] = 0
      else m[i] = (2 * d[i - 1] * d[i]) / (d[i - 1] + d[i])
    }
    for (let i = 0; i < n - 1; i++) {
      if (Math.abs(d[i]) < 1e-6) {
        m[i] = 0
        m[i + 1] = 0
      } else {
        let a = m[i] / d[i], b = m[i + 1] / d[i]
        let s = a * a + b * b
        if (s > 9) {
          let tau = 3 / Math.sqrt(s)
          m[i] = tau * a * d[i]
          m[i + 1] = tau * b * d[i]
        }
      }
    }
    return m
  }
  function traceHermite(ctx, xAt, ys, m) {
    let n = ys.length
    if (n < 2) return
    ctx.moveTo(xAt(0), ys[0])
    for (let i = 0; i < n - 1; i++) {
      let x0 = xAt(i), x1 = xAt(i + 1), dx3 = (x1 - x0) / 3
      ctx.bezierCurveTo(x0 + dx3, ys[i] + m[i] / 3, x1 - dx3, ys[i + 1] - m[i + 1] / 3, x1, ys[i + 1])
    }
  }
  // Exact Y on the entering last Hermite segment at fractional conveyor position t in [0, 1].
  function hermiteTailY(ys, m, t) {
    let n = ys.length
    if (n === 0) return 0
    if (n === 1) return ys[0]
    let u = Math.max(0, Math.min(1, t))
    let mt = 1 - u
    let y0 = ys[n - 2], y1 = ys[n - 1]
    let c1 = y0 + m[n - 2] / 3, c2 = y1 - m[n - 1] / 3
    return mt * mt * mt * y0 + 3 * mt * mt * u * c1 + 3 * mt * u * u * c2 + u * u * u * y1
  }

  onVisibleChanged: {
    if (!gv.visible) {
      slideAnim.stop()
      gv.slideT = 1.0
    } else {
      gv._lastAnimGpuId = gv.activeGpu ? gv.activeGpu.id : ""
      gaugeCanvas.requestPaint()
      histCanvas.requestPaint()
      gv.slideTick()
    }
  }
  onSelectedGpuIdChanged: {
    slideAnim.stop()
    gv.slideT = 1.0
    gv._lastAnimGpuId = gv.activeGpu ? gv.activeGpu.id : ""
    histCanvas.requestPaint()
    gv.slideTick()
  }
  onAnimateChanged: {
    if (!gv.animate) {
      slideAnim.stop()
      gv.slideT = 1.0
      gaugeCanvas.requestPaint()
      histCanvas.requestPaint()
      gv.slideTick()
    }
  }
  onSampleSeqChanged: {
    let gid = gv.activeGpu ? gv.activeGpu.id : ""
    if (gv.visible && gv.animate && plot.count >= 2 && gid !== "" && gid === gv._lastAnimGpuId
        && gv.activeGpu && gv.activeGpu.power_state !== "suspended") {
      gv.slideT = 0.0
      slideAnim.begin()
    } else {
      slideAnim.stop()
      gv.slideT = 1.0
    }
    gv._lastAnimGpuId = gid
    gv._lastSlidePaintMs = 0
    histCanvas.requestPaint()
    gv.slideTick()
  }
  onSlideTChanged: {
    if (!gv.visible) return
    let now = Date.now()
    // The history curves slide by translation and the tip markers are
    // bound to slideT, so a glide step needs no repaint.
    if (gv.slideT <= 0.001 || gv.slideT >= 0.999 || (now - gv._lastSlidePaintMs) >= 95) {
      gv._lastSlidePaintMs = now
    }
  }
  // Gauge and ring tweens repaint at ~10 fps: each step re-rasterizes a
  // canvas, and with a new sample every second the tween never rests.
  onAnimUtilPctChanged: {
    if (!gv.visible) return
    let now = Date.now()
    if (Math.abs(gv.animUtilPct - gv.utilPct) < 0.05 || (now - gv._lastGaugePaintMs) >= 100) {
      gv._lastGaugePaintMs = now
      gaugeCanvas.requestPaint()
    }
  }
  onActiveGpuChanged: { gaugeCanvas.requestPaint(); histCanvas.requestPaint() }
  onActiveHistChanged: { if (!slideAnim.running) { histCanvas.requestPaint(); gv.slideTick() } }
  onTextColorChanged: { gaugeCanvas.requestPaint(); histGrid.requestPaint(); histCanvas.requestPaint(); gv.slideTick() }
  onAccentColorChanged: { gaugeCanvas.requestPaint(); histCanvas.requestPaint(); gv.slideTick() }
  onBgColorChanged: { gaugeCanvas.requestPaint(); histCanvas.requestPaint(); gv.slideTick() }
  onShowUtilChanged: histCanvas.requestPaint()
  onShowMemChanged: histCanvas.requestPaint()
  onShowPowerChanged: histCanvas.requestPaint()
  onShowTempChanged: histCanvas.requestPaint()

  // --- building blocks -----------------------------------------------------

  // Mini history sparkline: smoothly scrolling Hermite curve + latest-sample dot.
  component Spark: Canvas {
    id: sp
    property var series: []
    property real lo: 0
    property real hi: 100        // hi <= lo: auto-scale to the window peak
    property color tintColor: gv.accentColor
    Connections {
      target: gv
      // Tiny sparklines skip the glide: repainting several canvases per
      // glide step cost far more than the sub-pixel motion was worth.
      function onSlideTick() {}
    }
    onSeriesChanged: requestPaint()
    onTintColorChanged: requestPaint()
    onLoChanged: requestPaint()
    onHiChanged: requestPaint()
    onWidthChanged: requestPaint()
    onHeightChanged: requestPaint()
    onPaint: {
      let ctx = getContext("2d")
      ctx.reset()
      let w = width, h = height
      let raw = sp.series || []
      let slots = 30
      let arr = raw.length > slots + 1 ? raw.slice(raw.length - (slots + 1)) : raw
      let n = arr.length
      if (w < 30 || h < 6 || n < 2) return
      let lo = sp.lo
      let hi = sp.hi > lo ? sp.hi : Math.max(lo + 1, gv.peakOf(arr) * 1.15)
      let c = sp.tintColor
      let xr = w - 3
      let xstep = (xr - 1) / (slots - 1)
      let shift = 0
      let xAt = function(i) { return xr - (n - 1 - i) * xstep + shift }
      let ys = new Array(n)
      for (let i = 0; i < n; i++) {
        let f = Math.max(0, Math.min(1, (arr[i] - lo) / (hi - lo)))
        ys[i] = h - 2 - f * (h - 5)
      }
      let m = gv.smoothTangents(ys)
      let grad = ctx.createLinearGradient(0, 0, 0, h)
      grad.addColorStop(0.0, gv.tint(c, 0.30))
      grad.addColorStop(1.0, gv.tint(c, 0.0))
      ctx.save()
      ctx.beginPath()
      ctx.rect(0, 0, xr + 0.5, h)
      ctx.clip()
      ctx.beginPath()
      gv.traceHermite(ctx, xAt, ys, m)
      ctx.lineTo(xAt(n - 1), h)
      ctx.lineTo(xAt(0), h)
      ctx.closePath()
      ctx.fillStyle = grad
      ctx.fill()
      ctx.strokeStyle = gv.tint(c, 0.95)
      ctx.lineWidth = 1.25
      ctx.lineJoin = "round"
      ctx.beginPath()
      gv.traceHermite(ctx, xAt, ys, m)
      ctx.stroke()
      ctx.restore()
      let tipY = gv.hermiteTailY(ys, m, 1.0)
      ctx.fillStyle = c
      ctx.beginPath()
      ctx.arc(xr, tipY, 1.9, 0, Math.PI * 2, false)
      ctx.fill()
    }
    Component.onCompleted: requestPaint()
  }

  // KPI card: tinted glyph + label, bold value with unit, history sparkline,
  // and a proportional gauge along the bottom.
  component KpiCard: Rectangle {
    id: kc
    property string glyph: ""
    property string label: ""
    property string value: "—"
    property string unit: ""
    property string sub: ""
    property color tintColor: gv.accentColor
    property real frac: 0
    property var series: []
    property real seriesLo: 0
    property real seriesHi: 100
    Layout.fillWidth: true
    implicitHeight: 64
    radius: gv.cornerRadius - 2
    color: gv.dim(0.04)
    border.width: 1
    border.color: gv.dim(0.09)

    ColumnLayout {
      anchors.fill: parent
      anchors.margins: 8
      spacing: 3

      RowLayout {
        Layout.fillWidth: true
        spacing: 5
        Rectangle {
          implicitWidth: 16
          implicitHeight: 16
          radius: 4
          color: gv.tint(kc.tintColor, 0.15)
          Text {
            id: kcIcon
            textFormat: Text.PlainText
            x: typo.glyphX(parent.width, kcIcon)
            y: typo.glyphY(parent.height, kcIcon)
            text: kc.glyph
            color: kc.tintColor
            font.family: gv.iconFamily
            font.pixelSize: 11
          }
        }
        Text {
          textFormat: Text.PlainText
          Layout.fillWidth: true
          text: kc.label
          color: gv.dim(0.62)
          font.family: gv.fontFamily
          font.pixelSize: gv.cap1
          elide: Text.ElideRight
        }
        Text {
          textFormat: Text.PlainText
          visible: kc.sub !== "" && kc.width >= 128
          text: kc.sub
          color: gv.dim(0.46)
          font.family: gv.monoFamily
          font.pixelSize: gv.cap2
        }
      }

      RowLayout {
        Layout.fillWidth: true
        spacing: 8
        Row {
          spacing: 3
          Text {
            id: kcValue
            textFormat: Text.PlainText
            text: kc.value
            color: gv.textColor
            font.family: gv.monoFamily
            font.pixelSize: gv.bodySize + 3
            font.bold: true
          }
          Text {
            textFormat: Text.PlainText
            anchors.baseline: kcValue.baseline
            text: kc.unit
            color: gv.dim(0.58)
            font.family: gv.monoFamily
            font.pixelSize: gv.cap1
          }
        }
        Spark {
          // All-or-none per row of cards: narrow cards drop the sparkline.
          opacity: kc.width >= 132 ? 1 : 0
          Layout.fillWidth: true
          Layout.preferredHeight: 20
          series: kc.series
          lo: kc.seriesLo
          hi: kc.seriesHi
          tintColor: kc.tintColor
        }
      }

      Rectangle {
        Layout.fillWidth: true
        implicitHeight: 3
        radius: 1.5
        color: gv.dim(0.10)
        Rectangle {
          width: kc.frac > 0 ? Math.max(3, parent.width * Math.min(1, kc.frac)) : 0
          height: parent.height
          radius: 1.5
          color: kc.tintColor
          Behavior on width {
            enabled: gv.visible && gv.animate
            NumberAnimation { duration: 600; easing.type: Easing.OutCubic }
          }
        }
      }
    }
  }

  // Small rounded tag ("nvidia", "UMA", "P0").
  component Tag: Rectangle {
    id: tg
    property string label: ""
    property color tintColor: gv.accentColor
    property bool outlined: true
    property int padX: Math.max(6, Math.round(height * 0.40))
    implicitHeight: Math.max(18, Math.round(gv.cap2 * 1.9))
    implicitWidth: Math.ceil(tgTxt.implicitWidth) + 2 * padX
    baselineOffset: tgTxt.y + tgTxt.baselineOffset
    radius: height / 2
    color: gv.tint(tg.tintColor, 0.13)
    border.width: tg.outlined ? 1 : 0
    border.color: gv.tint(tg.tintColor, 0.42)
    Text {
      id: tgTxt
      textFormat: Text.PlainText
      x: tg.padX
      width: Math.max(0, tg.width - 2 * tg.padX)
      y: typo.capY(tg.height, tgTxt)
      horizontalAlignment: Text.AlignHCenter
      elide: Text.ElideRight
      text: tg.label
      color: tg.tintColor
      font.family: gv.monoFamily
      font.pixelSize: gv.cap2
      font.bold: true
    }
  }

  // Toggleable graph legend pill: series dot, name, live value.
  component LegendPill: Rectangle {
    id: lp
    property string label: ""
    property string value: ""
    property color tintColor: gv.accentColor
    property bool on: true
    property bool dashed: false
    signal toggled()
    readonly property int padX: 7
    implicitHeight: Math.max(20, Math.round(gv.cap1 * 2.0))
    implicitWidth: Math.ceil(lpRow.implicitWidth) + 2 * padX
    baselineOffset: lpLbl.y + lpLbl.baselineOffset
    radius: height / 2
    color: lp.on ? gv.tint(lp.tintColor, lpMa.containsMouse ? 0.20 : 0.12)
                 : (lpMa.containsMouse ? gv.dim(0.07) : "transparent")
    border.width: 1
    border.color: lp.on ? gv.tint(lp.tintColor, 0.38) : gv.dim(0.14)
    Item {
      id: lpRow
      x: lp.padX
      y: 0
      width: Math.max(0, lp.width - 2 * lp.padX)
      height: lp.height
      implicitWidth: lpDot.width + 5 + Math.ceil(lpLbl.implicitWidth) + (lp.value !== "" ? 5 + Math.ceil(lpVal.implicitWidth) : 0)
      Rectangle {
        id: lpDot
        x: 0
        y: typo.snap(typo.capMidY(lpLbl) - height / 2)
        width: lp.dashed ? 9 : 7
        height: lp.dashed ? 2 : 7
        radius: lp.dashed ? 1 : 3.5
        color: lp.on ? lp.tintColor : "transparent"
        border.width: lp.on ? 0 : 1
        border.color: gv.dim(0.40)
      }
      Text {
        id: lpLbl
        textFormat: Text.PlainText
        x: lpDot.width + 5
        y: typo.capY(lp.height, lpLbl)
        text: lp.label
        color: lp.on ? gv.dim(0.88) : gv.dim(0.50)
        font.family: gv.fontFamily
        font.pixelSize: gv.cap1
      }
      Text {
        id: lpVal
        textFormat: Text.PlainText
        visible: lp.value !== ""
        x: lpLbl.x + Math.ceil(lpLbl.implicitWidth) + 5
        y: typo.capY(lp.height, lpVal)
        text: lp.value
        color: lp.on ? lp.tintColor : gv.dim(0.42)
        font.family: gv.monoFamily
        font.pixelSize: gv.cap1
        font.bold: lp.on
      }
    }
    MouseArea {
      id: lpMa
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: lp.toggled()
    }
  }

  // Process table column title; label stays pinned to the column's right edge
  // (or centre) while the sort arrow hangs cleanly outside without shifting text.
  component HeadCell: Item {
    id: hc
    property string label: ""
    property string sortKey: ""
    property int cellWidth: 56
    property bool center: false
    readonly property bool on: hc.sortKey !== "" && gv.procSort === hc.sortKey
    Layout.preferredWidth: cellWidth
    Layout.minimumWidth: cellWidth
    implicitHeight: hcLbl.implicitHeight
    Text {
      id: hcLbl
      textFormat: Text.PlainText
      anchors.right: hc.center ? undefined : parent.right
      anchors.horizontalCenter: hc.center ? parent.horizontalCenter : undefined
      text: hc.label
      color: hc.on ? gv.accentColor : gv.dim(hcMa.containsMouse ? 0.85 : 0.58)
      font.family: gv.fontFamily
      font.pixelSize: gv.cap1
      font.bold: true
    }
    Text {
      visible: hc.on
      textFormat: Text.PlainText
      anchors.right: hcLbl.left
      anchors.rightMargin: 2
      anchors.baseline: hcLbl.baseline
      text: "▾"
      color: gv.accentColor
      font.family: gv.fontFamily
      font.pixelSize: gv.cap1
      font.bold: true
    }
    MouseArea {
      id: hcMa
      anchors.fill: parent
      enabled: hc.sortKey !== ""
      hoverEnabled: true
      cursorShape: hc.sortKey !== "" ? Qt.PointingHandCursor : Qt.ArrowCursor
      onClicked: gv.procSort = hc.sortKey
    }
  }

  // --- empty / loading state -----------------------------------------------
  Column {
    visible: !gv.activeGpu
    anchors.centerIn: parent
    spacing: 10
    Rectangle {
      anchors.horizontalCenter: parent.horizontalCenter
      width: 52
      height: 52
      radius: 14
      color: gv.dim(0.05)
      border.width: 1
      border.color: gv.dim(0.10)
      Text {
        textFormat: Text.PlainText
        anchors.centerIn: parent
        text: gv.glyphGpu
        color: gv.dim(0.50)
        font.family: gv.iconFamily
        font.pixelSize: 24
      }
    }
    Text {
      textFormat: Text.PlainText
      anchors.horizontalCenter: parent.horizontalCenter
      text: gv.loading ? gv.trFn("gpuLoading") : gv.trFn("gpuNone")
      color: gv.dim(0.65)
      font.family: gv.fontFamily
      font.pixelSize: gv.bodySize
    }
  }

  ColumnLayout {
    visible: !!gv.activeGpu
    anchors.fill: parent
    spacing: 8

    // 1. Multi-GPU switcher cards (only when >1 GPU detected, e.g. dual NVIDIA).
    //    Integer model: delegates persist across polls and update in place.
    RowLayout {
      visible: gv.multi
      Layout.fillWidth: true
      Layout.fillHeight: false
      spacing: 8
      uniformCellSizes: true

      Repeater {
        model: gv.gpus ? gv.gpus.length : 0
        delegate: Rectangle {
          id: gcard
          required property int index
          readonly property var g: gv.gpus[index] || ({})
          readonly property bool isSuspended: g.power_state === "suspended"
          readonly property bool isSel: !!gv.activeGpu && gv.activeGpu.id === g.id
          opacity: isSuspended ? 0.62 : 1.0
          readonly property real uPct: gv.clampPct(g.util_pct)
          property real animUPct: uPct
          Behavior on animUPct {
            enabled: gv.visible && gv.animate
            NumberAnimation { duration: 600; easing.type: Easing.OutCubic }
          }
          property double _lastRingMs: 0
          onAnimUPctChanged: {
            if (!gv.visible) return
            let now = Date.now()
            if (Math.abs(animUPct - uPct) < 0.05 || (now - _lastRingMs) >= 100) {
              _lastRingMs = now
              ring.requestPaint()
            }
          }
          readonly property real vPct: g.mem_total_mb > 0 ? gv.clampPct((g.mem_used_mb / g.mem_total_mb) * 100) : 0
          onIsSelChanged: ring.requestPaint()
          Layout.fillWidth: true
          implicitHeight: 58
          radius: gv.cornerRadius - 1
          color: isSel ? gv.tint(gv.accentColor, 0.10)
                       : (selMa.containsMouse ? gv.dim(0.07) : gv.dim(0.035))
          border.width: 1
          border.color: isSel ? gv.tint(gv.accentColor, 0.80)
                              : gv.dim(selMa.containsMouse ? 0.22 : 0.12)

          RowLayout {
            anchors.fill: parent
            anchors.leftMargin: 10
            anchors.rightMargin: 10
            spacing: 10

            // Mini radial load ring.
            Item {
              implicitWidth: 38
              implicitHeight: 38
              Canvas {
                id: ring
                anchors.fill: parent
                onPaint: {
                  let ctx = getContext("2d")
                  ctx.reset()
                  let cx = width / 2, cy = height / 2, r = width / 2 - 3
                  let col = gv.usageColorFn(gcard.animUPct)
                  ctx.lineWidth = 3.5
                  ctx.lineCap = "round"
                  ctx.strokeStyle = gv.dim(0.12)
                  ctx.beginPath()
                  ctx.arc(cx, cy, r, 0, Math.PI * 2, false)
                  ctx.stroke()
                  if (gcard.animUPct > 0.5) {
                    ctx.strokeStyle = col
                    ctx.beginPath()
                    ctx.arc(cx, cy, r, -Math.PI / 2, -Math.PI / 2 + Math.PI * 2 * gcard.animUPct / 100, false)
                    ctx.stroke()
                  }
                }
                Component.onCompleted: requestPaint()
              }
              Text {
                id: ringPctTxt
                textFormat: Text.PlainText
                width: parent.width
                y: typo.capY(parent.height, ringPctTxt)
                horizontalAlignment: Text.AlignHCenter
                text: Math.round(gcard.animUPct)
                color: gv.usageColorFn(gcard.animUPct)
                font.family: gv.monoFamily
                font.pixelSize: gv.cap1
                font.bold: true
              }
            }

            ColumnLayout {
              Layout.fillWidth: true
              spacing: 4
              RowLayout {
                Layout.fillWidth: true
                spacing: 6
                Text {
                  textFormat: Text.PlainText
                  Layout.fillWidth: true
                  Layout.alignment: Qt.AlignBaseline
                  text: gv.shortGpuName(gcard.g.name)
                  color: gcard.isSel ? gv.textColor : gv.dim(0.86)
                  font.family: gv.fontFamily
                  font.pixelSize: gv.captionSize
                  font.bold: true
                  elide: Text.ElideRight
                }
                Rectangle {
                  Layout.alignment: Qt.AlignBaseline
                  readonly property int padX: 6
                  implicitHeight: Math.max(16, Math.round(gv.cap2 * 1.85))
                  implicitWidth: Math.ceil(idxTxt.implicitWidth) + 2 * padX
                  baselineOffset: idxTxt.y + idxTxt.baselineOffset
                  radius: height / 2
                  color: gcard.isSel ? gv.accentColor : gv.dim(0.12)
                  Text {
                    id: idxTxt
                    textFormat: Text.PlainText
                    x: parent.padX
                    width: Math.max(0, parent.width - 2 * parent.padX)
                    y: typo.capY(parent.height, idxTxt)
                    horizontalAlignment: Text.AlignHCenter
                    text: "GPU " + (gcard.g.index !== undefined ? gcard.g.index : gcard.index)
                    color: gcard.isSel ? gv.bgColor : gv.dim(0.80)
                    font.family: gv.monoFamily
                    font.pixelSize: gv.cap2
                    font.bold: true
                  }
                }
              }
              RowLayout {
                Layout.fillWidth: true
                spacing: 8
                // Memory fill at a glance.
                Rectangle {
                  visible: gcard.width >= 250
                  Layout.preferredWidth: 56
                  implicitHeight: 4
                  radius: 2
                  color: gv.dim(0.11)
                  Rectangle {
                    width: gcard.vPct > 0 ? Math.max(3, parent.width * gcard.vPct / 100) : 0
                    height: parent.height
                    radius: 2
                    color: gv.usageColorFn(gcard.vPct)
                    Behavior on width {
                      enabled: gv.visible && gv.animate
                      NumberAnimation { duration: 600; easing.type: Easing.OutCubic }
                    }
                  }
                }
                Text {
                  textFormat: Text.PlainText
                  Layout.fillWidth: true
                  text: gcard.isSuspended
                        ? "D3cold  ·  " + gv.trFn("gpuSuspended")
                        : gv.fmtMemFn(gcard.g.mem_used_mb || 0)
                          + (gv.has(gcard.g.power_w) ? "  ·  " + Math.round(gcard.g.power_w) + " W" : "")
                          + (gv.has(gcard.g.temp_c) ? "  ·  " + Math.round(gcard.g.temp_c) + "°C" : "")
                  color: gv.dim(0.62)
                  font.family: gv.monoFamily
                  font.pixelSize: gv.cap2
                  elide: Text.ElideRight
                }
              }
            }
          }
          MouseArea {
            id: selMa
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: gv.selectedGpuId = gcard.g.id
          }
        }
      }
    }

    // 2. Hero telemetry: radial load gauge | identity + memory | KPI cards.
    //    On narrow cards the KPI row drops below the gauge at full width.
    Rectangle {
      id: hero
      Layout.fillWidth: true
      Layout.fillHeight: false
      implicitHeight: heroGrid.implicitHeight + 24
      radius: gv.cornerRadius
      color: gv.dim(0.035)
      border.width: 1
      border.color: gv.dim(0.11)

      GridLayout {
        id: heroGrid
        anchors.fill: parent
        anchors.margins: 12
        columns: 2
        columnSpacing: 16
        rowSpacing: 10

        // Radial gauge with graduated ticks; P-state + clock tucked below.
        ColumnLayout {
          Layout.row: 0
          Layout.column: 0
          Layout.rowSpan: gv.wide ? 2 : 1
          Layout.alignment: Qt.AlignVCenter
          spacing: 2

          Item {
            id: gauge
            readonly property int size: (gv.wide ? 128 : 108) - (gv.showKpis ? 0 : 20)
            Layout.alignment: Qt.AlignHCenter
            implicitWidth: size
            implicitHeight: Math.round(size * 0.875)

            Canvas {
              id: gaugeCanvas
              anchors.fill: parent
              onWidthChanged: requestPaint()
              onPaint: {
                let ctx = getContext("2d")
                ctx.reset()
                let pct = gv.animUtilPct
                let R = width / 2 - 1
                let cx = width / 2, cy = R + 1
                let r = R - 12
                let a0 = Math.PI * 0.75
                let sweep = Math.PI * 1.5
                let fg = gv.textColor, bg = gv.bgColor
                let col = gv.usageColorFn(pct)

                // Graduated scale: 40 divisions, a major tick every 25%, the
                // 75-90% and 90-100% zones tinted like a redline.
                let steps = 40
                for (let i = 0; i <= steps; i++) {
                  let tp = i * 100 / steps
                  let a = a0 + sweep * i / steps
                  let major = (i % 10 === 0)
                  let lit = pct > 0.5 && tp <= pct + 0.01
                  if (lit) ctx.strokeStyle = gv.tint(col, 0.95)
                  else if (tp >= 90) ctx.strokeStyle = gv.tint(gv.urgentColor, 0.55)
                  else if (tp >= 75) ctx.strokeStyle = gv.tint(gv.warningColor, 0.50)
                  else ctx.strokeStyle = gv.tint(fg, major ? 0.36 : 0.18)
                  ctx.lineWidth = major ? 1.6 : 1
                  let r1 = r + 7.5, r2 = r + (major ? 12 : 10.5)
                  ctx.beginPath()
                  ctx.moveTo(cx + Math.cos(a) * r1, cy + Math.sin(a) * r1)
                  ctx.lineTo(cx + Math.cos(a) * r2, cy + Math.sin(a) * r2)
                  ctx.stroke()
                }

                // Track.
                ctx.lineCap = "round"
                ctx.lineWidth = 8
                ctx.strokeStyle = gv.tint(fg, 0.09)
                ctx.beginPath()
                ctx.arc(cx, cy, r, a0, a0 + sweep, false)
                ctx.stroke()

                if (pct > 0.5) {
                  let a1 = a0 + sweep * pct / 100
                  // Soft halo behind the value arc.
                  ctx.lineWidth = 14
                  ctx.strokeStyle = gv.tint(col, 0.13)
                  ctx.beginPath()
                  ctx.arc(cx, cy, r, a0, a1, false)
                  ctx.stroke()

                  // Multi-stop arc: opaque blends from the card background up
                  // to the full usage color at the tip (no alpha seams).
                  let startCol = gv.mix(bg, col, 0.40)
                  ctx.lineCap = "butt"
                  ctx.lineWidth = 8
                  let segs = Math.max(2, Math.ceil(pct / 2.5))
                  for (let s = 0; s < segs; s++) {
                    let t0 = s / segs, t1 = (s + 1) / segs
                    ctx.strokeStyle = gv.mix(bg, col, 0.40 + 0.60 * t1)
                    ctx.beginPath()
                    ctx.arc(cx, cy, r, a0 + (a1 - a0) * t0 - (s > 0 ? 0.012 : 0), a0 + (a1 - a0) * t1, false)
                    ctx.stroke()
                  }
                  ctx.fillStyle = startCol
                  ctx.beginPath()
                  ctx.arc(cx + Math.cos(a0) * r, cy + Math.sin(a0) * r, 4, 0, Math.PI * 2, false)
                  ctx.fill()

                  // Tip marker.
                  let tx = cx + Math.cos(a1) * r, ty = cy + Math.sin(a1) * r
                  ctx.fillStyle = col
                  ctx.beginPath()
                  ctx.arc(tx, ty, 6, 0, Math.PI * 2, false)
                  ctx.fill()
                  ctx.fillStyle = bg
                  ctx.beginPath()
                  ctx.arc(tx, ty, 2.6, 0, Math.PI * 2, false)
                  ctx.fill()
                }
              }
              Component.onCompleted: requestPaint()
            }

            Column {
              anchors.horizontalCenter: parent.horizontalCenter
              y: Math.round(gauge.width / 2 - height / 2 + 1)
              spacing: -1
              Row {
                anchors.horizontalCenter: parent.horizontalCenter
                spacing: 1
                Text {
                  id: gaugeValue
                  textFormat: Text.PlainText
                  text: Math.round(gv.animUtilPct)
                  color: gv.usageColorFn(gv.animUtilPct)
                  font.family: gv.monoFamily
                  font.pixelSize: gauge.size >= 120 ? 30 : (gauge.size >= 100 ? 25 : 21)
                  font.bold: true
                }
                Text {
                  textFormat: Text.PlainText
                  anchors.baseline: gaugeValue.baseline
                  text: "%"
                  color: gv.dim(0.55)
                  font.family: gv.monoFamily
                  font.pixelSize: gv.bodySize
                  font.bold: true
                }
              }
              Text {
                textFormat: Text.PlainText
                anchors.horizontalCenter: parent.horizontalCenter
                text: gv.trFn("gpuLoad").toUpperCase()
                color: gv.dim(0.50)
                font.family: gv.fontFamily
                font.pixelSize: gv.cap2
                font.letterSpacing: 1.2
              }
            }
          }

          RowLayout {
            Layout.alignment: Qt.AlignHCenter
            Layout.topMargin: -2
            visible: !!gv.activeGpu
                     && (gv.showKpis || gv.activeGpu.power_state === "suspended")
                     && (gv.has(gv.activeGpu.clock_mhz) || !!gv.activeGpu.pstate)
            spacing: 6
            Tag {
              Layout.alignment: Qt.AlignBaseline
              visible: !!gv.activeGpu && !!gv.activeGpu.pstate
              label: (gv.activeGpu && gv.activeGpu.pstate) ? String(gv.activeGpu.pstate) : ""
              tintColor: gv.accentColor
            }
            Text {
              textFormat: Text.PlainText
              Layout.alignment: Qt.AlignBaseline
              visible: !!gv.activeGpu && gv.has(gv.activeGpu.clock_mhz)
              text: (gv.activeGpu && gv.has(gv.activeGpu.clock_mhz)) ? gv.groupNum(gv.activeGpu.clock_mhz) + " MHz" : ""
              color: gv.dim(0.70)
              font.family: gv.monoFamily
              font.pixelSize: gv.cap1
            }
          }
        }

        // Identity + memory.
        ColumnLayout {
          Layout.row: 0
          Layout.column: 1
          Layout.fillWidth: true
          Layout.alignment: Qt.AlignVCenter
          spacing: 8

          RowLayout {
            Layout.fillWidth: true
            spacing: 6
            Text {
              textFormat: Text.PlainText
              Layout.fillWidth: true
              Layout.alignment: Qt.AlignBaseline
              text: gv.activeGpu ? (gv.activeGpu.name || "GPU") : ""
              color: gv.textColor
              font.family: gv.fontFamily
              font.pixelSize: gv.bodySize + 1
              font.bold: true
              elide: Text.ElideRight
            }
            Tag {
              Layout.alignment: Qt.AlignBaseline
              visible: !!gv.activeGpu && !!gv.activeGpu.unified
              label: "UMA"
              tintColor: gv.textColor
            }
            Tag {
              Layout.alignment: Qt.AlignBaseline
              visible: !!gv.activeGpu && !!gv.activeGpu.driver
              label: gv.activeGpu ? String(gv.activeGpu.driver || "") : ""
              tintColor: gv.accentColor
            }
          }

          ColumnLayout {
            Layout.fillWidth: true
            spacing: 5
            RowLayout {
              Layout.fillWidth: true
              spacing: 6
              Text {
                id: memLabel
                textFormat: Text.PlainText
                Layout.alignment: Qt.AlignBaseline
                text: gv.activeGpu && gv.activeGpu.unified ? gv.trFn("gpuUnifiedMem") : gv.trFn("gpuVram")
                color: gv.dim(0.62)
                font.family: gv.fontFamily
                font.pixelSize: gv.captionSize
                font.bold: true
              }
              Text {
                textFormat: Text.PlainText
                Layout.alignment: Qt.AlignBaseline
                text: !gv.activeGpu
                      ? ""
                      : (gv.activeGpu.power_state === "suspended"
                          ? gv.trFn("gpuSuspended")
                          : gv.fmtMemFn(gv.activeGpu.mem_used_mb || 0))
                color: gv.textColor
                font.family: gv.monoFamily
                font.pixelSize: gv.bodySize
                font.bold: true
              }
              Text {
                textFormat: Text.PlainText
                Layout.alignment: Qt.AlignBaseline
                visible: !!gv.activeGpu && gv.activeGpu.mem_total_mb > 0
                text: gv.activeGpu ? "/ " + gv.fmtMemFn(gv.activeGpu.mem_total_mb || 0) : ""
                color: gv.dim(0.58)
                font.family: gv.monoFamily
                font.pixelSize: gv.captionSize
              }
              Item { Layout.fillWidth: true; implicitHeight: 1 }
              Text {
                textFormat: Text.PlainText
                Layout.alignment: Qt.AlignBaseline
                visible: gv.wide && !!gv.activeGpu && gv.activeGpu.mem_total_mb > 0
                text: gv.activeGpu
                      ? gv.fmtMemFn(Math.max(0, (gv.activeGpu.mem_total_mb || 0) - (gv.activeGpu.mem_used_mb || 0)))
                        + " " + gv.trFn("gpuFree")
                      : ""
                color: gv.dim(0.52)
                font.family: gv.monoFamily
                font.pixelSize: gv.cap1
              }
              Tag {
                Layout.alignment: Qt.AlignBaseline
                visible: !!gv.activeGpu && gv.has(gv.activeGpu.mem_util_pct)
                label: (gv.activeGpu && gv.has(gv.activeGpu.mem_util_pct))
                       ? gv.trFn("gpuMemCtrl") + " " + Math.round(gv.activeGpu.mem_util_pct) + "%" : ""
                tintColor: gv.textColor
                outlined: false
              }
              Text {
                textFormat: Text.PlainText
                Layout.alignment: Qt.AlignBaseline
                visible: !!gv.activeGpu && gv.activeGpu.mem_total_mb > 0
                text: Math.round(gv.memPct) + "%"
                color: gv.usageColorFn(gv.memPct)
                font.family: gv.monoFamily
                font.pixelSize: gv.bodySize
                font.bold: true
              }
            }

            // Thick segmented memory bar: gradient fill, top sheen, 10% cells.
            Rectangle {
              id: memBar
              readonly property color fillColor: gv.usageColorFn(gv.memPct)
              Layout.fillWidth: true
              implicitHeight: 12
              radius: 6
              color: gv.dim(0.10)
              Rectangle {
                id: memFill
                width: gv.memPct > 0 ? Math.max(12, parent.width * gv.memPct / 100) : 0
                height: parent.height
                radius: 6
                Behavior on width {
                  enabled: gv.visible && gv.animate
                  NumberAnimation { duration: 650; easing.type: Easing.OutCubic }
                }
                gradient: Gradient {
                  orientation: Gradient.Horizontal
                  GradientStop { position: 0.0; color: gv.mix(gv.bgColor, memBar.fillColor, 0.55) }
                  GradientStop { position: 1.0; color: memBar.fillColor }
                }
                Rectangle {
                  x: 3
                  y: 2
                  width: Math.max(0, parent.width - 6)
                  height: 3
                  radius: 1.5
                  color: gv.tint(Qt.lighter(memBar.fillColor, 1.5), 0.38)
                }
              }
              Repeater {
                model: 9
                delegate: Rectangle {
                  required property int index
                  x: Math.round(memBar.width * (index + 1) / 10)
                  width: 1
                  height: memBar.height
                  color: gv.tint(gv.bgColor, 0.55)
                }
              }
            }
          }
        }

        // KPI cards: Power | Temperature | Fan | Jobs/s | Clock (those the
        // driver reports). Static instances: values update in place.
        GridLayout {
          id: kpiGrid
          readonly property var g: gv.activeGpu
          readonly property bool hasPower: !!g && gv.has(g.power_w)
          readonly property bool hasTemp: !!g && gv.has(g.temp_c)
          readonly property bool hasFan: !!g && gv.has(g.fan_pct)
          readonly property bool hasJobs: !!g && gv.has(g.jobs_per_s)
          readonly property bool hasClock: !!g && gv.has(g.clock_mhz)
          readonly property int count: (hasPower ? 1 : 0) + (hasTemp ? 1 : 0) + (hasFan ? 1 : 0)
                                       + (hasJobs ? 1 : 0) + (hasClock ? 1 : 0)
          visible: count > 0 && gv.showKpis
          Layout.row: 1
          Layout.column: gv.wide ? 1 : 0
          Layout.columnSpan: gv.wide ? 1 : 2
          Layout.fillWidth: true
          columns: Math.max(1, (width > 0 && (width - (count - 1) * columnSpacing) / Math.max(1, count) < 84)
                               ? Math.ceil(count / 2) : count)
          columnSpacing: 8
          rowSpacing: 8
          uniformCellWidths: true

          KpiCard {
            visible: kpiGrid.hasPower
            glyph: gv.glyphPower
            label: gv.trFn("gpuPower")
            value: kpiGrid.hasPower ? kpiGrid.g.power_w.toFixed(1) : "—"
            unit: "W"
            sub: gv.powerLimited ? "/ " + Math.round(kpiGrid.g.power_limit_w) + " W" : ""
            tintColor: gv.powerLimited ? gv.usageColorFn(gv.powerPct) : gv.accentColor
            frac: gv.powerPct / 100
            series: gv.activeHist.power || []
            seriesHi: gv.powerCap
          }
          KpiCard {
            visible: kpiGrid.hasTemp
            readonly property real peak: gv.peakOf(gv.activeHist.temp)
            glyph: gv.glyphTemp
            label: gv.trFn("gpuTemp")
            value: kpiGrid.hasTemp ? kpiGrid.g.temp_c.toFixed(1) : "—"
            unit: "°C"
            sub: peak > 0 ? "↑ " + Math.round(peak) + "°" : ""
            tintColor: kpiGrid.hasTemp ? gv.tempColor(kpiGrid.g.temp_c) : gv.accentColor
            frac: gv.tempPct / 100
            series: gv.activeHist.temp || []
            seriesLo: 25
            seriesHi: 95
          }
          KpiCard {
            visible: kpiGrid.hasFan
            glyph: gv.glyphFan
            label: gv.trFn("gpuFan")
            value: kpiGrid.hasFan ? String(Math.round(kpiGrid.g.fan_pct)) : "—"
            unit: "%"
            tintColor: kpiGrid.hasFan ? gv.usageColorFn(kpiGrid.g.fan_pct) : gv.accentColor
            frac: kpiGrid.hasFan ? kpiGrid.g.fan_pct / 100 : 0
            series: gv.activeHist.fan || []
          }
          KpiCard {
            visible: kpiGrid.hasJobs
            readonly property real peak: Math.max(gv.peakOf(gv.activeHist.jobs), kpiGrid.hasJobs ? kpiGrid.g.jobs_per_s : 0)
            glyph: gv.glyphJobs
            label: gv.trFn("gpuJobs")
            value: kpiGrid.hasJobs ? gv.groupNum(kpiGrid.g.jobs_per_s) : "—"
            unit: "/s"
            sub: peak > 0 ? "↑ " + gv.groupNum(peak) : ""
            frac: (kpiGrid.hasJobs && peak > 0) ? kpiGrid.g.jobs_per_s / peak : 0
            series: gv.activeHist.jobs || []
            seriesHi: 0
          }
          KpiCard {
            visible: kpiGrid.hasClock
            readonly property bool hasMax: !!kpiGrid.g && kpiGrid.g.clock_max_mhz > 0
            glyph: gv.glyphClock
            label: gv.trFn("gpuClock")
            value: kpiGrid.hasClock ? gv.groupNum(kpiGrid.g.clock_mhz) : "—"
            unit: "MHz"
            sub: hasMax ? "/ " + gv.groupNum(kpiGrid.g.clock_max_mhz) : ""
            frac: (kpiGrid.hasClock && hasMax) ? kpiGrid.g.clock_mhz / kpiGrid.g.clock_max_mhz : 0
            series: gv.activeHist.clock || []
            seriesHi: hasMax ? kpiGrid.g.clock_max_mhz : 0
          }
        }
      }
    }

    // 3. Live activity graph, with the hardware engine bars beside it on wide
    //    cards (below it on narrow ones).
    GridLayout {
      visible: gv.showGraph
      Layout.fillWidth: true
      Layout.fillHeight: false
      columns: (gv.wide && gv.showEngines) ? 2 : 1
      columnSpacing: 8
      rowSpacing: 8

      Rectangle {
        id: graphPanel
        Layout.fillWidth: true
        Layout.fillHeight: true
        implicitHeight: gv.graphH
        radius: gv.cornerRadius
        color: gv.dim(0.035)
        border.width: 1
        border.color: gv.dim(0.11)

        ColumnLayout {
          anchors.fill: parent
          anchors.margins: 10
          spacing: 6

          RowLayout {
            Layout.fillWidth: true
            spacing: 6
            Text {
              textFormat: Text.PlainText
              visible: graphPanel.width >= 500
              Layout.rightMargin: 4
              text: gv.trFn("gpuHistory")
              color: gv.dim(0.72)
              font.family: gv.fontFamily
              font.pixelSize: gv.captionSize
              font.bold: true
            }
            LegendPill {
              label: "GPU"
              value: Math.round(gv.utilPct) + "%"
              tintColor: gv.accentColor
              on: gv.showUtil
              onToggled: gv.showUtil = !gv.showUtil
            }
            LegendPill {
              label: (gv.activeGpu && gv.activeGpu.unified) ? "UMA" : gv.trFn("gpuVram")
              value: Math.round(gv.memPct) + "%"
              tintColor: gv.textColor
              on: gv.showMem
              onToggled: gv.showMem = !gv.showMem
            }
            LegendPill {
              visible: !!gv.activeGpu && gv.has(gv.activeGpu.power_w)
              label: gv.trFn("gpuPower")
              value: (gv.activeGpu && gv.has(gv.activeGpu.power_w)) ? Math.round(gv.activeGpu.power_w) + " W" : ""
              tintColor: gv.warningColor
              dashed: true
              on: gv.showPower
              onToggled: gv.showPower = !gv.showPower
            }
            LegendPill {
              visible: !!gv.activeGpu && gv.has(gv.activeGpu.temp_c)
              label: gv.trFn("gpuTemp")
              value: (gv.activeGpu && gv.has(gv.activeGpu.temp_c)) ? Math.round(gv.activeGpu.temp_c) + "°" : ""
              tintColor: gv.urgentColor
              dashed: true
              on: gv.showTemp
              onToggled: gv.showTemp = !gv.showTemp
            }
            Item { Layout.fillWidth: true; implicitHeight: 1 }
            Text {
              textFormat: Text.PlainText
              visible: graphPanel.width >= 420
              text: {
                let secs = gv.historySlots * gv.sampleSeconds
                return secs >= 60 ? Math.round(secs / 60) + " min" : secs + " s"
              }
              color: gv.dim(0.45)
              font.family: gv.monoFamily
              font.pixelSize: gv.cap2
            }
          }

          // Plot: canvas on the left, live Y-axis labels in a right gutter.
          Item {
            id: plot
            Layout.fillWidth: true
            Layout.fillHeight: true
            readonly property int gutter: 34
            readonly property real y0: 7
            readonly property real y1: Math.max(y0 + 1, height - 1.5)
            readonly property real xr: Math.max(2, histGrid.width - 6)
            // Tip markers of the last paint: [{ys, m, r, color, ring}].
            property var tips: []
            readonly property real xstep: xr / Math.max(1, gv.historySlots - 1)
            readonly property int count: (gv.activeHist && gv.activeHist.util) ? gv.activeHist.util.length : 0
            property int hoverIdx: -1
            function xOf(i) { return plot.xr - (plot.count - 1 - i) * plot.xstep + (1.0 - gv.slideT) * plot.xstep }
            function yOf(v) { return plot.y1 - gv.clampPct(v) / 100 * (plot.y1 - plot.y0) }
            function powerPctOf(w) { return gv.powerCap > 0 ? (w / gv.powerCap) * 100 : 0 }
            onCountChanged: if (plot.hoverIdx >= plot.count) plot.hoverIdx = -1

            // Static layer: rules and time divisions, painted on resize only.
            Canvas {
              id: histGrid
              anchors.left: parent.left
              anchors.top: parent.top
              anchors.bottom: parent.bottom
              width: Math.max(0, parent.width - plot.gutter)
              onWidthChanged: requestPaint()
              onHeightChanged: requestPaint()
              onPaint: {
                let ctx = getContext("2d")
                ctx.reset()
                let w = width, h = height
                if (w <= 8 || h <= 12) return
                let fg = gv.textColor
                // Crisp horizontal rules: 0% baseline strongest, quarters faint.
                ctx.lineWidth = 1
                for (let q = 0; q <= 4; q++) {
                  let gy = Math.round(plot.yOf(q * 25)) + 0.5
                  ctx.strokeStyle = gv.tint(fg, q === 0 ? 0.26 : ((q === 2 || q === 4) ? 0.11 : 0.055))
                  ctx.beginPath()
                  ctx.moveTo(0, gy)
                  ctx.lineTo(w, gy)
                  ctx.stroke()
                }
                // Time divisions every 15s (at 1s poll) or 30s, counted back from "now".
                let divSec = (gv.historySlots * gv.sampleSeconds) <= 90 ? 15 : 30
                let div = Math.max(1, Math.round(divSec / Math.max(0.5, gv.sampleSeconds)))
                ctx.strokeStyle = gv.tint(fg, 0.05)
                for (let d = div; d < gv.historySlots; d += div) {
                  let gx = Math.round(plot.xr - d * plot.xstep) + 0.5
                  ctx.beginPath()
                  ctx.moveTo(gx, plot.y0)
                  ctx.lineTo(gx, plot.y1)
                  ctx.stroke()
                }
              }
              Component.onCompleted: requestPaint()
            }

            // Curves: painted once per sample into a left-padded canvas that
            // only slides by the glide offset (a GPU composite, no repaint),
            // clipped at x = xr + 0.5 like before.
            Item {
              id: histClip
              anchors.left: parent.left
              anchors.top: parent.top
              anchors.bottom: parent.bottom
              width: Math.max(0, plot.xr + 0.5)
              clip: true

              Canvas {
                id: histCanvas
                readonly property real padX: Math.ceil(plot.xstep) + 2
                x: -padX + (1.0 - gv.slideT) * plot.xstep
                width: histGrid.width + padX
                height: parent.height
                onWidthChanged: requestPaint()
                onHeightChanged: requestPaint()
                onPaint: {
                  let ctx = getContext("2d")
                  ctx.reset()
                  let h = height
                  let tips = []
                  if (histGrid.width <= 8 || h <= 12) { plot.tips = tips; return }
                  let fg = gv.textColor, ac = gv.accentColor
                  let hst = gv.activeHist || ({})
                  let n = plot.count
                  if (n < 2) { plot.tips = tips; return }

                  let ox = histCanvas.padX + plot.xr
                  let xAt = function(i) { return ox - (n - 1 - i) * plot.xstep }
                  let buildYs = function(arr, map) {
                    let ys = new Array(n)
                    for (let i = 0; i < n; i++) ys[i] = plot.yOf(map ? map(arr[i]) : arr[i])
                    return ys
                  }
                  let line = function(arr, map, style, lw, dash) {
                    if (!arr || arr.length < n) return
                    let ys = buildYs(arr, map)
                    let m = gv.smoothTangents(ys)
                    ctx.strokeStyle = style
                    ctx.lineWidth = lw
                    ctx.lineJoin = "round"
                    if (ctx.setLineDash) ctx.setLineDash(dash || [])
                    ctx.beginPath()
                    gv.traceHermite(ctx, xAt, ys, m)
                    ctx.stroke()
                    if (ctx.setLineDash) ctx.setLineDash([])
                    tips.push({ ys: ys, m: m, r: lw + 0.6, color: style, ring: false })
                  }

                  if (gv.showTemp) line(hst.temp, null, gv.tint(gv.urgentColor, 0.85), 1.25, [4, 3])
                  if (gv.showPower) line(hst.power, plot.powerPctOf, gv.tint(gv.warningColor, 0.90), 1.25, [4, 3])
                  let makeLoadGrad = function(baseCol, alpha) {
                    let a = (alpha === undefined) ? 1.0 : alpha
                    let g = ctx.createLinearGradient(0, plot.y0, 0, plot.y1)
                    g.addColorStop(0.00, gv.tint(gv.urgentColor, a))
                    g.addColorStop(0.16, gv.tint(gv.urgentColor, a))   // >= 84% (high)
                    g.addColorStop(0.24, gv.tint(gv.warningColor, a))  // 76% (mid)
                    g.addColorStop(0.38, gv.tint(gv.warningColor, a))  // 62% (mid)
                    g.addColorStop(0.46, gv.tint(baseCol, a))          // <= 54% (normal)
                    g.addColorStop(1.00, gv.tint(baseCol, a))
                    return g
                  }
                  let pointCol = function(v, baseCol, alpha) {
                    let a = (alpha === undefined) ? 1.0 : alpha
                    if (v >= 82) return gv.tint(gv.urgentColor, a)
                    if (v >= 58) return gv.tint(gv.warningColor, a)
                    return gv.tint(baseCol, a)
                  }
                  if (gv.showMem && hst.mem && hst.mem.length >= n) {
                    let ysM = buildYs(hst.mem, null)
                    let mM = gv.smoothTangents(ysM)
                    ctx.strokeStyle = makeLoadGrad(fg, 0.62)
                    ctx.lineWidth = 1.5
                    ctx.lineJoin = "round"
                    ctx.beginPath()
                    gv.traceHermite(ctx, xAt, ysM, mM)
                    ctx.stroke()
                    let lastM = hst.mem[n - 1] || 0
                    tips.push({ ys: ysM, m: mM, r: 2.1, color: pointCol(lastM, fg, lastM >= 58 ? 0.90 : 0.62), ring: false })
                  }

                  if (gv.showUtil && hst.util) {
                    let ys = buildYs(hst.util, null)
                    let m = gv.smoothTangents(ys)
                    let grad = ctx.createLinearGradient(0, plot.y0, 0, plot.y1)
                    grad.addColorStop(0.00, gv.tint(gv.urgentColor, 0.36))
                    grad.addColorStop(0.16, gv.tint(gv.urgentColor, 0.30))
                    grad.addColorStop(0.28, gv.tint(gv.warningColor, 0.28))
                    grad.addColorStop(0.44, gv.tint(ac, 0.24))
                    grad.addColorStop(1.00, gv.tint(ac, 0.02))
                    ctx.beginPath()
                    gv.traceHermite(ctx, xAt, ys, m)
                    ctx.lineTo(xAt(n - 1), plot.y1)
                    ctx.lineTo(xAt(0), plot.y1)
                    ctx.closePath()
                    ctx.fillStyle = grad
                    ctx.fill()

                    ctx.strokeStyle = makeLoadGrad(ac, 1.0)
                    ctx.lineWidth = 2
                    ctx.lineJoin = "round"
                    ctx.beginPath()
                    gv.traceHermite(ctx, xAt, ys, m)
                    ctx.stroke()

                    let lastU = hst.util[n - 1] || 0
                    let tipCol = (lastU >= 82) ? gv.urgentColor : (lastU >= 58 ? gv.warningColor : ac)
                    tips.push({ ys: ys, m: m, r: 2.9, color: tipCol, ring: true })
                  }
                  plot.tips = tips
                }
                Component.onCompleted: requestPaint()
              }
            }

            // Latest-sample markers glide along x = xr on the exact curve tips.
            Repeater {
              model: plot.tips
              delegate: Item {
                required property var modelData
                x: plot.xr
                y: gv.hermiteTailY(modelData.ys, modelData.m, gv.slideT)
                Rectangle {
                  visible: modelData.ring
                  width: 13; height: 13; radius: 6.5; x: -6.5; y: -6.5
                  color: gv.tint(modelData.color, 0.22)
                }
                Rectangle {
                  visible: modelData.ring
                  width: 8.4; height: 8.4; radius: 4.2; x: -4.2; y: -4.2
                  color: gv.bgColor
                }
                Rectangle {
                  width: modelData.r * 2; height: modelData.r * 2; radius: modelData.r
                  x: -modelData.r; y: -modelData.r
                  color: modelData.color
                }
              }
            }

            // Right-aligned Y-axis labels, centered on their rules.
            Repeater {
              model: [100, 50, 0]
              delegate: Text {
                required property int modelData
                textFormat: Text.PlainText
                x: histGrid.width
                width: plot.gutter
                y: Math.round(Math.max(0, Math.min(plot.height - height, plot.yOf(modelData) - height / 2)))
                horizontalAlignment: Text.AlignRight
                text: modelData + "%"
                color: gv.dim(modelData === 0 ? 0.50 : 0.42)
                font.family: gv.monoFamily
                font.pixelSize: gv.cap2
              }
            }

            // Hover readout: scene-graph items only (the canvas never
            // repaints for pointer movement).
            MouseArea {
              id: plotMa
              anchors.fill: histGrid
              hoverEnabled: true
              acceptedButtons: Qt.NoButton
              onPositionChanged: function(mouse) {
                let n = plot.count
                if (n < 2) { plot.hoverIdx = -1; return }
                let i = Math.round(n - 1 - (1.0 - gv.slideT) - (plot.xr - mouse.x) / plot.xstep)
                let ix = (i >= 0 && i <= n - 1) ? plot.xOf(i) : -1
                plot.hoverIdx = (i >= 0 && i <= n - 1 && ix >= 0 && ix <= plot.xr + 1) ? i : -1
              }
              onExited: plot.hoverIdx = -1
            }
            Rectangle {
              visible: plot.hoverIdx >= 0
              x: Math.round(plot.xOf(Math.max(0, plot.hoverIdx)))
              y: plot.y0
              width: 1
              height: plot.y1 - plot.y0
              color: gv.dim(0.34)
            }
            Rectangle {
              id: hoverTip
              visible: plot.hoverIdx >= 0
              readonly property real anchorX: plot.xOf(Math.max(0, plot.hoverIdx))
              x: Math.round(anchorX > histGrid.width / 2 ? anchorX - width - 8 : anchorX + 8)
              y: 0
              width: hoverTxt.implicitWidth + 14
              height: hoverTxt.implicitHeight + 6
              radius: 5
              color: gv.bgColor
              border.width: 1
              border.color: gv.borderColor
              Text {
                id: hoverTxt
                textFormat: Text.PlainText
                anchors.centerIn: parent
                text: {
                  let i = plot.hoverIdx
                  let h = gv.activeHist
                  if (i < 0 || !h || !h.util || i >= h.util.length) return ""
                  let ago = (plot.count - 1 - i) * gv.sampleSeconds
                  let parts = [ago === 0 ? "0 s" : "−" + ago + " s"]
                  parts.push("GPU " + Math.round(h.util[i]) + "%")
                  if (h.mem && h.mem.length > i)
                    parts.push(((gv.activeGpu && gv.activeGpu.unified) ? "UMA " : gv.trFn("gpuVram") + " ") + Math.round(h.mem[i]) + "%")
                  if (gv.showPower && h.power && h.power.length > i) parts.push(Math.round(h.power[i]) + " W")
                  if (gv.showTemp && h.temp && h.temp.length > i) parts.push(Math.round(h.temp[i]) + "°C")
                  return parts.join("  ·  ")
                }
                color: gv.textColor
                font.family: gv.monoFamily
                font.pixelSize: gv.cap2
              }
            }
          }
        }
      }

      // Hardware engines (Fragment / Vertex / Compute / SM / Mem / Enc / Dec /
      // Video / Copy): aligned name | bar | % rows in a balanced grid.
      Rectangle {
        id: enginesPanel
        visible: gv.showEngines
        readonly property int count: gv.hasEngines ? gv.activeGpu.engines.length : 0
        Layout.fillWidth: !gv.wide
        Layout.preferredWidth: gv.wide ? 244 : -1
        Layout.fillHeight: true
        implicitHeight: engCol.implicitHeight + 20
        radius: gv.cornerRadius
        color: gv.dim(0.035)
        border.width: 1
        border.color: gv.dim(0.11)

        ColumnLayout {
          id: engCol
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.top: parent.top
          anchors.margins: 10
          spacing: 8

          Text {
            textFormat: Text.PlainText
            text: gv.trFn("gpuEngines")
            color: gv.dim(0.72)
            font.family: gv.fontFamily
            font.pixelSize: gv.captionSize
            font.bold: true
          }

          GridLayout {
            id: engGrid
            readonly property int maxCols: gv.wide ? 1 : Math.max(1, Math.floor(engCol.width / 176))
            Layout.fillWidth: true
            columns: Math.max(1, Math.ceil(enginesPanel.count / Math.max(1, Math.ceil(enginesPanel.count / maxCols))))
            columnSpacing: 18
            rowSpacing: 6
            uniformCellWidths: true

            Repeater {
              model: enginesPanel.count
              delegate: RowLayout {
                id: engRow
                required property int index
                readonly property var e: (gv.hasEngines && gv.activeGpu.engines[index]) || ({})
                readonly property real pct: gv.clampPct(e.pct)
                Layout.fillWidth: true
                spacing: 8
                Text {
                  textFormat: Text.PlainText
                  Layout.preferredWidth: 62
                  text: engRow.e.name || ""
                  color: gv.dim(engRow.pct >= 0.5 ? 0.82 : 0.50)
                  font.family: gv.fontFamily
                  font.pixelSize: gv.cap1
                  elide: Text.ElideRight
                }
                Rectangle {
                  Layout.fillWidth: true
                  implicitHeight: 5
                  radius: 2.5
                  color: gv.dim(0.10)
                  Rectangle {
                    width: engRow.pct >= 0.5 ? Math.max(4, parent.width * engRow.pct / 100) : 0
                    height: parent.height
                    radius: 2.5
                    color: gv.usageColorFn(engRow.pct)
                    Behavior on width {
                      enabled: gv.visible && gv.animate
                      NumberAnimation { duration: 550; easing.type: Easing.OutCubic }
                    }
                  }
                }
                Text {
                  textFormat: Text.PlainText
                  Layout.preferredWidth: 34
                  horizontalAlignment: Text.AlignRight
                  text: Math.round(engRow.pct) + "%"
                  color: engRow.pct >= 0.5 ? gv.usageColorFn(engRow.pct) : gv.dim(0.42)
                  font.family: gv.monoFamily
                  font.pixelSize: gv.cap1
                  font.bold: engRow.pct >= 0.5
                }
              }
            }
          }
        }
      }
    }

    // 4. GPU process table: column headers (GPU / memory are sortable).
    RowLayout {
      Layout.fillWidth: true
      Layout.fillHeight: false
      Layout.topMargin: 2
      Layout.leftMargin: 8
      Layout.rightMargin: 8 + procList.gutter
      spacing: 8

      RowLayout {
        Layout.fillWidth: true
        Layout.minimumWidth: 40
        Layout.preferredWidth: 40
        spacing: 6
        Text {
          textFormat: Text.PlainText
          Layout.fillWidth: true
          Layout.maximumWidth: Math.ceil(implicitWidth)
          elide: Text.ElideRight
          text: gv.trFn("gpuProcesses")
          color: gv.dim(0.72)
          font.family: gv.fontFamily
          font.pixelSize: gv.captionSize
          font.bold: true
        }
        Rectangle {
          readonly property int padX: 6
          implicitHeight: Math.max(16, Math.round(gv.cap2 * 1.85))
          implicitWidth: Math.max(20, Math.ceil(cntTxt.implicitWidth) + 2 * padX)
          baselineOffset: cntTxt.y + cntTxt.baselineOffset
          radius: height / 2
          color: gv.dim(0.09)
          Text {
            id: cntTxt
            textFormat: Text.PlainText
            x: parent.padX
            width: Math.max(0, parent.width - 2 * parent.padX)
            y: typo.capY(parent.height, cntTxt)
            horizontalAlignment: Text.AlignHCenter
            text: gv.filteredProcs.length
            color: gv.dim(0.72)
            font.family: gv.monoFamily
            font.pixelSize: gv.cap2
            font.bold: true
          }
        }
        Item { Layout.fillWidth: true; implicitHeight: 1 }
      }
      HeadCell { label: gv.trFn("gpuColType"); cellWidth: gv.typeColW; center: true }
      HeadCell { label: "GPU"; sortKey: "gpu"; cellWidth: gv.gpuColW }
      HeadCell {
        label: (gv.activeGpu && gv.activeGpu.unified) ? "UMA" : gv.trFn("gpuVram")
        sortKey: "mem"
        cellWidth: gv.memColW
      }
      Item { Layout.minimumWidth: 22; implicitWidth: 22; implicitHeight: 1 }
    }

    // 5. Scrollable GPU process rows. Integer model + index lookup keeps the
    //    delegates (and the hovered Kill button) alive across 2s polls.
    ListView {
      id: procList
      readonly property bool overflow: contentHeight > height
      readonly property int gutter: overflow ? 7 : 0
      Layout.fillWidth: true
      Layout.fillHeight: true
      Layout.minimumHeight: 76
      clip: true
      spacing: 2
      boundsBehavior: Flickable.StopAtBounds
      model: gv.filteredProcs.length

      Text {
        visible: gv.filteredProcs.length === 0
        anchors.centerIn: parent
        textFormat: Text.PlainText
        text: gv.trFn("gpuNoProcs")
        color: gv.dim(0.50)
        font.family: gv.fontFamily
        font.pixelSize: gv.captionSize
      }

      // Slim scroll indicator.
      Rectangle {
        visible: procList.overflow
        z: 5
        anchors.right: parent.right
        width: 3
        radius: 1.5
        y: procList.visibleArea.yPosition * procList.height
        height: Math.max(24, procList.visibleArea.heightRatio * procList.height)
        color: gv.dim(0.28)
      }

      delegate: Rectangle {
        id: prow
        required property int index
        readonly property var p: gv.filteredProcs[index] || ({})
        readonly property string kind: p.kind || "G"
        readonly property real gpuPct: gv.clampPct(p.gpu_pct)
        readonly property real memShare: (gv.activeGpu && gv.activeGpu.mem_total_mb > 0)
                                         ? gv.clampPct(((p.mem_mb || 0) / gv.activeGpu.mem_total_mb) * 100) : 0
        readonly property string engTxt: gv.engineSummary(p)
        readonly property bool hot: rowMa.containsMouse || killMa.containsMouse
        readonly property bool selected: index === gv.selIdx
        readonly property color kindColor: kind === "C" ? gv.accentColor
                                           : (kind === "C+G" ? gv.warningColor : gv.textColor)
        width: procList.width - procList.gutter
        height: 38
        radius: gv.cornerRadius - 2
        color: selected ? gv.tint(gv.accentColor, 0.16)
                        : (hot ? gv.dim(0.065) : "transparent")
        border.width: 1
        border.color: selected ? gv.tint(gv.accentColor, 0.62)
                               : (hot ? gv.dim(0.13) : "transparent")

        MouseArea {
          id: rowMa
          anchors.fill: parent
          hoverEnabled: true
          onClicked: gv.selIdx = prow.index
        }

        RowLayout {
          anchors.fill: parent
          anchors.leftMargin: 8
          anchors.rightMargin: 8
          spacing: 8

          // Letter tile, tinted by workload type.
          Rectangle {
            Layout.minimumWidth: 24
            implicitWidth: 24
            implicitHeight: 24
            radius: 6
            color: gv.tint(prow.kindColor, prow.kind === "G" ? 0.09 : 0.16)
            Text {
              id: avatarTxt
              textFormat: Text.PlainText
              width: parent.width
              y: typo.capY(parent.height, avatarTxt)
              horizontalAlignment: Text.AlignHCenter
              text: (prow.p.name && prow.p.name.length > 0) ? prow.p.name.charAt(0).toUpperCase() : "?"
              color: prow.kind === "G" ? gv.textColor : prow.kindColor
              font.family: gv.fontFamily
              font.pixelSize: gv.captionSize
              font.bold: true
            }
          }

          ColumnLayout {
            Layout.fillWidth: true
            Layout.minimumWidth: 40
            Layout.preferredWidth: 40
            spacing: 1
            Text {
              textFormat: Text.PlainText
              Layout.fillWidth: true
              text: prow.p.name || ("pid " + (prow.p.pid || 0))
              color: gv.textColor
              font.family: gv.fontFamily
              font.pixelSize: gv.bodySize - 1
              font.bold: true
              elide: Text.ElideRight
            }
            Text {
              textFormat: Text.PlainText
              Layout.fillWidth: true
              text: {
                let parts = ["PID " + (prow.p.pid || 0)]
                if (prow.p.detail) parts.push(prow.p.detail)
                if (prow.engTxt) parts.push(prow.engTxt)
                return parts.join("  ·  ")
              }
              color: gv.dim(0.52)
              font.family: gv.fontFamily
              font.pixelSize: gv.cap1
              elide: Text.ElideRight
            }
          }

          // Type badge: C (compute) / G (graphics) / C+G.
          Item {
            Layout.preferredWidth: gv.typeColW
            Layout.minimumWidth: gv.typeColW
            implicitHeight: Math.max(16, Math.round(gv.cap2 * 1.85))
            Rectangle {
              anchors.centerIn: parent
              readonly property int padX: 6
              width: Math.ceil(kindTxt.implicitWidth) + 2 * padX
              height: parent.implicitHeight
              radius: 4
              color: gv.tint(prow.kindColor, prow.kind === "G" ? 0.09 : 0.15)
              border.width: 1
              border.color: gv.tint(prow.kindColor, prow.kind === "G" ? 0.16 : 0.40)
              Text {
                id: kindTxt
                textFormat: Text.PlainText
                x: parent.padX
                width: Math.max(0, parent.width - 2 * parent.padX)
                y: typo.capY(parent.height, kindTxt)
                horizontalAlignment: Text.AlignHCenter
                text: prow.kind
                color: prow.kind === "G" ? gv.dim(0.72) : prow.kindColor
                font.family: gv.monoFamily
                font.pixelSize: gv.cap2
                font.bold: true
              }
            }
          }

          // GPU load: bar + right-aligned %.
          RowLayout {
            Layout.preferredWidth: gv.gpuColW
            Layout.minimumWidth: gv.gpuColW
            Layout.maximumWidth: gv.gpuColW
            spacing: 6
            Rectangle {
              visible: !gv.compactCols
              Layout.fillWidth: true
              implicitHeight: 4
              radius: 2
              color: gv.dim(0.10)
              Rectangle {
                width: prow.gpuPct >= 0.5 ? Math.max(3, parent.width * prow.gpuPct / 100) : 0
                height: parent.height
                radius: 2
                color: gv.usageColorFn(prow.gpuPct)
                Behavior on width {
                  enabled: gv.visible && gv.animate
                  NumberAnimation { duration: 450; easing.type: Easing.OutCubic }
                }
              }
            }
            Text {
              textFormat: Text.PlainText
              Layout.preferredWidth: 38
              Layout.fillWidth: gv.compactCols
              horizontalAlignment: Text.AlignRight
              text: prow.gpuPct >= 0.5 ? (Math.round(prow.gpuPct) + "%") : "—"
              color: prow.gpuPct >= 0.5 ? gv.usageColorFn(prow.gpuPct) : gv.dim(0.40)
              font.family: gv.monoFamily
              font.pixelSize: gv.captionSize
              font.bold: prow.gpuPct >= 5
            }
          }

          // Memory: share-of-total bar + right-aligned size.
          RowLayout {
            Layout.preferredWidth: gv.memColW
            Layout.minimumWidth: gv.memColW
            Layout.maximumWidth: gv.memColW
            spacing: 6
            Rectangle {
              visible: !gv.compactCols
              Layout.fillWidth: true
              implicitHeight: 4
              radius: 2
              color: gv.dim(0.10)
              Rectangle {
                width: prow.memShare >= 0.5 ? Math.max(3, parent.width * prow.memShare / 100) : 0
                height: parent.height
                radius: 2
                color: prow.memShare >= 50 ? gv.warningColor : gv.dim(0.55)
                Behavior on width {
                  enabled: gv.visible && gv.animate
                  NumberAnimation { duration: 450; easing.type: Easing.OutCubic }
                }
              }
            }
            Text {
              textFormat: Text.PlainText
              Layout.preferredWidth: 60
              Layout.fillWidth: gv.compactCols
              horizontalAlignment: Text.AlignRight
              text: (prow.p.mem_mb || 0) > 0 ? gv.fmtMemFn(prow.p.mem_mb) : "—"
              color: (prow.p.mem_mb || 0) > 0
                     ? (prow.memShare >= 50 ? gv.warningColor : gv.textColor) : gv.dim(0.40)
              font.family: gv.monoFamily
              font.pixelSize: gv.captionSize
              font.bold: prow.memShare >= 20
            }
          }

          // Hover-only Kill action (same glyph and tints as the Processes tab).
          Rectangle {
            Layout.minimumWidth: 22
            implicitWidth: 22
            implicitHeight: 22
            radius: 5
            opacity: prow.hot ? 1 : 0
            color: killMa.containsMouse ? gv.tint(gv.urgentColor, 0.18) : "transparent"
            border.width: 1
            border.color: killMa.containsMouse ? gv.tint(gv.urgentColor, 0.75) : "transparent"
            Text {
              id: killGlyph
              textFormat: Text.PlainText
              x: typo.glyphX(parent.width, killGlyph)
              y: typo.glyphY(parent.height, killGlyph)
              text: gv.glyphKill
              color: killMa.containsMouse ? gv.urgentColor : gv.dim(0.60)
              font.family: gv.iconFamily
              font.pixelSize: 10
            }
            MouseArea {
              id: killMa
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: if (prow.p.pid > 0) gv.killPidRequested(prow.p.pid)
            }
          }
        }
      }
    }
  }
}
