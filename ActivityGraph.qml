// Historical CPU/RAM graph fed by `task-manager history` (the watchdog's
// ring buffer): RAM as a muted line, CPU in the accent over a soft gradient
// area, plus an optional per-core mini-graph with its own 0-100% scale below
// the main one. Same visual language as the GPU activity graph in GpuView.qml:
// crisp pixel-aligned rules, a stronger 0% baseline, smooth curves, and a dot
// on the latest sample.
//
// Standalone (QtQuick only, colors passed in) so other plugins, such as the
// Omarchy Control Panel, can load it straight from this plugin's folder.
// Smooth conveyor-belt scrolling runs ONLY while visible (zero idle cost).
pragma ComponentBehavior: Bound
import QtQuick 6.11

Column {
  id: graph
  // {cpu: [..], mem: [..], cores: [[..], ..]} — percentages, oldest first.
  property var hist: ({})
  property bool showCores: false
  property color textColor: "#c0caf5"
  property color accentColor: "#9ece6a"
  // Card background: draws the ring around the latest-sample dot. Leave it
  // transparent to skip the ring.
  property color bgColor: "transparent"
  property int graphHeight: 96
  property int coresHeight: 52
  // Right gutter with 100% / 50% / 0% labels (opt-in: embedders that predate
  // it keep the full-width plot).
  property bool showAxis: false
  property string fontFamily: ""
  property int labelSize: 9
  // Poll interval behind hist updates (used for smooth conveyor-belt glide).
  property int sampleMs: 2000
  property int historySlots: 60
  property bool animate: true
  readonly property int gutter: graph.showAxis ? 34 : 0

  // Smooth glide state (strictly gated on graph.visible -> zero idle CPU).
  property real slideT: 1.0
  property int _shiftSteps: 1
  property var _prevHist: null
  property var _renderHist: ({})
  property double _lastPaintMs: 0

  NumberAnimation {
    id: slideAnim
    target: graph
    property: "slideT"
    from: 0.0
    to: 1.0
    duration: Math.max(250, graph.sampleMs)
    easing.type: Easing.Linear
  }

  spacing: 4
  onVisibleChanged: {
    if (!graph.visible) {
      slideAnim.stop()
      graph.slideT = 1.0
      graph._shiftSteps = 1
      graph._renderHist = graph._sliceHist(graph.hist, graph.historySlots + 1)
    } else {
      if (!slideAnim.running) {
        graph.slideT = 1.0
        graph._shiftSteps = 1
        graph._renderHist = graph._sliceHist(graph.hist, graph.historySlots + 1)
        if (graph.hist && graph.hist.cpu && graph.hist.cpu.length >= 2) graph._prevHist = graph.hist
      }
      graphCanvas.requestPaint()
      if (graph.showCores) coresCanvas.requestPaint()
    }
  }
  onAnimateChanged: {
    if (!graph.animate) {
      slideAnim.stop()
      graph.slideT = 1.0
      graph._shiftSteps = 1
      graph._renderHist = graph._sliceHist(graph.hist, graph.historySlots + 1)
      graphCanvas.requestPaint()
      if (graph.showCores) coresCanvas.requestPaint()
    }
  }
  function _sliceHist(h, maxLen) {
    if (!h || !h.cpu) return ({})
    let cpu = h.cpu || []
    let mem = h.mem || []
    let cores = h.cores || []
    if (cpu.length <= maxLen) return { cpu: cpu, mem: mem, cores: cores }
    let start = cpu.length - maxLen
    return {
      cpu: cpu.slice(start),
      mem: mem.length >= cpu.length ? mem.slice(mem.length - maxLen) : mem,
      cores: cores.length >= cpu.length ? cores.slice(cores.length - maxLen) : cores
    }
  }
  function _countNewSamples(prev, cur) {
    let curCpu = (cur && cur.cpu) ? cur.cpu : []
    let prevCpu = (prev && prev.cpu) ? prev.cpu : []
    if (curCpu.length < 2 || prevCpu.length < 2) return 0
    // Prefer timestamps from `task-manager history` for exact delta count.
    let curTs = (cur && cur.ts) ? cur.ts : null
    let prevTs = (prev && prev.ts) ? prev.ts : null
    if (curTs && prevTs && curTs.length === curCpu.length && prevTs.length === prevCpu.length && prevTs.length > 0) {
      let lastTs = prevTs[prevTs.length - 1]
      let added = 0
      for (let i = curTs.length - 1; i >= 0 && curTs[i] > lastTs; i--) added++
      return added
    }
    if (curCpu.length === prevCpu.length && curCpu[curCpu.length - 1] === prevCpu[prevCpu.length - 1]
        && curCpu[0] === prevCpu[0]) {
      return 0
    }
    if (curCpu.length > prevCpu.length) return curCpu.length - prevCpu.length
    if (curCpu.length === prevCpu.length) {
      for (let k = 1; k <= 3 && k < curCpu.length; k++) {
        if (Math.abs(curCpu[0] - prevCpu[k]) < 0.01
            && Math.abs(curCpu[curCpu.length - 1 - k] - prevCpu[prevCpu.length - 1]) < 0.01) {
          return k
        }
      }
    }
    return 1
  }
  onHistChanged: {
    let cur = graph.hist || ({})
    let prev = graph._prevHist
    let curCpu = (cur && cur.cpu) ? cur.cpu : []
    let prevCpu = (prev && prev.cpu) ? prev.cpu : []
    let prevHasData = prevCpu.length >= 2
    let delta = graph._countNewSamples(prev, cur)
    if (delta === 0 && prevHasData) return
    if (graph.visible && graph.animate && delta > 0 && curCpu.length >= 2 && prevHasData) {
      let steps = Math.min(3, delta)
      let need = graph.historySlots + steps
      graph._shiftSteps = steps
      if (curCpu.length >= need) {
        // Backend ring (e.g. 120 samples) already carries the off-screen left anchor(s).
        graph._renderHist = graph._sliceHist(cur, need)
      } else if (curCpu.length === graph.historySlots && prevCpu.length === graph.historySlots && steps === 1) {
        // External 60-sample ring: prepend the evicted oldest point so the left edge glides off cleanly.
        let prevMem = (prev.mem && prev.mem.length > 0) ? [prev.mem[0]].concat(cur.mem || []) : (cur.mem || [])
        let prevCores = (prev.cores && prev.cores.length > 0) ? [prev.cores[0]].concat(cur.cores || []) : (cur.cores || [])
        graph._renderHist = { cpu: [prevCpu[0]].concat(curCpu), mem: prevMem, cores: prevCores }
      } else {
        // Growing phase (< historySlots): fixed xstep grows smoothly leftward from right edge.
        graph._renderHist = { cpu: curCpu, mem: cur.mem || [], cores: cur.cores || [] }
      }
      graph.slideT = 0.0
      slideAnim.restart()
    } else if (delta > 0 || !prevHasData) {
      slideAnim.stop()
      graph.slideT = 1.0
      graph._shiftSteps = 1
      graph._renderHist = graph._sliceHist(cur, graph.historySlots + 1)
    }
    if (curCpu.length >= 2) graph._prevHist = cur
    graph._lastPaintMs = 0
    graphCanvas.requestPaint()
    if (graph.showCores) coresCanvas.requestPaint()
  }
  onSlideTChanged: {
    if (!graph.visible) return
    let now = Date.now()
    if (graph.slideT <= 0.001 || graph.slideT >= 0.999 || (now - graph._lastPaintMs) >= 16) {
      graph._lastPaintMs = now
      graphCanvas.requestPaint()
      if (graph.showCores) coresCanvas.requestPaint()
    }
  }
  onTextColorChanged: { graphCanvas.requestPaint(); coresCanvas.requestPaint() }
  onAccentColorChanged: { graphCanvas.requestPaint(); coresCanvas.requestPaint() }
  onBgColorChanged: graphCanvas.requestPaint()

  function tint(c, a) {
    return Qt.rgba(c.r, c.g, c.b, a)
  }
  // Fritsch-Carlson monotone cubic Hermite tangents: passes through every
  // sample exactly and never overshoots the 0-100% band.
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
  function hermiteAt(ys, m, idx) {
    let n = ys.length
    if (n === 0) return 0
    if (n === 1) return ys[0]
    let clamped = Math.max(0, Math.min(n - 1, idx))
    let seg = Math.min(n - 2, Math.floor(clamped))
    let u = clamped - seg
    let mt = 1 - u
    let y0 = ys[seg], y1 = ys[seg + 1]
    let c1 = y0 + m[seg] / 3, c2 = y1 - m[seg + 1] / 3
    return mt * mt * mt * y0 + 3 * mt * mt * u * c1 + 3 * mt * u * u * c2 + u * u * u * y1
  }
  function tipIndex(n) {
    return (n - 1) - (1.0 - graph.slideT) * graph._shiftSteps
  }

  Item {
    id: plot
    width: parent.width
    height: graph.graphHeight
    readonly property real y0: 7
    readonly property real y1: Math.max(y0 + 1, height - 1.5)
    function yOf(v) { return plot.y1 - Math.max(0, Math.min(100, v || 0)) / 100 * (plot.y1 - plot.y0) }

    Canvas {
      id: graphCanvas
      width: Math.max(0, parent.width - graph.gutter)
      height: parent.height
      onWidthChanged: requestPaint()
      onHeightChanged: requestPaint()
      onPaint: {
        let ctx = getContext("2d")
        ctx.reset()
        let w = width, h = height
        if (w <= 8 || h <= 12) return
        let hst = (graph._renderHist && graph._renderHist.cpu) ? graph._renderHist : graph.hist
        let fg = graph.textColor, ac = graph.accentColor, bg = graph.bgColor

        // Crisp horizontal rules: 0% baseline strongest, quarters faint.
        ctx.lineWidth = 1
        for (let q = 0; q <= 4; q++) {
          let gy = Math.round(plot.yOf(q * 25)) + 0.5
          ctx.strokeStyle = graph.tint(fg, q === 0 ? 0.26 : ((q === 2 || q === 4) ? 0.11 : 0.055))
          ctx.beginPath()
          ctx.moveTo(0, gy)
          ctx.lineTo(w, gy)
          ctx.stroke()
        }

        let xr = w - 6
        let xstep = xr / Math.max(1, graph.historySlots - 1)

        // Subtle vertical time divisions every 30s (15 samples at 2s), counted back from "now".
        let div = Math.max(1, Math.round(30000 / Math.max(500, graph.sampleMs)))
        ctx.strokeStyle = graph.tint(fg, 0.05)
        for (let d = div; d < graph.historySlots; d += div) {
          let gx = Math.round(xr - d * xstep) + 0.5
          ctx.beginPath()
          ctx.moveTo(gx, plot.y0)
          ctx.lineTo(gx, plot.y1)
          ctx.stroke()
        }

        let series = (hst && hst.cpu) ? hst.cpu : []
        let n = series.length
        if (n < 2) return
        let shift = (1.0 - graph.slideT) * xstep * graph._shiftSteps
        let xAt = function(i) { return xr - (n - 1 - i) * xstep + shift }

        // RAM: muted line with a small end dot.
        let mems = hst.mem || []
        let nm = Math.min(mems.length, n)
        if (nm >= 2) {
          let yM = new Array(nm)
          for (let i = 0; i < nm; i++) yM[i] = plot.yOf(mems[i])
          let mM = graph.smoothTangents(yM)
          ctx.save()
          ctx.beginPath()
          ctx.rect(0, 0, xr + 0.5, h)
          ctx.clip()
          ctx.strokeStyle = graph.tint(fg, 0.55)
          ctx.lineWidth = 1.5
          ctx.lineJoin = "round"
          ctx.beginPath()
          graph.traceHermite(ctx, xAt, yM, mM)
          ctx.stroke()
          ctx.restore()
          ctx.fillStyle = graph.tint(fg, 0.55)
          ctx.beginPath()
          ctx.arc(xr, graph.hermiteAt(yM, mM, graph.tipIndex(nm)), 2.1, 0, Math.PI * 2, false)
          ctx.fill()
        }

        // CPU: gradient area, accent stroke, latest-sample marker.
        let yC = new Array(n)
        for (let i = 0; i < n; i++) yC[i] = plot.yOf(series[i])
        let mC = graph.smoothTangents(yC)
        let grad = ctx.createLinearGradient(0, plot.y0, 0, plot.y1)
        grad.addColorStop(0.0, graph.tint(ac, 0.34))
        grad.addColorStop(1.0, graph.tint(ac, 0.02))
        ctx.save()
        ctx.beginPath()
        ctx.rect(0, 0, xr + 0.5, h)
        ctx.clip()
        ctx.beginPath()
        graph.traceHermite(ctx, xAt, yC, mC)
        ctx.lineTo(xAt(n - 1), plot.y1)
        ctx.lineTo(xAt(0), plot.y1)
        ctx.closePath()
        ctx.fillStyle = grad
        ctx.fill()

        ctx.strokeStyle = ac
        ctx.lineWidth = 2
        ctx.lineJoin = "round"
        ctx.beginPath()
        graph.traceHermite(ctx, xAt, yC, mC)
        ctx.stroke()
        ctx.restore()

        let lx = xr, ly = graph.hermiteAt(yC, mC, graph.tipIndex(n))
        ctx.fillStyle = graph.tint(ac, 0.20)
        ctx.beginPath()
        ctx.arc(lx, ly, 6.5, 0, Math.PI * 2, false)
        ctx.fill()
        if (bg.a > 0) {
          ctx.fillStyle = bg
          ctx.beginPath()
          ctx.arc(lx, ly, 4.2, 0, Math.PI * 2, false)
          ctx.fill()
        }
        ctx.fillStyle = ac
        ctx.beginPath()
        ctx.arc(lx, ly, 2.9, 0, Math.PI * 2, false)
        ctx.fill()
      }
      Component.onCompleted: requestPaint()
    }

    // Right-aligned Y-axis labels, centered on their rules.
    Repeater {
      model: graph.showAxis ? [100, 50, 0] : []
      delegate: Text {
        required property int modelData
        textFormat: Text.PlainText
        x: graphCanvas.width
        width: graph.gutter
        y: Math.round(Math.max(0, Math.min(plot.height - height, plot.yOf(modelData) - height / 2)))
        horizontalAlignment: Text.AlignRight
        text: modelData + "%"
        color: graph.tint(graph.textColor, modelData === 0 ? 0.50 : 0.42)
        font.family: graph.fontFamily
        font.pixelSize: graph.labelSize
      }
    }
  }

  // Per-core detail: its OWN mini-graph with its own 0-100% scale,
  // below the main one. Alternating tints separate adjacent cores.
  Canvas {
    id: coresCanvas
    width: Math.max(0, parent.width - graph.gutter)
    height: graph.coresHeight
    visible: graph.showCores
    onVisibleChanged: if (visible) requestPaint()
    onWidthChanged: requestPaint()
    onPaint: {
      let ctx = getContext("2d")
      ctx.reset()
      let w = width, h = height
      let hst = (graph._renderHist && graph._renderHist.cores) ? graph._renderHist : graph.hist
      let fg = graph.textColor, ac = graph.accentColor
      if (w <= 8 || h <= 8) return
      let base = h - 1.5
      let top = 2
      ctx.lineWidth = 1
      ctx.strokeStyle = graph.tint(fg, 0.26)
      ctx.beginPath()
      ctx.moveTo(0, Math.round(base) + 0.5)
      ctx.lineTo(w, Math.round(base) + 0.5)
      ctx.stroke()
      ctx.strokeStyle = graph.tint(fg, 0.08)
      ctx.beginPath()
      ctx.moveTo(0, Math.round((base + top) / 2) + 0.5)
      ctx.lineTo(w, Math.round((base + top) / 2) + 0.5)
      ctx.stroke()
      if (!hst || !hst.cores || hst.cores.length < 2) return
      let n = hst.cores.length
      let last = hst.cores[n - 1]
      if (!last) return
      let ncores = last.length
      // Same fixed-slot x mapping and glide shift as the main graph, so samples line up vertically.
      let xr = w - 6
      let xstep = xr / Math.max(1, graph.historySlots - 1)
      let shift = (1.0 - graph.slideT) * xstep * graph._shiftSteps
      let xAt = function(i) { return xr - (n - 1 - i) * xstep + shift }
      ctx.save()
      ctx.beginPath()
      ctx.rect(0, 0, xr + 0.5, h)
      ctx.clip()
      ctx.lineJoin = "round"
      for (let c = 0; c < ncores; c++) {
        ctx.strokeStyle = (c % 2 === 0)
          ? graph.tint(ac, 0.55)
          : graph.tint(fg, 0.35)
        ctx.beginPath()
        for (let i = 0; i < n; i++) {
          let v = Math.min(100, (hst.cores[i] && hst.cores[i][c]) || 0)
          let y = base - v / 100 * (base - top)
          if (i === 0) ctx.moveTo(xAt(i), y)
          else ctx.lineTo(xAt(i), y)
        }
        ctx.stroke()
      }
      ctx.restore()
    }
    Component.onCompleted: requestPaint()
  }
}
