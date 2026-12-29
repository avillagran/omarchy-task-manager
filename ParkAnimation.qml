import QtQuick 6.11
import Quickshell
import Quickshell.Wayland
import qs.Commons

// Zero-idle-cost Wayland overlay playing a 60/120fps implosion (park) and
// reverse expansion (unpark) using the captured window PNG snapshot.
PanelWindow {
  id: animOverlay
  visible: animActive
  color: "transparent"
  anchors { top: true; bottom: true; left: true; right: true }
  exclusionMode: ExclusionMode.Ignore
  mask: Region {}
  WlrLayershell.layer: WlrLayer.Overlay
  WlrLayershell.keyboardFocus: WlrKeyboardFocus.None
  WlrLayershell.namespace: "omarchy-tm-anim"

  property bool animActive: false
  property bool isImplode: true
  property string thumbPath: ""
  property string appName: ""
  property real startX: 200
  property real startY: 120
  property real startW: 800
  property real startH: 520
  property real endX: 900
  property real endY: 16
  property real endW: 48
  property real endH: 24

  signal finished(bool wasImplode)

  function _pickScreen(monName) {
    var list = Quickshell.screens
    if (!list || list.length === 0) return null
    if (monName && monName !== "") {
      for (var i = 0; i < list.length; i++) {
        if (list[i] && list[i].name === monName) return list[i]
      }
    }
    return list[0]
  }

  function _startAnim(entry, implode) {
    if (!entry) return
    var mr = (entry.mon_rect && entry.mon_rect.length === 4) ? entry.mon_rect : [0, 0, 1920, 1080]
    var at = (entry.at && entry.at.length === 2) ? entry.at : [160, 100]
    var sz = (entry.size && entry.size.length === 2) ? entry.size : [900, 600]
    var sc = _pickScreen(entry.monitor || "")
    if (sc) animOverlay.screen = sc

    var monX = mr[0] || 0
    var monY = mr[1] || 0
    var monW = Math.max(640, mr[2] || (sc ? sc.width : 1920))
    var monH = Math.max(400, mr[3] || (sc ? sc.height : 1080))
    var wx = Math.max(0, Math.min(monW - 80, (at[0] || 0) - monX))
    var wy = Math.max(0, Math.min(monH - 60, (at[1] || 0) - monY))
    var ww = Math.max(120, Math.min(monW, sz[0] || 800))
    var wh = Math.max(80, Math.min(monH, sz[1] || 520))

    // Target chip sits in the top-right bar area beside Task Manager.
    var chipX = Math.max(120, monW - 260)
    var chipY = 12
    var chipW = 54
    var chipH = 22

    animSeq.stop()
    isImplode = implode
    appName = String(entry.app || "")
    thumbPath = (entry.thumb && String(entry.thumb).length > 0) ? ("file://" + String(entry.thumb)) : ""

    if (implode) {
      startX = wx; startY = wy; startW = ww; startH = wh
      endX = chipX; endY = chipY; endW = chipW; endH = chipH
    } else {
      startX = chipX; startY = chipY; startW = chipW; startH = chipH
      endX = wx; endY = wy; endW = ww; endH = wh
    }

    ghostCard.x = startX
    ghostCard.y = startY
    ghostCard.width = startW
    ghostCard.height = startH
    ghostCard.opacity = implode ? 0.98 : 0.25
    ghostCard.radius = implode ? Style.cornerRadius : 12

    animActive = true
    animSeq.restart()
  }

  function playImplode(entry) { _startAnim(entry, true) }
  function playExplode(entry) { _startAnim(entry, false) }

  Item {
    anchors.fill: parent

    Rectangle {
      id: ghostCard
      clip: true
      color: Color.popups.background
      border.width: 1
      border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.55)

      Image {
        anchors.fill: parent
        visible: animOverlay.thumbPath !== "" && status === Image.Ready
        source: animOverlay.thumbPath
        fillMode: Image.Stretch
        asynchronous: false
        cache: false
        smooth: true
      }

      // Clean themed fallback card if a thumbnail could not be captured.
      Column {
        anchors.centerIn: parent
        visible: animOverlay.thumbPath === ""
        spacing: 6
        Text {
          anchors.horizontalCenter: parent.horizontalCenter
          textFormat: Text.PlainText
          text: "\uF187"
          color: Color.accent
          font.family: Style.font.family
          font.pixelSize: Math.max(16, Math.min(44, ghostCard.height * 0.22))
        }
        Text {
          anchors.horizontalCenter: parent.horizontalCenter
          textFormat: Text.PlainText
          text: animOverlay.appName
          color: Color.popups.text
          font.family: Style.font.family
          font.pixelSize: Math.max(10, Math.min(18, ghostCard.height * 0.08))
          font.bold: true
        }
      }
    }
  }

  SequentialAnimation {
    id: animSeq
    ParallelAnimation {
      // Desynchronized X and Y curves create an organic Genie-like arc into the bar.
      NumberAnimation {
        target: ghostCard; property: "x"
        from: animOverlay.startX; to: animOverlay.endX
        duration: Style.duration(animOverlay.isImplode ? 260 : 230)
        easing.type: animOverlay.isImplode ? Easing.InCubic : Easing.OutCubic
      }
      NumberAnimation {
        target: ghostCard; property: "y"
        from: animOverlay.startY; to: animOverlay.endY
        duration: Style.duration(animOverlay.isImplode ? 260 : 230)
        easing.type: animOverlay.isImplode ? Easing.InQuad : Easing.OutQuint
      }
      NumberAnimation {
        target: ghostCard; property: "width"
        from: animOverlay.startW; to: animOverlay.endW
        duration: Style.duration(animOverlay.isImplode ? 260 : 230)
        easing.type: animOverlay.isImplode ? Easing.InCubic : Easing.OutCubic
      }
      NumberAnimation {
        target: ghostCard; property: "height"
        from: animOverlay.startH; to: animOverlay.endH
        duration: Style.duration(animOverlay.isImplode ? 260 : 230)
        easing.type: animOverlay.isImplode ? Easing.InCubic : Easing.OutCubic
      }
      NumberAnimation {
        target: ghostCard; property: "radius"
        from: animOverlay.isImplode ? Style.cornerRadius : 12
        to: animOverlay.isImplode ? 12 : Style.cornerRadius
        duration: Style.duration(animOverlay.isImplode ? 260 : 230)
        easing.type: Easing.InOutQuad
      }
      NumberAnimation {
        target: ghostCard; property: "opacity"
        from: animOverlay.isImplode ? 0.98 : 0.25
        to: animOverlay.isImplode ? 0.14 : 0.98
        duration: Style.duration(animOverlay.isImplode ? 260 : 210)
        easing.type: Easing.InOutQuad
      }
    }
    NumberAnimation {
      target: ghostCard; property: "opacity"
      to: 0.0
      duration: Style.duration(40)
    }
    onFinished: {
      var was = animOverlay.isImplode
      animOverlay.animActive = false
      animOverlay.thumbPath = ""
      animOverlay.finished(was)
    }
  }
}
