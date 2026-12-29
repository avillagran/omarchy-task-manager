import QtQuick 6.11

// Direct-scroll + thin draggable scrollbar for a Flickable or ListView.
// - Parents itself to the view (not its contentItem), spanning the viewport
//   with a WheelHandler that applies Wayland/Hyprland pixelDelta 1:1 and
//   discrete mouse wheel angleDelta deterministically, bypassing
//   QQuickFlickable's mobile-style flick inertia so it never stacks on top of
//   compositor touchpad acceleration/coasting or overshoots.
// - Clicks and hovers pass straight through the overlay; only the 10 px right
//   strip handles pointer press/drag (when interactive && overflow).
Item {
  id: bar
  property Flickable flick: null
  property color tint: "white"
  // Draggable only where the view reserves the right gutter; otherwise a
  // passive indicator that never takes clicks or hover from content under it.
  property bool interactive: true
  // Pixels scrolled per standard 120-unit mouse wheel detent (touchpads use
  // exact 1:1 pixelDelta from the compositor).
  property real wheelStep: 60

  parent: flick
  z: 10
  anchors.fill: parent
  visible: flick !== null

  readonly property real range: flick ? Math.max(0, flick.contentHeight - flick.height) : 0
  readonly property bool overflow: range > 1
  readonly property real thumbH: flick
      ? Math.max(24, Math.min(height, height * flick.height / Math.max(1, flick.contentHeight)))
      : 24
  readonly property real track: Math.max(1, height - thumbH)
  readonly property real pos: (flick && range > 0)
      ? Math.max(0, Math.min(1, (flick.contentY - flick.originY) / range))
      : 0

  function clampContentY(targetY) {
    if (!bar.flick) return
    var minY = bar.flick.originY
    var maxY = minY + bar.range
    if (bar.flick.flicking) bar.flick.cancelFlick()
    bar.flick.contentY = Math.max(minY, Math.min(maxY, targetY))
  }

  function keepInBounds() {
    if (!bar.flick || bar.flick.dragging) return
    var minY = bar.flick.originY
    var maxY = minY + Math.max(0, bar.flick.contentHeight - bar.flick.height)
    if (bar.flick.contentY > maxY) bar.flick.contentY = maxY
    else if (bar.flick.contentY < minY) bar.flick.contentY = minY
  }

  Connections {
    target: bar.flick
    ignoreUnknownSignals: true
    function onContentHeightChanged() { bar.keepInBounds() }
    function onHeightChanged() { bar.keepInBounds() }
  }

  WheelHandler {
    target: null
    orientation: Qt.Vertical
    acceptedDevices: PointerDevice.Mouse | PointerDevice.TouchPad
    onWheel: function(ev) {
      if (!bar.flick || !bar.overflow) {
        ev.accepted = false
        return
      }
      var dy = ev.pixelDelta.y !== 0
          ? ev.pixelDelta.y
          : (ev.angleDelta.y / 120.0) * bar.wheelStep
      if (dy === 0) {
        ev.accepted = false
        return
      }
      bar.clampContentY(bar.flick.contentY - dy)
      ev.accepted = true
    }
  }

  Item {
    id: strip
    visible: bar.overflow
    anchors.top: parent.top
    anchors.bottom: parent.bottom
    anchors.right: parent.right
    width: 10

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
      enabled: bar.interactive && bar.overflow
      hoverEnabled: bar.interactive && bar.overflow
      preventStealing: true
      property real grab: 0
      function scrollTo(py) {
        if (!bar.flick || bar.range <= 0) return
        var f = Math.max(0, Math.min(1, (py - grab) / bar.track))
        bar.clampContentY(bar.flick.originY + f * bar.range)
      }
      onPressed: function(m) {
        grab = (m.y >= thumb.y && m.y <= thumb.y + thumb.height) ? m.y - thumb.y : bar.thumbH / 2
        scrollTo(m.y)
      }
      onPositionChanged: function(m) { if (pressed) scrollTo(m.y) }
    }
  }
}
