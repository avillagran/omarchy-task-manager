import QtQuick 6.11

// Thin, draggable scrollbar for a Flickable or ListView. It parents itself
// to the view (not its contentItem), so it stays put while content scrolls,
// and maps contentY over the full scroll range so the thumb always matches
// the real position, including the minimum thumb height.
Item {
  id: bar
  property Flickable flick: null
  property color tint: "white"
  // Draggable only where the view reserves the strip; otherwise a passive
  // indicator that never takes clicks or hover from the content under it.
  property bool interactive: true
  parent: flick
  z: 10
  anchors.top: parent ? parent.top : undefined
  anchors.bottom: parent ? parent.bottom : undefined
  anchors.right: parent ? parent.right : undefined
  width: 10
  visible: flick !== null && flick.contentHeight > flick.height + 1

  readonly property real range: flick ? Math.max(0, flick.contentHeight - flick.height) : 0
  readonly property real thumbH: flick
      ? Math.max(24, Math.min(height, height * flick.height / Math.max(1, flick.contentHeight)))
      : 24
  readonly property real track: Math.max(1, height - thumbH)
  readonly property real pos: (flick && range > 0)
      ? Math.max(0, Math.min(1, (flick.contentY - flick.originY) / range))
      : 0

  Rectangle {
    id: thumb
    anchors.right: parent.right
    y: bar.pos * bar.track
    width: area.pressed || area.containsMouse ? 6 : 3
    height: bar.thumbH
    radius: width / 2
    color: bar.tint
    opacity: area.pressed ? 0.9 : (area.containsMouse ? 0.7 : 0.45)
    Behavior on width { NumberAnimation { duration: 120 } }
  }

  MouseArea {
    id: area
    anchors.fill: parent
    enabled: bar.interactive
    hoverEnabled: bar.interactive
    preventStealing: true
    property real grab: 0
    function scrollTo(py) {
      if (!bar.flick || bar.range <= 0) return
      var f = Math.max(0, Math.min(1, (py - grab) / bar.track))
      bar.flick.contentY = bar.flick.originY + f * bar.range
    }
    onPressed: function(m) {
      grab = (m.y >= thumb.y && m.y <= thumb.y + thumb.height) ? m.y - thumb.y : bar.thumbH / 2
      scrollTo(m.y)
    }
    onPositionChanged: function(m) { if (pressed) scrollTo(m.y) }
  }
}
