import QtQuick

// Optical typography helper: centres single-line labels by measured cap height
// and private-use icons by measured ink bounds, snapped to device pixels.
// Eliminates the Qt line-box vertical/horizontal drift on Nerd Fonts & monospace.
Item {
  id: typo
  visible: false
  width: 0
  height: 0

  property string family: "monospace"
  property real dpr: 1

  // Measure at 1000 px so tightBoundingRect whole-pixel rounding is <0.001 em.
  readonly property real capRatio: {
    var h = capProbe.tightBoundingRect.height
    return h > 0 ? h / 1000.0 : 0.72
  }
  TextMetrics {
    id: capProbe
    font.family: typo.family
    font.pixelSize: 1000
    text: "H"
  }
  Component {
    id: inkProbeComp
    TextMetrics {
      font.pixelSize: 1000
    }
  }

  function snap(v) {
    var s = dpr > 0 ? dpr : 1
    return Math.round(v * s) / s
  }

  // Vertical y placing a single-line Text's cap band dead-centre inside boxH.
  function capY(boxH, txt) {
    if (!txt) return 0
    return snap((boxH + capRatio * txt.font.pixelSize) / 2 - txt.baselineOffset)
  }

  // Optical vertical centre of a Text's cap band (for aligning dots/bars beside text).
  function capMidY(txt) {
    if (!txt) return 0
    return snap(txt.y + txt.baselineOffset - (capRatio * txt.font.pixelSize) / 2)
  }

  property var _inkCache: ({})
  function ink(fam, glyph) {
    var f = fam || family
    var g = glyph || ""
    if (g === "") return { cx: 0.3, cy: -0.36 }
    var k = f + "\u0000" + g
    if (_inkCache[k]) return _inkCache[k]
    var probe = inkProbeComp.createObject(null, { "font.family": f, "text": g })
    var res = { cx: 0.3, cy: -0.36 }
    if (probe) {
      var r = probe.tightBoundingRect
      if (r.width > 0 && r.height > 0)
        res = { cx: (r.x + r.width / 2) / 1000.0, cy: (r.y + r.height / 2) / 1000.0 }
      probe.destroy()
    }
    _inkCache[k] = res
    return res
  }

  function glyphX(boxW, txt) {
    if (!txt) return 0
    var m = ink(txt.font.family, txt.text)
    return snap(boxW / 2 - m.cx * txt.font.pixelSize)
  }

  function glyphY(boxH, txt) {
    if (!txt) return 0
    var m = ink(txt.font.family, txt.text)
    return snap(boxH / 2 - txt.baselineOffset - m.cy * txt.font.pixelSize)
  }
}
