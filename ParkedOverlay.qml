import QtQuick 6.11
import QtQuick.Layouts
import Quickshell
import Quickshell.Wayland
import qs.Commons
import "UiSafety.js" as Safe

// Owns the three lightweight Parked Apps overlays:
// 1. Hover Thumbnail Card when hovering a parked chip in the top bar.
// 2. Expandable Mini-Panel opened via the down-arrow (▾) in the top bar.
// 3. Optional Relaunch Prompt ("Restore or open new?") with 8s auto-restore
//    countdown when `parkRelaunchMode === "ask"`.
Item {
  id: ov
  required property var rootRef
  property var hoverEntry: null
  property bool miniOpen: false
  property var relaunchNotice: null
  property int relaunchRemaining: 8

  onRelaunchNoticeChanged: {
    if (relaunchNotice) {
      relaunchRemaining = Math.max(3, Math.min(12, parseInt(relaunchNotice.countdown_s) || 8))
      relaunchTimer.restart()
    } else {
      relaunchTimer.stop()
    }
  }

  Timer {
    id: relaunchTimer
    interval: 1000
    repeat: true
    onTriggered: {
      if (!ov.relaunchNotice) { stop(); return }
      ov.relaunchRemaining = ov.relaunchRemaining - 1
      if (ov.relaunchRemaining <= 0) {
        stop()
        var n = ov.relaunchNotice
        ov.relaunchNotice = null
        ov.rootRef.resolveParkRelaunch(n.id, "restore", n.new_pid || 0, n.new_start || 0)
      }
    }
  }

  function ageText(parkedAt) {
    if (!parkedAt || parkedAt <= 0) return ""
    var secs = Math.max(0, Math.floor(Date.now() / 1000) - parkedAt)
    if (secs < 60) return rootRef.tr("parkAgeJustNow")
    var mins = Math.floor(secs / 60)
    if (mins < 60) return rootRef.trFmt("parkAgeMins", mins)
    var hrs = Math.floor(mins / 60)
    return rootRef.trFmt("parkAgeHours", hrs)
  }

  function iconFor(name) {
    var t = Safe.themeName(name || "")
    return t !== "" ? ("image://icon/" + t) : ""
  }

  // --- 1. Hover Thumbnail Preview Card ---
  PanelWindow {
    id: hoverWin
    visible: ov.rootRef.veilOwner && ov.hoverEntry !== null && !ov.miniOpen
    color: "transparent"
    anchors { top: true; right: true }
    margins { top: 38; right: 14 }
    implicitWidth: 320
    implicitHeight: hoverCard.implicitHeight
    exclusionMode: ExclusionMode.Ignore
    WlrLayershell.layer: WlrLayer.Overlay
    WlrLayershell.keyboardFocus: WlrKeyboardFocus.None
    WlrLayershell.namespace: "omarchy-tm-shelf"

    Rectangle {
      id: hoverCard
      width: 320
      implicitHeight: hoverCol.implicitHeight + 16
      radius: Style.cornerRadius
      color: Color.popups.background
      border.width: 1
      border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.45)

      Column {
        id: hoverCol
        x: 8; y: 8
        width: parent.width - 16
        spacing: 6

        // Captured window snapshot
        Rectangle {
          width: parent.width
          height: 176
          radius: Math.max(2, Style.cornerRadius - 3)
          clip: true
          color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.06)
          border.width: 1
          border.color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.12)

          Image {
            id: hoverThumbImg
            anchors.fill: parent
            anchors.margins: 1
            visible: ov.hoverEntry && ov.hoverEntry.thumb && ov.hoverEntry.thumb !== "" && status === Image.Ready
            source: (ov.hoverEntry && ov.hoverEntry.thumb) ? ("file://" + ov.hoverEntry.thumb) : ""
            fillMode: Image.PreserveAspectFit
            cache: false
            smooth: true
          }

          Column {
            anchors.centerIn: parent
            visible: !hoverThumbImg.visible
            spacing: 6
            Image {
              anchors.horizontalCenter: parent.horizontalCenter
              width: 36; height: 36
              source: ov.hoverEntry ? ov.iconFor(ov.hoverEntry.app) : ""
              visible: source !== "" && status === Image.Ready
            }
            Text {
              anchors.horizontalCenter: parent.horizontalCenter
              textFormat: Text.PlainText
              text: ov.hoverEntry ? String(ov.hoverEntry.app || "") : ""
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.body
              font.bold: true
            }
          }

          // Top-right frozen / workspace badge over the preview
          Rectangle {
            anchors.top: parent.top; anchors.right: parent.right; anchors.margins: 6
            implicitWidth: hoverWsLbl.implicitWidth + 10
            implicitHeight: 18
            radius: 4
            color: Qt.rgba(Color.popups.background.r, Color.popups.background.g, Color.popups.background.b, 0.86)
            border.width: 1
            border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.45)
            Text {
              id: hoverWsLbl
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: ov.hoverEntry
                    ? ("WS " + (ov.hoverEntry.workspace || 1)
                       + ((ov.hoverEntry.window_count || 1) > 1
                          ? (" · " + ov.rootRef.trFmt("parkWinCount", ov.hoverEntry.window_count))
                          : ""))
                    : ""
              color: Color.accent
              font.family: Style.font.family
              font.pixelSize: Style.font.caption - 1
              font.bold: true
            }
          }
        }

        RowLayout {
          width: parent.width
          spacing: 6
          Image {
            width: 16; height: 16
            source: ov.hoverEntry ? ov.iconFor(ov.hoverEntry.app) : ""
            visible: source !== "" && status === Image.Ready
          }
          Text {
            textFormat: Text.PlainText
            Layout.fillWidth: true
            text: ov.hoverEntry ? String(ov.hoverEntry.title || ov.hoverEntry.app || "") : ""
            color: Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true
            elide: Text.ElideRight
          }
        }

        Text {
          textFormat: Text.PlainText
          width: parent.width
          color: ov.rootRef.dimText(0.68)
          font.family: Style.font.family
          font.pixelSize: Style.font.caption - 1
          elide: Text.ElideRight
          text: {
            if (!ov.hoverEntry) return ""
            var parts = []
            var age = ov.ageText(ov.hoverEntry.parked_at)
            if (age !== "") parts.push(age)
            if ((ov.hoverEntry.saved_ram_mb || 0) > 0)
              parts.push(ov.rootRef.trFmt("parkCompressed", ov.rootRef.fmtMem(ov.hoverEntry.saved_ram_mb)))
            else if ((ov.hoverEntry.ram_mb || 0) > 0)
              parts.push(ov.rootRef.fmtMem(ov.hoverEntry.ram_mb))
            parts.push(ov.hoverEntry.frozen ? ov.rootRef.tr("parkFrozenTag") : ov.rootRef.tr("parkHiddenTag"))
            return parts.join("  ·  ")
          }
        }

        Text {
          textFormat: Text.PlainText
          width: parent.width
          text: ov.rootRef.tr("parkClickRestoreHint")
          color: ov.rootRef.dimText(0.50)
          font.family: Style.font.family
          font.pixelSize: Style.font.caption - 1
          elide: Text.ElideRight
        }
      }
    }
  }

  // --- 2. Down-Arrow Expandable Mini-Panel (all parked windows) ---
  PanelWindow {
    id: miniWin
    visible: ov.rootRef.veilOwner && ov.miniOpen && ov.rootRef.parkedEntries.length > 0
    color: "transparent"
    anchors { top: true; right: true }
    margins { top: 38; right: 14 }
    implicitWidth: 372
    implicitHeight: Math.min(540, miniCard.implicitHeight)
    exclusionMode: ExclusionMode.Ignore
    WlrLayershell.layer: WlrLayer.Top
    WlrLayershell.keyboardFocus: WlrKeyboardFocus.OnDemand
    WlrLayershell.namespace: "omarchy-tm-shelf"

    Rectangle {
      id: miniCard
      width: 372
      implicitHeight: Math.min(540, miniHead.implicitHeight + miniListCol.implicitHeight + 28)
      height: implicitHeight
      radius: Style.cornerRadius
      color: Color.popups.background
      border.width: 1
      border.color: Color.popups.border
      focus: miniWin.visible
      Keys.onEscapePressed: ov.miniOpen = false

      ColumnLayout {
        anchors.fill: parent
        anchors.margins: 10
        spacing: 8

        RowLayout {
          id: miniHead
          Layout.fillWidth: true
          spacing: 6
          Text {
            textFormat: Text.PlainText
            Layout.fillWidth: true
            text: "\uF187  " + ov.rootRef.tr("parkPanelTitle") + "  ·  " + ov.rootRef.parkedEntries.length
            color: Color.accent
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true
            elide: Text.ElideRight
          }
          Rectangle {
            visible: ov.rootRef.parkedEntries.length > 1
            implicitWidth: restoreAllLbl.implicitWidth + 12
            implicitHeight: 20
            radius: 4
            color: restoreAllMa.containsMouse
                   ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.26)
                   : Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.14)
            border.width: 1
            border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.45)
            Text {
              id: restoreAllLbl
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: ov.rootRef.tr("parkRestoreAll")
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.caption - 1
              font.bold: true
            }
            MouseArea {
              id: restoreAllMa
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: { ov.miniOpen = false; ov.rootRef.unparkAll() }
            }
          }
          Rectangle {
            implicitWidth: 20; implicitHeight: 20; radius: 4
            color: miniCloseMa.containsMouse ? ov.rootRef.dimText(0.14) : "transparent"
            Text {
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: "\uDB80\uDD56"
              color: ov.rootRef.dimText(0.70)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption - 1
            }
            MouseArea {
              id: miniCloseMa
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: ov.miniOpen = false
            }
          }
        }

        Flickable {
          Layout.fillWidth: true
          Layout.fillHeight: true
          implicitHeight: Math.min(440, miniListCol.implicitHeight)
          contentWidth: width
          contentHeight: miniListCol.implicitHeight
          clip: true
          boundsBehavior: Flickable.StopAtBounds
          flickableDirection: Flickable.VerticalFlick

          Column {
            id: miniListCol
            width: parent.width
            spacing: 6

            Repeater {
              model: ov.rootRef.parkedEntries
              delegate: Rectangle {
                required property var modelData
                readonly property var entry: modelData || ({})
                width: miniListCol.width
                height: 74
                radius: Math.max(2, Style.cornerRadius - 3)
                color: cardRowMa.containsMouse
                       ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.11)
                       : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.04)
                border.width: 1
                border.color: cardRowMa.containsMouse
                              ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.40)
                              : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.10)

                MouseArea {
                  id: cardRowMa
                  anchors.fill: parent
                  hoverEnabled: true
                  cursorShape: Qt.PointingHandCursor
                  onClicked: { ov.miniOpen = false; ov.rootRef.unparkEntry(entry) }
                }

                RowLayout {
                  anchors.fill: parent
                  anchors.margins: 6
                  spacing: 8

                  // Window snapshot thumbnail
                  Rectangle {
                    Layout.preferredWidth: 102
                    Layout.preferredHeight: 62
                    radius: 4
                    clip: true
                    color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.08)
                    border.width: 1
                    border.color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.14)
                    Image {
                      id: rowThumb
                      anchors.fill: parent
                      visible: entry.thumb && entry.thumb !== "" && status === Image.Ready
                      source: entry.thumb ? ("file://" + entry.thumb) : ""
                      fillMode: Image.PreserveAspectCrop
                      cache: false
                      smooth: true
                    }
                    Image {
                      anchors.centerIn: parent
                      width: 24; height: 24
                      visible: !rowThumb.visible && source !== "" && status === Image.Ready
                      source: ov.iconFor(entry.app)
                    }
                  }

                  Column {
                    Layout.fillWidth: true
                    Layout.alignment: Qt.AlignVCenter
                    spacing: 2
                    RowLayout {
                      width: parent.width
                      spacing: 4
                      Text {
                        textFormat: Text.PlainText
                        Layout.fillWidth: true
                        text: String(entry.app || "")
                        color: Color.popups.text
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption
                        font.bold: true
                        elide: Text.ElideRight
                      }
                      Text {
                        textFormat: Text.PlainText
                        text: "WS " + (entry.workspace || 1)
                        color: Color.accent
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption - 2
                        font.bold: true
                      }
                    }
                    Text {
                      textFormat: Text.PlainText
                      width: parent.width
                      text: String(entry.title || "")
                      color: ov.rootRef.dimText(0.72)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption - 1
                      elide: Text.ElideRight
                    }
                    Text {
                      textFormat: Text.PlainText
                      width: parent.width
                      color: ov.rootRef.dimText(0.52)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption - 2
                      elide: Text.ElideRight
                      text: {
                        var parts = []
                        if ((entry.window_count || 1) > 1)
                          parts.push(ov.rootRef.trFmt("parkWinCount", entry.window_count))
                        var age = ov.ageText(entry.parked_at)
                        if (age !== "") parts.push(age)
                        if ((entry.saved_ram_mb || 0) > 0)
                          parts.push(ov.rootRef.fmtMem(entry.saved_ram_mb) + " zram")
                        return parts.join(" · ")
                      }
                    }
                  }

                  // Polite close button (never blind SIGKILL)
                  Rectangle {
                    Layout.preferredWidth: 22
                    Layout.preferredHeight: 22
                    Layout.alignment: Qt.AlignTop
                    radius: 4
                    color: rowCloseMa.containsMouse
                           ? Qt.rgba(Color.urgent.r, Color.urgent.g, Color.urgent.b, 0.25)
                           : "transparent"
                    Text {
                      anchors.centerIn: parent
                      textFormat: Text.PlainText
                      text: "\uDB80\uDD56"
                      color: rowCloseMa.containsMouse ? Color.urgent : ov.rootRef.dimText(0.60)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption - 1
                    }
                    MouseArea {
                      id: rowCloseMa
                      anchors.fill: parent
                      hoverEnabled: true
                      cursorShape: Qt.PointingHandCursor
                      onClicked: {
                        ov.rootRef.parkCloseEntry(entry)
                      }
                    }
                  }
                }
              }
            }
          }
        }

        Text {
          textFormat: Text.PlainText
          Layout.fillWidth: true
          text: ov.rootRef.tr("parkHonestFooter")
          color: ov.rootRef.dimText(0.48)
          font.family: Style.font.family
          font.pixelSize: Style.font.caption - 2
          elide: Text.ElideRight
        }
      }
    }
  }

  // --- 3. Optional Relaunch Prompt (`parkRelaunchMode === "ask"`) ---
  PanelWindow {
    id: relaunchWin
    visible: ov.rootRef.veilOwner && ov.relaunchNotice !== null
    color: "transparent"
    anchors { top: true }
    margins { top: 48 }
    implicitWidth: 420
    implicitHeight: relaunchCard.implicitHeight
    exclusionMode: ExclusionMode.Ignore
    WlrLayershell.layer: WlrLayer.Overlay
    WlrLayershell.keyboardFocus: WlrKeyboardFocus.OnDemand
    WlrLayershell.namespace: "omarchy-tm-relaunch"

    Rectangle {
      id: relaunchCard
      width: 420
      implicitHeight: relaunchCol.implicitHeight + 24
      radius: Style.cornerRadius
      color: Color.popups.background
      border.width: 1
      border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.65)
      focus: relaunchWin.visible
      Keys.onReturnPressed: {
        var n = ov.relaunchNotice
        if (!n) return
        ov.relaunchNotice = null
        ov.rootRef.resolveParkRelaunch(n.id, "restore", n.new_pid || 0, n.new_start || 0)
      }
      Keys.onEscapePressed: {
        var n = ov.relaunchNotice
        if (!n) return
        ov.relaunchNotice = null
        ov.rootRef.resolveParkRelaunch(n.id, "restore", n.new_pid || 0, n.new_start || 0)
      }

      Column {
        id: relaunchCol
        x: 12; y: 12
        width: parent.width - 24
        spacing: 10

        RowLayout {
          width: parent.width
          spacing: 10

          Rectangle {
            visible: ov.relaunchNotice && ov.relaunchNotice.thumb && ov.relaunchNotice.thumb !== ""
            Layout.preferredWidth: 104
            Layout.preferredHeight: 64
            radius: 4
            clip: true
            color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.08)
            Image {
              anchors.fill: parent
              source: (ov.relaunchNotice && ov.relaunchNotice.thumb) ? ("file://" + ov.relaunchNotice.thumb) : ""
              fillMode: Image.PreserveAspectCrop
              cache: false
              smooth: true
            }
          }

          Column {
            Layout.fillWidth: true
            spacing: 4
            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: ov.relaunchNotice ? ov.rootRef.trFmt("parkRelaunchTitle", ov.relaunchNotice.app || "") : ""
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.body
              font.bold: true
              wrapMode: Text.WordWrap
            }
            Text {
              textFormat: Text.PlainText
              width: parent.width
              text: ov.rootRef.tr("parkRelaunchDesc")
              color: ov.rootRef.dimText(0.70)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption - 1
              wrapMode: Text.WordWrap
            }
          }
        }

        RowLayout {
          width: parent.width
          spacing: 8
          Item { Layout.fillWidth: true }

          Rectangle {
            implicitWidth: newBtnLbl.implicitWidth + 18
            implicitHeight: 28
            radius: 5
            color: newBtnMa.containsMouse
                   ? Qt.rgba(Color.warning.r, Color.warning.g, Color.warning.b, 0.22)
                   : Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.08)
            border.width: 1
            border.color: Qt.rgba(Color.popups.text.r, Color.popups.text.g, Color.popups.text.b, 0.22)
            Text {
              id: newBtnLbl
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: ov.rootRef.tr("parkRelaunchNewBtn")
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
            }
            MouseArea {
              id: newBtnMa
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: {
                var n = ov.relaunchNotice
                if (!n) return
                ov.relaunchNotice = null
                ov.rootRef.resolveParkRelaunch(n.id, "new", n.new_pid || 0, n.new_start || 0)
              }
            }
          }

          Rectangle {
            implicitWidth: restBtnLbl.implicitWidth + 18
            implicitHeight: 28
            radius: 5
            color: restBtnMa.containsMouse
                   ? Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.34)
                   : Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.22)
            border.width: 1
            border.color: Qt.rgba(Color.accent.r, Color.accent.g, Color.accent.b, 0.75)
            Text {
              id: restBtnLbl
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: ov.rootRef.trFmt("parkRelaunchRestoreBtn", ov.relaunchRemaining)
              color: Color.accent
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
            }
            MouseArea {
              id: restBtnMa
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: {
                var n = ov.relaunchNotice
                if (!n) return
                ov.relaunchNotice = null
                ov.rootRef.resolveParkRelaunch(n.id, "restore", n.new_pid || 0, n.new_start || 0)
              }
            }
          }
        }
      }
    }
  }
}
