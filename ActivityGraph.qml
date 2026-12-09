// Historical CPU/RAM graph fed by `task-manager history` (the watchdog's
// ring buffer): RAM as a muted line, CPU in the accent over a soft gradient
// area, plus an optional per-core mini-graph with its own 0-100% scale below
// the main one. Same visual language as the GPU activity graph in GpuView.qml:
// crisp pixel-aligned rules, a stronger 0% baseline, smooth curves, and a dot
// on the latest sample.
//
// Standalone (QtQuick only, colors passed in) so other plugins, such as the
// Omarchy Control Panel, can load it straight from this plugin's folder.
// Canvases repaint only when the data, size, or colors change.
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
  readonly property int gutter: graph.showAxis ? 34 : 0

  spacing: 4
  onHistChanged: { graphCanvas.requestPaint(); coresCanvas.requestPaint() }
  onTextColorChanged: { graphCanvas.requestPaint(); coresCanvas.requestPaint() }
  onAccentColorChanged: { graphCanvas.requestPaint(); coresCanvas.requestPaint() }
  onBgColorChanged: graphCanvas.requestPaint()

  function tint(c, a) {
    return Qt.rgba(c.r, c.g, c.b, a)
  }
  // Smooth path through n points: quadratic segments through the midpoints,
  // so the curve never overshoots the 0-100% band.
  function tracePath(ctx, n, xAt, yAt) {
    ctx.moveTo(xAt(0), yAt(0))
    for (let i = 1; i < n - 1; i++) {
      ctx.quadraticCurveTo(xAt(i), yAt(i), (xAt(i) + xAt(i + 1)) / 2, (yAt(i) + yAt(i + 1)) / 2)
    }
    if (n > 1) ctx.lineTo(xAt(n - 1), yAt(n - 1))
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
        let hst = graph.hist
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

        let series = (hst && hst.cpu) ? hst.cpu : []
        let n = series.length
        if (n < 2) return
        let xr = w - 6
        let xstep = (xr - 1) / (n - 1)
        let xAt = function(i) { return 1 + i * xstep }

        // RAM: muted line with a small end dot.
        let mems = hst.mem || []
        let nm = Math.min(mems.length, n)
        if (nm >= 2) {
          let yM = function(i) { return plot.yOf(mems[i]) }
          ctx.strokeStyle = graph.tint(fg, 0.55)
          ctx.fillStyle = graph.tint(fg, 0.55)
          ctx.lineWidth = 1.5
          ctx.lineJoin = "round"
          ctx.beginPath()
          graph.tracePath(ctx, nm, xAt, yM)
          ctx.stroke()
          ctx.beginPath()
          ctx.arc(xAt(nm - 1), yM(nm - 1), 2.1, 0, Math.PI * 2, false)
          ctx.fill()
        }

        // CPU: gradient area, accent stroke, latest-sample marker.
        let yC = function(i) { return plot.yOf(series[i]) }
        let grad = ctx.createLinearGradient(0, plot.y0, 0, plot.y1)
        grad.addColorStop(0.0, graph.tint(ac, 0.34))
        grad.addColorStop(1.0, graph.tint(ac, 0.02))
        ctx.beginPath()
        graph.tracePath(ctx, n, xAt, yC)
        ctx.lineTo(xAt(n - 1), plot.y1)
        ctx.lineTo(xAt(0), plot.y1)
        ctx.closePath()
        ctx.fillStyle = grad
        ctx.fill()

        ctx.strokeStyle = ac
        ctx.lineWidth = 2
        ctx.lineJoin = "round"
        ctx.beginPath()
        graph.tracePath(ctx, n, xAt, yC)
        ctx.stroke()

        let lx = xAt(n - 1), ly = yC(n - 1)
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
      let hst = graph.hist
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
      // Same x mapping as the main graph, so samples line up vertically.
      let xstep = (w - 7) / (n - 1)
      ctx.lineJoin = "round"
      for (let c = 0; c < ncores; c++) {
        ctx.strokeStyle = (c % 2 === 0)
          ? graph.tint(ac, 0.55)
          : graph.tint(fg, 0.35)
        ctx.beginPath()
        for (let i = 0; i < n; i++) {
          let v = Math.min(100, (hst.cores[i] && hst.cores[i][c]) || 0)
          let y = base - v / 100 * (base - top)
          if (i === 0) ctx.moveTo(1 + i * xstep, y)
          else ctx.lineTo(1 + i * xstep, y)
        }
        ctx.stroke()
      }
    }
    Component.onCompleted: requestPaint()
  }
}
