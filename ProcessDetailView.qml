// Detailed live Process Inspector with large historical dual-series graph.
// Opens when the user clicks a row's sparkline (or presses I on a row) to
// monitor any app, background service (e.g. omarchy-ambient), or system daemon
// in deep detail at 1 s resolution. Zero cost when inactive (timer + canvas
// only run while visible).
pragma ComponentBehavior: Bound
import QtQuick 6.11
import QtQuick.Layouts
import "UiSafety.js" as UiSafety

Item {
  id: view

  property var detail: null          // latest JSON from `task-manager inspect`
  property var history: []           // [{ts, cpu, pssMb, rssMb, gpuMb, readKbs, writeKbs, restart, waiting}]
  property var memberCpu: ({})       // pid -> live cpu% delta
  property real liveCpuPct: 0
  property real liveReadKbs: 0
  property real liveWriteKbs: 0
  property real liveCtxtRate: 0
  property bool alive: true
  property bool waiting: false
  property bool loading: false
  property bool canFocus: false
  property bool poppedOut: false
  property bool followByName: false
  property string followName: ""
  property int runCount: 1

  property color textColor: "#c0caf5"
  property color accentColor: "#9ece6a"
  property color warnColor: "#e0af68"
  property color critColor: "#f7768e"
  property color bgColor: "#1a1b26"
  property color borderColor: "#414868"
  property string fontFamily: "sans-serif"
  property string iconFamily: "monospace"
  property int cornerRadius: 8
  property int bodySize: 13
  property int captionSize: 11
  property var trFn: function(k) { return k }
  property var fmtMemFn: function(mb) { return mb + "M" }

  // Graph mode: "cpuram" | "memgpu" | "io"
  property string graphMode: "cpuram"
  property int hoverIdx: -1
  property bool nameInputOpen: false

  signal backRequested()
  signal popOutRequested()
  signal closeRequested()
  signal toggleFollowName(bool on, string nameQuery)
  signal actionRequested(string verb, var targetObj)
  signal pidActionRequested(string verb, var memberObj)

  function tr(k) { return trFn ? trFn(k) : k }
  function dim(a) { return Qt.rgba(textColor.r, textColor.g, textColor.b, a) }
  function fmtKb(kb) {
    var n = Number(kb) || 0
    if (n <= 0) return "0K"
    if (n < 1024) return Math.round(n) + "K"
    if (n < 10240) return (n / 1024).toFixed(1) + "M"
    if (n < 1048576) return Math.round(n / 1024) + "M"
    return (n / 1048576).toFixed(2) + "G"
  }
  function fmtBytes(b) {
    if (b === null || b === undefined) return "—"
    var n = Number(b)
    if (!isFinite(n) || n < 0) return "—"
    if (n < 1024) return Math.round(n) + " B"
    if (n < 1048576) return (n / 1024).toFixed(1) + " KB"
    if (n < 1073741824) return (n / 1048576).toFixed(1) + " MB"
    return (n / 1073741824).toFixed(2) + " GB"
  }
  function fmtRate(kbs) {
    var n = Number(kbs) || 0
    if (n < 0.1) return "0 KB/s"
    if (n < 1024) return (n < 10 ? n.toFixed(1) : Math.round(n)) + " KB/s"
    return (n / 1024).toFixed(2) + " MB/s"
  }
  function fmtUptime(s) {
    var n = Math.max(0, Math.floor(Number(s) || 0))
    var d = Math.floor(n / 86400)
    var h = Math.floor((n % 86400) / 3600)
    var m = Math.floor((n % 3600) / 60)
    var sec = n % 60
    if (d > 0) return d + "d " + h + "h " + m + "m"
    if (h > 0) return h + "h " + m + "m " + sec + "s"
    if (m > 0) return m + "m " + sec + "s"
    return sec + "s"
  }
  function fmtNum(v) {
    if (v === null || v === undefined) return "—"
    var n = Number(v)
    if (!isFinite(n)) return "—"
    if (n >= 1000000) return (n / 1000000).toFixed(2) + "M"
    if (n >= 10000) return (n / 1000).toFixed(1) + "k"
    return String(Math.round(n))
  }
  function fmtSlack(ns) {
    if (ns === null || ns === undefined) return "—"
    var n = Number(ns)
    if (!isFinite(n)) return "—"
    if (n >= 1000000) return (n / 1000000).toFixed(1) + " ms"
    if (n >= 1000) return Math.round(n / 1000) + " µs"
    return n + " ns"
  }
  function stateLabel(st, frozen) {
    if (frozen || st === "T") return tr("pausedTag")
    if (st === "R") return tr("stateRunning")
    if (st === "S") return tr("stateSleeping")
    if (st === "D") return tr("stateDisk")
    if (st === "Z") return tr("stateZombie")
    return st || "?"
  }
  function stateTint(st, frozen) {
    if (frozen || st === "T") return accentColor
    if (st === "R") return warnColor
    if (st === "D" || st === "Z") return critColor
    return dim(0.65)
  }

  // Computed summary stats over history
  readonly property var stats: {
    var h = view.history || []
    var n = h.length
    if (n === 0) return { cpuAvg: 0, cpuPeak: 0, memAvg: 0, memPeak: 0, gpuPeak: 0, ioPeak: 0 }
    var cSum = 0, cMax = 0, mSum = 0, mMax = 0, gMax = 0, ioMax = 0
    for (var i = 0; i < n; i++) {
      var s = h[i]
      var c = Number(s.cpu) || 0
      var m = Number(s.pssMb) || 0
      var g = Number(s.gpuMb) || 0
      var io = (Number(s.readKbs) || 0) + (Number(s.writeKbs) || 0)
      cSum += c; if (c > cMax) cMax = c
      mSum += m; if (m > mMax) mMax = m
      if (g > gMax) gMax = g
      if (io > ioMax) ioMax = io
    }
    return {
      cpuAvg: cSum / n, cpuPeak: cMax,
      memAvg: mSum / n, memPeak: mMax,
      gpuPeak: gMax, ioPeak: ioMax
    }
  }

  onHistoryChanged: if (view.visible) histCanvas.requestPaint()
  onGraphModeChanged: if (view.visible) histCanvas.requestPaint()
  onHoverIdxChanged: if (view.visible) histCanvas.requestPaint()
  onVisibleChanged: if (view.visible) histCanvas.requestPaint()

  component StatCard: Rectangle {
    id: sc
    property string heading: ""
    default property alias body: scCol.data
    implicitHeight: scWrap.implicitHeight + 14
    radius: Math.max(0, view.cornerRadius - 2)
    color: view.dim(0.04)
    border.color: view.dim(0.13)
    border.width: 1
    Column {
      id: scWrap
      width: parent.width - 16
      anchors.centerIn: parent
      spacing: 5
      Text {
        textFormat: Text.PlainText
        visible: sc.heading !== ""
        text: sc.heading
        color: view.dim(0.60)
        font.family: view.fontFamily
        font.pixelSize: view.captionSize - 1
        font.bold: true
      }
      Column {
        id: scCol
        width: parent.width
        spacing: 4
      }
    }
  }

  component KvRow: RowLayout {
    property string k: ""
    property string v: "—"
    property color vColor: view.textColor
    property bool boldVal: false
    width: parent ? parent.width : 0
    spacing: 6
    Text {
      textFormat: Text.PlainText
      Layout.fillWidth: true
      text: parent.k
      color: view.dim(0.62)
      font.family: view.fontFamily
      font.pixelSize: view.captionSize - 1
      elide: Text.ElideRight
    }
    Text {
      textFormat: Text.PlainText
      text: parent.v
      color: parent.vColor
      font.family: view.fontFamily
      font.pixelSize: view.captionSize - 1
      font.bold: parent.boldVal
    }
  }

  ColumnLayout {
    anchors.fill: parent
    spacing: 8

    // --- Header: Back + Process identity + Follow-by-name + Pop-out + actions ---
    RowLayout {
      Layout.fillWidth: true
      spacing: 6

      Rectangle {
        visible: !view.poppedOut
        implicitWidth: backLbl.implicitWidth + 14
        implicitHeight: 24
        radius: Math.max(0, view.cornerRadius - 2)
        color: backMa.containsMouse ? view.dim(0.12) : view.dim(0.05)
        border.color: view.dim(0.18)
        border.width: 1
        Text {
          id: backLbl
          textFormat: Text.PlainText
          anchors.centerIn: parent
          text: "← " + view.tr("inspectBack")
          color: view.textColor
          font.family: view.fontFamily
          font.pixelSize: view.captionSize
          font.bold: true
        }
        MouseArea {
          id: backMa
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: view.backRequested()
        }
      }

      Column {
        Layout.fillWidth: true
        spacing: 1
        RowLayout {
          width: parent.width
          spacing: 5
          Text {
            textFormat: Text.PlainText
            Layout.fillWidth: true
            Layout.maximumWidth: Math.ceil(implicitWidth)
            text: (view.detail && view.detail.name)
                  ? String(view.detail.name)
                  : (view.followName !== "" ? view.followName : "…")
            color: view.textColor
            font.family: view.fontFamily
            font.pixelSize: view.bodySize
            font.bold: true
            elide: Text.ElideRight
          }
          Rectangle {
            visible: !!view.detail && view.detail.pid > 0 && !view.waiting
            implicitWidth: pidTxt.implicitWidth + 10
            implicitHeight: 16
            radius: 4
            color: view.dim(0.08)
            Text {
              id: pidTxt
              textFormat: Text.PlainText
              anchors.centerIn: parent
              text: view.detail ? ("PID " + view.detail.pid) : ""
              color: view.dim(0.75)
              font.family: view.fontFamily
              font.pixelSize: view.captionSize - 2
            }
          }
          Rectangle {
            visible: !!view.detail || view.waiting
            readonly property color sc: view.waiting
              ? view.accentColor
              : (view.alive
                 ? view.stateTint(view.detail ? view.detail.state : "", view.detail ? !!view.detail.frozen : false)
                 : view.critColor)
            implicitWidth: stTxt.implicitWidth + 10
            implicitHeight: 16
            radius: 4
            color: Qt.rgba(sc.r, sc.g, sc.b, 0.16)
            border.color: Qt.rgba(sc.r, sc.g, sc.b, 0.50)
            border.width: 1
            Text {
              id: stTxt
              textFormat: Text.PlainText
              anchors.centerIn: parent
              text: view.waiting
                ? view.tr("inspectWaiting")
                : (view.alive
                   ? view.stateLabel(view.detail ? view.detail.state : "", view.detail ? !!view.detail.frozen : false)
                   : view.tr("inspectExited"))
              color: parent.sc
              font.family: view.fontFamily
              font.pixelSize: view.captionSize - 2
              font.bold: true
            }
          }
          Rectangle {
            visible: view.followByName && view.runCount > 1
            implicitWidth: runsTxt.implicitWidth + 10
            implicitHeight: 16
            radius: 4
            color: Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.12)
            border.color: Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.35)
            border.width: 1
            Text {
              id: runsTxt
              textFormat: Text.PlainText
              anchors.centerIn: parent
              text: "↻ " + view.runCount + " " + view.tr("inspectRuns")
              color: view.accentColor
              font.family: view.fontFamily
              font.pixelSize: view.captionSize - 2
              font.bold: true
            }
          }
          Item { Layout.fillWidth: true; height: 1 }
        }
        Text {
          textFormat: Text.PlainText
          width: parent.width
          visible: text !== ""
          text: view.waiting
                ? (view.tr("inspectFollowName") + ": " + view.followName)
                : (view.detail
                   ? ((view.detail.unit ? view.detail.unit + "  ·  " : "")
                      + (view.detail.procs || 1) + " " + view.tr("procs")
                      + "  ·  " + (view.detail.threads || 1) + " " + view.tr("inspectThreads")
                      + "  ·  " + view.fmtUptime(view.detail.uptime_s))
                   : "")
          color: view.dim(0.58)
          font.family: view.fontFamily
          font.pixelSize: view.captionSize - 1
          elide: Text.ElideRight
        }
      }

      // Magnifying glass button: follow process continuously by NAME across restarts
      Rectangle {
        id: followBtn
        implicitWidth: 26; implicitHeight: 24
        radius: Math.max(0, view.cornerRadius - 2)
        color: view.followByName
               ? Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.22)
               : (followMa.containsMouse ? view.dim(0.12) : view.dim(0.06))
        border.color: view.followByName
                      ? Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.65)
                      : view.dim(0.16)
        border.width: 1
        Text {
          textFormat: Text.PlainText
          anchors.centerIn: parent
          text: "\uDB80\uDF49"
          color: view.followByName ? view.accentColor : view.textColor
          font.family: view.iconFamily
          font.pixelSize: 13
        }
        MouseArea {
          id: followMa
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: {
            if (!view.followByName) {
              var defName = view.followName !== ""
                ? view.followName
                : (view.detail && view.detail.name ? String(view.detail.name) : "")
              view.nameInputOpen = true
              followEdit.text = defName
              view.toggleFollowName(true, defName)
              followEdit.forceActiveFocus()
            } else {
              view.nameInputOpen = !view.nameInputOpen
              if (view.nameInputOpen) {
                followEdit.text = view.followName
                followEdit.forceActiveFocus()
              }
            }
          }
        }
      }

      // Pop-out / Share button ("sacar" to separate floating window)
      Rectangle {
        visible: !view.poppedOut
        implicitWidth: 26; implicitHeight: 24
        radius: Math.max(0, view.cornerRadius - 2)
        color: popMa.containsMouse
               ? Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.22)
               : view.dim(0.06)
        border.color: popMa.containsMouse
                      ? Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.55)
                      : view.dim(0.16)
        border.width: 1
        Text {
          textFormat: Text.PlainText
          anchors.centerIn: parent
          text: "\uDB80\uDFCC"
          color: popMa.containsMouse ? view.accentColor : view.textColor
          font.family: view.iconFamily
          font.pixelSize: 13
        }
        MouseArea {
          id: popMa
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: view.popOutRequested()
        }
      }

      // Live action buttons for owned non-protected processes
      Row {
        visible: !!view.detail && view.alive && !view.waiting && !!view.detail.owned && !view.detail.protected
        spacing: 4
        Rectangle {
          visible: view.canFocus
          implicitWidth: 24; implicitHeight: 24
          radius: Math.max(0, view.cornerRadius - 2)
          color: focMa.containsMouse ? Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.18) : view.dim(0.06)
          Text {
            textFormat: Text.PlainText
            anchors.centerIn: parent
            text: "\uDB80\uDFCC"
            color: view.textColor
            font.family: view.iconFamily
            font.pixelSize: 13
          }
          MouseArea {
            id: focMa; anchors.fill: parent; hoverEnabled: true; cursorShape: Qt.PointingHandCursor
            onClicked: view.actionRequested("focus", view.detail)
          }
        }
        Rectangle {
          implicitWidth: 24; implicitHeight: 24
          radius: Math.max(0, view.cornerRadius - 2)
          readonly property bool frz: !!view.detail && !!view.detail.frozen
          color: prMa.containsMouse ? Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.22) : view.dim(0.06)
          Text {
            textFormat: Text.PlainText
            anchors.centerIn: parent
            text: parent.frz ? "\uDB81\uDC0A" : "\uDB80\uDFE4"
            color: parent.frz ? view.accentColor : view.textColor
            font.family: view.iconFamily
            font.pixelSize: 13
          }
          MouseArea {
            id: prMa; anchors.fill: parent; hoverEnabled: true; cursorShape: Qt.PointingHandCursor
            onClicked: view.actionRequested(parent.frz ? "thaw" : "freeze", view.detail)
          }
        }
        Rectangle {
          implicitWidth: 24; implicitHeight: 24
          radius: Math.max(0, view.cornerRadius - 2)
          color: klMa.containsMouse ? Qt.rgba(view.critColor.r, view.critColor.g, view.critColor.b, 0.22) : view.dim(0.06)
          Text {
            textFormat: Text.PlainText
            anchors.centerIn: parent
            text: "\uDB80\uDD56"
            color: view.critColor
            font.family: view.iconFamily
            font.pixelSize: 13
          }
          MouseArea {
            id: klMa; anchors.fill: parent; hoverEnabled: true; cursorShape: Qt.PointingHandCursor
            onClicked: view.actionRequested("kill", view.detail)
          }
        }
      }

      // Close button when popped out into a standalone floating window
      Rectangle {
        visible: view.poppedOut
        implicitWidth: 24; implicitHeight: 24
        radius: Math.max(0, view.cornerRadius - 2)
        color: clsMa.containsMouse ? Qt.rgba(view.critColor.r, view.critColor.g, view.critColor.b, 0.22) : view.dim(0.06)
        Text {
          textFormat: Text.PlainText
          anchors.centerIn: parent
          text: "×"
          color: clsMa.containsMouse ? view.critColor : view.textColor
          font.family: view.fontFamily
          font.pixelSize: 14
          font.bold: true
        }
        MouseArea {
          id: clsMa; anchors.fill: parent; hoverEnabled: true; cursorShape: Qt.PointingHandCursor
          onClicked: view.closeRequested()
        }
      }
    }

    // --- Compact Follow-by-Name bar (toggled by magnifying glass button) ---
    Rectangle {
      visible: view.nameInputOpen
      Layout.fillWidth: true
      implicitHeight: 30
      radius: Math.max(0, view.cornerRadius - 2)
      color: Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.08)
      border.color: Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.42)
      border.width: 1
      RowLayout {
        anchors.fill: parent
        anchors.leftMargin: 8
        anchors.rightMargin: 6
        spacing: 6
        Text {
          textFormat: Text.PlainText
          text: "\uDB80\uDF49"
          color: view.accentColor
          font.family: view.iconFamily
          font.pixelSize: 12
        }
        TextInput {
          id: followEdit
          Layout.fillWidth: true
          color: view.textColor
          font.family: view.fontFamily
          font.pixelSize: view.captionSize
          clip: true
          maximumLength: 128
          selectByMouse: true
          Text {
            textFormat: Text.PlainText
            anchors.fill: parent
            verticalAlignment: Text.AlignVCenter
            visible: followEdit.text.length === 0
            text: view.tr("inspectFollowPlaceholder")
            color: view.dim(0.45)
            font.family: view.fontFamily
            font.pixelSize: view.captionSize - 1
            elide: Text.ElideRight
          }
          Keys.onReturnPressed: {
            var q = followEdit.text.trim()
            if (q !== "") {
              view.toggleFollowName(true, q)
              view.nameInputOpen = false
            }
          }
          Keys.onEscapePressed: view.nameInputOpen = false
        }
        Rectangle {
          implicitWidth: applyFollowLbl.implicitWidth + 12
          implicitHeight: 20
          radius: 4
          color: Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.22)
          border.color: Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.55)
          border.width: 1
          Text {
            id: applyFollowLbl
            textFormat: Text.PlainText
            anchors.centerIn: parent
            text: view.tr("inspectApply")
            color: view.accentColor
            font.family: view.fontFamily
            font.pixelSize: view.captionSize - 2
            font.bold: true
          }
          MouseArea {
            anchors.fill: parent
            cursorShape: Qt.PointingHandCursor
            onClicked: {
              var q = followEdit.text.trim()
              if (q !== "") {
                view.toggleFollowName(true, q)
                view.nameInputOpen = false
              }
            }
          }
        }
        Rectangle {
          visible: view.followByName
          implicitWidth: 20; implicitHeight: 20
          radius: 4
          color: stopFMa.containsMouse ? Qt.rgba(view.critColor.r, view.critColor.g, view.critColor.b, 0.22) : "transparent"
          Text {
            textFormat: Text.PlainText
            anchors.centerIn: parent
            text: "×"
            color: view.dim(0.75)
            font.family: view.fontFamily
            font.pixelSize: 12
            font.bold: true
          }
          MouseArea {
            id: stopFMa
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: {
              view.toggleFollowName(false, "")
              view.nameInputOpen = false
            }
          }
        }
      }
    }

    // --- Scrollable body: Large live graph + detailed cards + process tree ---
    Flickable {
      id: detFlick
      Layout.fillWidth: true
      Layout.fillHeight: true
      clip: true
      contentWidth: width
      contentHeight: detCol.implicitHeight
      boundsBehavior: Flickable.StopAtBounds

      Column {
        id: detCol
        width: detFlick.width - (detFlick.contentHeight > detFlick.height ? 8 : 0)
        spacing: 8

        // === LARGE HISTORICAL GRAPH CARD ===
        Rectangle {
          width: parent.width
          implicitHeight: graphCardCol.implicitHeight + 16
          radius: Math.max(0, view.cornerRadius - 2)
          color: view.dim(0.04)
          border.color: view.dim(0.14)
          border.width: 1

          Column {
            id: graphCardCol
            width: parent.width - 16
            anchors.centerIn: parent
            spacing: 6

            // Top bar: live KPI summary + mode switch pills
            RowLayout {
              width: parent.width
              spacing: 6

              // Live pulsing dot
              Rectangle {
                width: 7; height: 7; radius: 3.5
                color: view.alive ? view.accentColor : view.critColor
              }
              Text {
                textFormat: Text.PlainText
                text: view.tr("inspectHistory") + "  ·  " + (view.history ? view.history.length : 0) + "s"
                color: view.dim(0.70)
                font.family: view.fontFamily
                font.pixelSize: view.captionSize - 1
                font.bold: true
              }
              Item { Layout.fillWidth: true; height: 1 }

              Row {
                spacing: 3
                Repeater {
                  model: [
                    { key: "cpuram", label: "CPU + RAM" },
                    { key: "memgpu", label: "RAM + GPU" },
                    { key: "io",     label: "I/O" }
                  ]
                  delegate: Rectangle {
                    required property var modelData
                    readonly property bool on: view.graphMode === modelData.key
                    implicitWidth: gmLbl.implicitWidth + 10
                    implicitHeight: 19
                    radius: 4
                    color: on ? Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.20)
                              : (gmMa.containsMouse ? view.dim(0.08) : "transparent")
                    border.color: on ? Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.55) : view.dim(0.14)
                    border.width: 1
                    Text {
                      id: gmLbl
                      textFormat: Text.PlainText
                      anchors.centerIn: parent
                      text: parent.modelData.label
                      color: parent.on ? view.accentColor : view.dim(0.70)
                      font.family: view.fontFamily
                      font.pixelSize: view.captionSize - 2
                      font.bold: parent.on
                    }
                    MouseArea {
                      id: gmMa
                      anchors.fill: parent
                      hoverEnabled: true
                      cursorShape: Qt.PointingHandCursor
                      onClicked: view.graphMode = parent.modelData.key
                    }
                  }
                }
              }
            }

            // KPI readout strip: Now / Avg / Peak
            RowLayout {
              width: parent.width
              spacing: 10
              Text {
                textFormat: Text.PlainText
                text: "CPU " + view.liveCpuPct.toFixed(1) + "%"
                      + "  (" + view.tr("inspectAvg") + " " + view.stats.cpuAvg.toFixed(1) + "% · "
                      + view.tr("inspectPeak") + " " + view.stats.cpuPeak.toFixed(1) + "%)"
                color: view.accentColor
                font.family: view.fontFamily
                font.pixelSize: view.captionSize - 1
                font.bold: true
              }
              Item { Layout.fillWidth: true; height: 1 }
              Text {
                textFormat: Text.PlainText
                text: "PSS " + view.fmtKb(view.detail ? view.detail.pss_kb : 0)
                      + (view.detail && (view.detail.gpu_mb || 0) > 0 ? (" · GPU " + view.fmtMemFn(view.detail.gpu_mb)) : "")
                      + " · " + view.tr("inspectPeak") + " " + view.fmtKb(view.stats.memPeak * 1024)
                color: view.warnColor
                font.family: view.fontFamily
                font.pixelSize: view.captionSize - 1
                font.bold: true
              }
            }

            // Large interactive historical Canvas (156 px tall)
            Item {
              width: parent.width
              height: 156

              Canvas {
                id: histCanvas
                anchors.fill: parent
                renderTarget: Canvas.FramebufferObject

                function drawCurve(ctx, pts, x0, y0, pw, ph, maxV, strokeCol, fillAlpha, dashed) {
                  if (pts.length === 0) return
                  var n = pts.length
                  var slots = Math.max(n, 30)
                  var xStep = pw / Math.max(1, slots - 1)
                  var xs = [], ys = []
                  for (var i = 0; i < n; i++) {
                    var idx = slots - n + i
                    var x = x0 + idx * xStep
                    var frac = maxV > 0 ? Math.max(0, Math.min(1, pts[i] / maxV)) : 0
                    var y = y0 + ph - frac * (ph - 4) - 2
                    xs.push(x); ys.push(y)
                  }
                  ctx.save()
                  if (dashed && ctx.setLineDash) ctx.setLineDash([4, 3])
                  ctx.beginPath()
                  ctx.moveTo(xs[0], ys[0])
                  if (n === 1) {
                    ctx.lineTo(xs[0] + 1, ys[0])
                  } else {
                    for (var j = 0; j < n - 1; j++) {
                      var mx = (xs[j] + xs[j + 1]) * 0.5
                      ctx.bezierCurveTo(mx, ys[j], mx, ys[j + 1], xs[j + 1], ys[j + 1])
                    }
                  }
                  ctx.strokeStyle = strokeCol
                  ctx.lineWidth = dashed ? 1.6 : 2.0
                  ctx.stroke()

                  if (fillAlpha > 0 && n >= 2) {
                    ctx.lineTo(xs[n - 1], y0 + ph)
                    ctx.lineTo(xs[0], y0 + ph)
                    ctx.closePath()
                    var grad = ctx.createLinearGradient(0, y0, 0, y0 + ph)
                    grad.addColorStop(0.0, Qt.rgba(strokeCol.r, strokeCol.g, strokeCol.b, fillAlpha))
                    grad.addColorStop(1.0, Qt.rgba(strokeCol.r, strokeCol.g, strokeCol.b, 0.01))
                    ctx.fillStyle = grad
                    ctx.fill()
                  }
                  // Latest sample dot
                  if (ctx.setLineDash) ctx.setLineDash([])
                  ctx.beginPath()
                  ctx.arc(xs[n - 1], ys[n - 1], 3.0, 0, Math.PI * 2)
                  ctx.fillStyle = strokeCol
                  ctx.fill()
                  ctx.restore()
                }

                onPaint: {
                  var ctx = getContext("2d")
                  ctx.clearRect(0, 0, width, height)
                  var gutter = 48
                  var x0 = 4, y0 = 6
                  var pw = Math.max(40, width - gutter - 8)
                  var ph = Math.max(40, height - 14)

                  // Subtle plot background + horizontal gridlines (100%, 50%, 0%)
                  ctx.fillStyle = Qt.rgba(view.textColor.r, view.textColor.g, view.textColor.b, 0.025)
                  ctx.fillRect(x0, y0, pw, ph)
                  ctx.strokeStyle = Qt.rgba(view.textColor.r, view.textColor.g, view.textColor.b, 0.10)
                  ctx.lineWidth = 1
                  for (var g = 0; g <= 2; g++) {
                    var gy = Math.round(y0 + ph * (g / 2.0)) + 0.5
                    ctx.beginPath()
                    ctx.moveTo(x0, gy)
                    ctx.lineTo(x0 + pw, gy)
                    ctx.stroke()
                  }

                  var h = view.history || []
                  var n = h.length
                  var s1 = [], s2 = []
                  var max1 = 10, max2 = 16
                  var unit1 = "%", unit2 = "M"
                  var col1 = view.accentColor, col2 = view.warnColor

                  if (view.graphMode === "cpuram") {
                    for (var i = 0; i < n; i++) {
                      var c = Number(h[i].cpu) || 0
                      var m = Number(h[i].pssMb) || 0
                      s1.push(c); s2.push(m)
                      if (c > max1) max1 = c
                      if (m > max2) max2 = m
                    }
                    // Nice auto-scale ceilings so small processes (e.g. 2.5% CPU) read crisply
                    max1 = max1 <= 5 ? 5 : (max1 <= 10 ? 10 : (max1 <= 25 ? 25 : (max1 <= 50 ? 50 : Math.ceil(max1 / 25) * 25)))
                    max2 = Math.max(10, Math.ceil((max2 * 1.2) / 10) * 10)
                    unit1 = "%"; unit2 = "M"
                    col1 = view.accentColor; col2 = view.warnColor
                  } else if (view.graphMode === "memgpu") {
                    for (var j = 0; j < n; j++) {
                      var pss = Number(h[j].pssMb) || 0
                      var gpu = Number(h[j].gpuMb) || 0
                      s1.push(pss); s2.push(gpu)
                      if (pss > max1) max1 = pss
                      if (gpu > max2) max2 = gpu
                    }
                    var combinedMax = Math.max(10, Math.ceil((Math.max(max1, max2) * 1.2) / 10) * 10)
                    max1 = combinedMax; max2 = combinedMax
                    unit1 = "M"; unit2 = "M"
                    col1 = view.warnColor; col2 = view.accentColor
                  } else {
                    for (var k = 0; k < n; k++) {
                      var rk = Number(h[k].readKbs) || 0
                      var wk = Number(h[k].writeKbs) || 0
                      s1.push(rk); s2.push(wk)
                      if (rk > max1) max1 = rk
                      if (wk > max2) max2 = wk
                    }
                    var ioCeiling = Math.max(64, Math.ceil((Math.max(max1, max2) * 1.25) / 64) * 64)
                    max1 = ioCeiling; max2 = ioCeiling
                    unit1 = "K/s"; unit2 = "K/s"
                    col1 = view.accentColor; col2 = view.critColor
                  }

                  drawCurve(ctx, s2, x0, y0, pw, ph, max2, col2, 0.08, true)
                  drawCurve(ctx, s1, x0, y0, pw, ph, max1, col1, 0.24, false)

                  // Draw subtle vertical dashed markers where the process restarted (Follow-by-Name)
                  if (n > 1) {
                    var rSlots = Math.max(n, 30)
                    var rStep = pw / Math.max(1, rSlots - 1)
                    ctx.save()
                    if (ctx.setLineDash) ctx.setLineDash([3, 3])
                    ctx.strokeStyle = Qt.rgba(view.accentColor.r, view.accentColor.g, view.accentColor.b, 0.55)
                    ctx.lineWidth = 1
                    for (var ri = 0; ri < n; ri++) {
                      if (h[ri] && h[ri].restart) {
                        var rx = Math.round(x0 + (rSlots - n + ri) * rStep) + 0.5
                        ctx.beginPath()
                        ctx.moveTo(rx, y0)
                        ctx.lineTo(rx, y0 + ph)
                        ctx.stroke()
                      }
                    }
                    ctx.restore()
                  }

                  // Right axis labels
                  ctx.font = (view.captionSize - 2) + "px " + view.fontFamily
                  ctx.textAlign = "right"
                  ctx.fillStyle = Qt.rgba(col1.r, col1.g, col1.b, 0.85)
                  ctx.fillText(Math.round(max1) + unit1, width - 2, y0 + 9)
                  ctx.fillStyle = Qt.rgba(view.textColor.r, view.textColor.g, view.textColor.b, 0.50)
                  ctx.fillText(Math.round(max1 / 2) + unit1, width - 2, y0 + ph / 2 + 3)
                  ctx.fillText("0", width - 2, y0 + ph)

                  // Hover crosshair
                  if (view.hoverIdx >= 0 && view.hoverIdx < n) {
                    var slots = Math.max(n, 30)
                    var xStep = pw / Math.max(1, slots - 1)
                    var hx = Math.round(x0 + (slots - n + view.hoverIdx) * xStep) + 0.5
                    ctx.strokeStyle = Qt.rgba(view.textColor.r, view.textColor.g, view.textColor.b, 0.40)
                    ctx.lineWidth = 1
                    ctx.beginPath()
                    ctx.moveTo(hx, y0)
                    ctx.lineTo(hx, y0 + ph)
                    ctx.stroke()
                  }
                }
              }

              // Hover tracker for historical inspection
              MouseArea {
                anchors.fill: parent
                hoverEnabled: true
                onPositionChanged: function(mouse) {
                  var h = view.history || []
                  var n = h.length
                  if (n === 0) { view.hoverIdx = -1; return }
                  var pw = Math.max(40, width - 56)
                  var slots = Math.max(n, 30)
                  var frac = Math.max(0, Math.min(1, (mouse.x - 4) / pw))
                  var slot = Math.round(frac * (slots - 1))
                  var idx = slot - (slots - n)
                  view.hoverIdx = (idx >= 0 && idx < n) ? idx : -1
                }
                onExited: view.hoverIdx = -1
              }

              // Floating hover tooltip readout
              Rectangle {
                visible: view.hoverIdx >= 0 && view.history && view.hoverIdx < view.history.length
                readonly property var pt: visible ? view.history[view.hoverIdx] : null
                anchors.left: parent.left
                anchors.top: parent.top
                anchors.leftMargin: 8
                anchors.topMargin: 6
                implicitWidth: hovTxt.implicitWidth + 12
                implicitHeight: hovTxt.implicitHeight + 6
                radius: 4
                color: Qt.rgba(view.bgColor.r, view.bgColor.g, view.bgColor.b, 0.92)
                border.color: view.dim(0.28)
                border.width: 1
                Text {
                  id: hovTxt
                  textFormat: Text.PlainText
                  anchors.centerIn: parent
                  text: parent.pt
                    ? ("-" + (view.history.length - 1 - view.hoverIdx) + "s  ·  CPU "
                       + (Number(parent.pt.cpu) || 0).toFixed(1) + "%  ·  PSS "
                       + view.fmtKb((Number(parent.pt.pssMb) || 0) * 1024)
                       + ((Number(parent.pt.gpuMb) || 0) > 0 ? ("  ·  GPU " + view.fmtMemFn(parent.pt.gpuMb)) : "")
                       + (((Number(parent.pt.readKbs) || 0) + (Number(parent.pt.writeKbs) || 0)) >= 0.5
                          ? ("  ·  I/O " + view.fmtRate((Number(parent.pt.readKbs) || 0) + (Number(parent.pt.writeKbs) || 0)))
                          : ""))
                    : ""
                  color: view.textColor
                  font.family: view.fontFamily
                  font.pixelSize: view.captionSize - 2
                }
              }
            }

            // Legend row
            RowLayout {
              width: parent.width
              spacing: 12
              Row {
                spacing: 4
                Rectangle { width: 10; height: 2.5; anchors.verticalCenter: parent.verticalCenter; color: view.graphMode === "memgpu" ? view.warnColor : view.accentColor }
                Text {
                  textFormat: Text.PlainText
                  text: view.graphMode === "cpuram" ? "CPU %" : (view.graphMode === "memgpu" ? "PSS RAM" : view.tr("inspectRead"))
                  color: view.dim(0.65)
                  font.family: view.fontFamily
                  font.pixelSize: view.captionSize - 2
                }
              }
              Row {
                spacing: 4
                Rectangle { width: 10; height: 2; anchors.verticalCenter: parent.verticalCenter; color: view.graphMode === "io" ? view.critColor : (view.graphMode === "memgpu" ? view.accentColor : view.warnColor) }
                Text {
                  textFormat: Text.PlainText
                  text: view.graphMode === "cpuram" ? "PSS RAM (dashed)" : (view.graphMode === "memgpu" ? "GPU VRAM/UMA" : view.tr("inspectWrite"))
                  color: view.dim(0.65)
                  font.family: view.fontFamily
                  font.pixelSize: view.captionSize - 2
                }
              }
              Item { Layout.fillWidth: true; height: 1 }
              Text {
                textFormat: Text.PlainText
                text: view.tr("inspectHoverHint")
                color: view.dim(0.45)
                font.family: view.fontFamily
                font.pixelSize: view.captionSize - 2
              }
            }
          }
        }

        // === 2-COLUMN DEEP TELEMETRY GRID ===
        RowLayout {
          width: parent.width
          spacing: 8

          // Left: Memory breakdown
          StatCard {
            Layout.fillWidth: true
            Layout.alignment: Qt.AlignTop
            heading: view.tr("inspectMemory")

            // Segmented USS / Shared / GPU / Swap bar
            Rectangle {
              width: parent.width
              height: 6
              radius: 3
              color: view.dim(0.10)
              clip: true
              readonly property real totalKb: Math.max(1,
                (view.detail ? (Number(view.detail.uss_kb) || 0) : 0)
                + (view.detail ? (Number(view.detail.shared_kb) || 0) : 0)
                + (view.detail ? (Number(view.detail.gpu_mb) || 0) * 1024 : 0)
                + (view.detail ? (Number(view.detail.swap_kb) || 0) : 0))
              Row {
                anchors.fill: parent
                Rectangle {
                  height: parent.height
                  width: parent.width * ((view.detail ? (Number(view.detail.uss_kb) || 0) : 0) / parent.parent.totalKb)
                  color: view.accentColor
                }
                Rectangle {
                  height: parent.height
                  width: parent.width * ((view.detail ? (Number(view.detail.shared_kb) || 0) : 0) / parent.parent.totalKb)
                  color: view.warnColor
                }
                Rectangle {
                  height: parent.height
                  width: parent.width * ((view.detail ? (Number(view.detail.gpu_mb) || 0) * 1024 : 0) / parent.parent.totalKb)
                  color: Qt.rgba(0.49, 0.81, 1.0, 0.9)
                }
                Rectangle {
                  height: parent.height
                  width: parent.width * ((view.detail ? (Number(view.detail.swap_kb) || 0) : 0) / parent.parent.totalKb)
                  color: view.critColor
                }
              }
            }

            KvRow { k: "PSS (Proportional)"; v: view.detail ? view.fmtKb(view.detail.pss_kb) : "—"; boldVal: true; vColor: view.warnColor }
            KvRow { k: "RSS (Resident)";     v: view.detail ? view.fmtKb(view.detail.rss_kb) : "—" }
            KvRow { k: "USS (Private)";      v: view.detail ? view.fmtKb(view.detail.uss_kb) : "—"; vColor: view.accentColor }
            KvRow { k: "Shared";             v: view.detail ? view.fmtKb(view.detail.shared_kb) : "—" }
            KvRow { k: "Anon / File / Shm";  v: view.detail ? (view.fmtKb(view.detail.anon_kb) + " / " + view.fmtKb(view.detail.file_kb) + " / " + view.fmtKb(view.detail.shmem_kb)) : "—" }
            KvRow { k: "Swap / SwapPss";     v: view.detail ? (view.fmtKb(view.detail.swap_kb) + " / " + view.fmtKb(view.detail.swap_pss_kb)) : "—" }
            KvRow { k: "GPU VRAM / UMA";     v: view.detail ? view.fmtMemFn(view.detail.gpu_mb || 0) : "—"; vColor: (view.detail && (view.detail.gpu_mb || 0) > 0) ? view.accentColor : view.dim(0.60) }
            KvRow { k: view.tr("inspectFaults"); v: view.detail ? (view.fmtNum(view.detail.minflt) + " / " + view.fmtNum(view.detail.majflt)) : "—" }
            KvRow { k: "OOM score / adj";    v: view.detail && view.detail.oom_score !== null ? (view.detail.oom_score + " / " + (view.detail.oom_score_adj !== null ? view.detail.oom_score_adj : 0)) : "—" }
            KvRow { visible: !!view.detail && view.detail.mem_high_mb !== null; k: "cgroup memory.high"; v: view.detail && view.detail.mem_high_mb !== null ? view.fmtMemFn(view.detail.mem_high_mb) : "—"; vColor: view.warnColor }
          }

          // Right: CPU, Scheduler & I/O
          StatCard {
            Layout.fillWidth: true
            Layout.alignment: Qt.AlignTop
            heading: view.tr("inspectCpuIo")

            KvRow { k: "CPU (live)";          v: view.liveCpuPct.toFixed(1) + "%"; boldVal: true; vColor: view.accentColor }
            KvRow { k: "User / Sys time";     v: view.detail ? (Number(view.detail.utime_s || 0).toFixed(1) + "s / " + Number(view.detail.stime_s || 0).toFixed(1) + "s") : "—" }
            KvRow { k: view.tr("inspectThreads"); v: view.detail ? (view.detail.threads + " (" + view.detail.procs + " " + view.tr("procs") + ")") : "—" }
            KvRow { k: "Nice / Timerslack";   v: view.detail ? (view.detail.nice + " / " + view.fmtSlack(view.detail.timerslack_ns)) : "—" }
            KvRow { k: view.tr("inspectCtxt"); v: view.detail ? (view.fmtNum(view.detail.voluntary_ctxt) + " / " + view.fmtNum(view.detail.nonvoluntary_ctxt)) : "—" }
            KvRow { k: view.tr("inspectCtxtRate"); v: Math.round(view.liveCtxtRate) + " /s" }
            KvRow { k: view.tr("inspectFds");  v: view.detail && view.detail.fd_count !== null ? String(view.detail.fd_count) : "—" }
            KvRow { k: view.tr("inspectIoRate"); v: view.fmtRate(view.liveReadKbs) + " · " + view.fmtRate(view.liveWriteKbs); vColor: (view.liveReadKbs + view.liveWriteKbs) >= 1 ? view.warnColor : view.textColor }
            KvRow { k: view.tr("inspectIoTotal"); v: view.detail ? (view.fmtBytes(view.detail.io_read_bytes) + " / " + view.fmtBytes(view.detail.io_write_bytes)) : "—" }
            KvRow { k: "Syscalls (R / W)";    v: view.detail && view.detail.io_syscr !== null ? (view.fmtNum(view.detail.io_syscr) + " / " + view.fmtNum(view.detail.io_syscw)) : "—" }
          }
        }

        // === COMMAND & PATH CARD ===
        StatCard {
          width: parent.width
          heading: view.tr("inspectCmd")
          Text {
            textFormat: Text.PlainText
            width: parent.width
            text: (view.detail && view.detail.cmdline) ? String(view.detail.cmdline) : "—"
            color: view.dim(0.85)
            font.family: view.fontFamily
            font.pixelSize: view.captionSize - 1
            wrapMode: Text.WrapAnywhere
          }
          KvRow { visible: !!view.detail && !!view.detail.exe; k: "Binary"; v: view.detail ? String(view.detail.exe || "") : "" }
          KvRow { visible: !!view.detail && !!view.detail.cgroup; k: "Cgroup"; v: view.detail ? String(view.detail.cgroup || "") : "" }
        }

        // === PROCESS TREE / SERVICE MEMBERS ===
        StatCard {
          width: parent.width
          visible: !!view.detail && Array.isArray(view.detail.members) && view.detail.members.length > 0
          heading: view.tr("inspectMembers") + " (" + ((view.detail && view.detail.members) ? view.detail.members.length : 0) + ")"

          Repeater {
            model: (view.detail && Array.isArray(view.detail.members)) ? view.detail.members : []
            delegate: Rectangle {
              required property var modelData
              width: parent ? parent.width : 0
              implicitHeight: memRowCol.implicitHeight + 8
              radius: 4
              color: mHover.hovered ? view.dim(0.06) : view.dim(0.025)
              HoverHandler { id: mHover }

              Column {
                id: memRowCol
                width: parent.width - 10
                anchors.centerIn: parent
                spacing: 2

                RowLayout {
                  width: parent.width
                  spacing: 6
                  Text {
                    textFormat: Text.PlainText
                    text: String(modelData.pid)
                    color: view.dim(0.55)
                    font.family: view.fontFamily
                    font.pixelSize: view.captionSize - 2
                    Layout.preferredWidth: 52
                  }
                  Text {
                    textFormat: Text.PlainText
                    Layout.fillWidth: true
                    text: (modelData.role && modelData.role !== "" ? (modelData.comm + " · " + modelData.role) : modelData.comm)
                          + (modelData.threads > 1 ? (" (" + modelData.threads + "T)") : "")
                          + (modelData.fd_count !== null && modelData.fd_count !== undefined ? (" · " + modelData.fd_count + " fd") : "")
                    color: view.textColor
                    font.family: view.fontFamily
                    font.pixelSize: view.captionSize - 1
                    font.bold: view.detail && modelData.pid === view.detail.pid
                    elide: Text.ElideRight
                  }
                  Text {
                    textFormat: Text.PlainText
                    text: modelData.state || "?"
                    color: view.stateTint(modelData.state, false)
                    font.family: view.fontFamily
                    font.pixelSize: view.captionSize - 2
                    font.bold: modelData.state === "R" || modelData.state === "T" || modelData.state === "Z"
                  }
                  Text {
                    textFormat: Text.PlainText
                    readonly property real pcpu: (view.memberCpu && view.memberCpu[modelData.pid] !== undefined)
                      ? Number(view.memberCpu[modelData.pid]) : 0
                    text: pcpu >= 0.05 ? (pcpu.toFixed(1) + "%") : "0.0%"
                    color: pcpu >= 5 ? view.warnColor : (pcpu >= 0.5 ? view.accentColor : view.dim(0.50))
                    font.family: view.fontFamily
                    font.pixelSize: view.captionSize - 1
                    horizontalAlignment: Text.AlignRight
                    Layout.preferredWidth: 42
                  }
                  Text {
                    textFormat: Text.PlainText
                    text: view.fmtKb(modelData.pss_kb) + ((modelData.gpu_mb || 0) > 0 ? (" +" + modelData.gpu_mb + "G") : "")
                    color: view.dim(0.80)
                    font.family: view.fontFamily
                    font.pixelSize: view.captionSize - 1
                    font.bold: true
                    horizontalAlignment: Text.AlignRight
                    Layout.preferredWidth: 68
                  }
                }
                Text {
                  textFormat: Text.PlainText
                  visible: !!modelData.cmdline && modelData.cmdline !== ""
                  width: parent.width
                  text: String(modelData.cmdline || "")
                  color: view.dim(0.50)
                  font.family: view.fontFamily
                  font.pixelSize: view.captionSize - 2
                  elide: Text.ElideRight
                }
              }
            }
          }
        }
      }

      Rectangle {
        visible: detFlick.contentHeight > detFlick.height
        anchors.right: parent.right
        width: 3
        radius: 1.5
        y: detFlick.visibleArea.yPosition * detFlick.height
        height: Math.max(24, detFlick.visibleArea.heightRatio * detFlick.height)
        color: view.dim(0.28)
      }
    }
  }
}
