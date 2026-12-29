// Detached standalone FloatingWindow for live Process Inspector.
// Runs its own independent 1 s inspect sampler (PID or --name across restarts)
// so popped-out process graphs stay live even when the main Task Manager card
// is closed. Zero cost once closed.
pragma ComponentBehavior: Bound
import QtQuick 6.11
import Quickshell
import Quickshell.Io

FloatingWindow {
  id: win

  property string winKey: ""
  property string binDir: ""
  property string binPath: ""
  property bool placing: true
  property var initTarget: null      // { pid, start, name, hkey, canFocus }
  property var initHistory: []
  property var initDetail: null
  property bool initFollowByName: false
  property string initFollowName: ""
  property int initRunCount: 1
  property string initGraphMode: "cpuram"

  property color bgColor: "#1a1b26"
  property color textColor: "#c0caf5"
  property color accentColor: "#9ece6a"
  property color warnColor: "#e0af68"
  property color critColor: "#f7768e"
  property color borderColor: "#414868"
  property string fontFamily: "sans-serif"
  property string iconFamily: "monospace"
  property int cornerRadius: 8
  property int bodySize: 13
  property int captionSize: 11
  property var trFn: function(k) { return k }
  property var fmtMemFn: function(mb) { return mb + "M" }

  signal closeRequested(string key)
  signal actionRequested(string verb, var targetObj)

  // Live state owned by this detached window
  property var target: null
  property var detail: null
  property var history: []
  property var memberCpu: ({})
  property real liveCpuPct: 0
  property real liveReadKbs: 0
  property real liveWriteKbs: 0
  property real liveCtxtRate: 0
  property bool alive: true
  property bool waiting: false
  property bool followByName: false
  property string followName: ""
  property int runCount: 1
  property var _prevDetail: null
  property int _lastPid: 0

  readonly property string displayTitle: (win.detail && win.detail.name)
    ? String(win.detail.name)
    : (win.followName !== "" ? win.followName : (win.target && win.target.name ? String(win.target.name) : "Process"))

  title: "Omarchy Task Manager · " + win.displayTitle
  implicitWidth: 620
  implicitHeight: 580
  minimumSize: Qt.size(480, 400)
  color: "transparent"
  visible: true

  function tok(p) {
    if (!p || !(p.pid > 0)) return "0"
    return (p.start > 0) ? (p.pid + ":" + p.start) : String(p.pid)
  }
  function capped(bytes, seconds, argv) {
    return ["sh", "-c", "set -o pipefail; timeout -k 1 " + seconds + " \"$@\" 2>/dev/null | head -c " + (bytes + 1),
            "sh"].concat(argv)
  }
  function clip(text, bytes) {
    var t = text || ""
    return t.length > bytes ? "" : t
  }

  function poll() {
    if (!win.visible || win.binPath === "" || proc.running) return
    if (win.followByName && win.followName.trim() !== "") {
      proc.command = win.capped(262144, 4, [win.binPath, "inspect", "--name", win.followName.trim().slice(0, 128)])
      proc.running = true
    } else if (win.target && win.target.pid > 0 && win.alive) {
      proc.command = win.capped(262144, 4, [win.binPath, "inspect", win.tok(win.target)])
      proc.running = true
    }
  }

  Component.onCompleted: {
    win.target = win.initTarget
    win.detail = win.initDetail
    win.history = Array.isArray(win.initHistory) ? win.initHistory.slice() : []
    win.followByName = win.initFollowByName
    win.followName = win.initFollowName !== "" ? win.initFollowName
                     : (win.initTarget && win.initTarget.name ? String(win.initTarget.name) : "")
    win.runCount = Math.max(1, win.initRunCount)
    win._lastPid = (win.initDetail && win.initDetail.pid) ? win.initDetail.pid
                   : (win.initTarget && win.initTarget.pid ? win.initTarget.pid : 0)
    if (win.history.length > 0) win.liveCpuPct = Number(win.history[win.history.length - 1].cpu) || 0
    detailView.graphMode = win.initGraphMode || "cpuram"
    win.poll()
    if (win.visible && win.binDir !== "") {
      win.placing = true
      detailPlaceRetry.restart()
    } else {
      win.placing = false
    }
  }

  Timer {
    id: detailPlaceRetry
    interval: 40
    repeat: true
    property int attempts: 0
    onRunningChanged: if (running) attempts = 0
    onTriggered: {
      if (detailPlaceProc.running) return
      if (win.binDir === "" || ++attempts > 50) {
        stop()
        win.placing = false
        return
      }
      detailPlaceProc.running = true
    }
  }
  Process {
    id: detailPlaceProc
    command: ["sh", "-c", "set -o pipefail; timeout -k 1 6 \"$@\" 2>/dev/null | head -c 2049", "sh",
              "python3", "-I", "-S", win.binDir + "/task-manager-place.py",
              String(win.implicitWidth), String(win.implicitHeight), win.title, "480", "400"]
    onExited: function(code) {
      if (code === 0) {
        detailPlaceRetry.stop()
        win.placing = false
      }
    }
  }

  onVisibleChanged: {
    if (!win.visible) {
      detailPlaceRetry.stop()
      pollTimer.stop()
      win.closeRequested(win.winKey)
    }
  }

  Timer {
    id: pollTimer
    interval: 1000
    repeat: true
    running: win.visible && (win.followByName || win.alive)
    onTriggered: win.poll()
  }

  Process {
    id: proc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        if (!win.visible) return
        try {
          var d = JSON.parse(win.clip(text, 262144) || "{}")
          if (!d || d.ok !== true) {
            if (win.followByName && d && d.waiting) {
              win.waiting = true
              win.alive = true
              win._prevDetail = null
              win.liveCpuPct = 0
              win.liveReadKbs = 0
              win.liveWriteKbs = 0
              win.liveCtxtRate = 0
              win.memberCpu = ({})
              var wh = win.history.slice()
              wh.push({ ts: Date.now(), cpu: 0, pssMb: 0, rssMb: 0, gpuMb: 0, readKbs: 0, writeKbs: 0, waiting: true, restart: false })
              if (wh.length > 180) wh = wh.slice(wh.length - 180)
              win.history = wh
            } else {
              win.alive = false
              win.waiting = false
            }
            return
          }
          var wasWaiting = win.waiting
          var pidChanged = (win._lastPid > 0 && d.pid !== win._lastPid)
          var restarted = win.followByName && (wasWaiting || pidChanged)
          if (restarted) {
            win.runCount = win.runCount + 1
            win._prevDetail = null
          }
          win.waiting = false
          win.alive = true
          win._lastPid = d.pid
          win.target = { pid: d.pid, start: d.start || 0, name: d.name || "", hkey: d.hkey || "", canFocus: !!(win.target && win.target.canFocus) }

          var prev = win._prevDetail
          var cpuPct = 0
          var rKbs = 0, wKbs = 0, ctxRate = 0
          var mCpu = ({})
          if (prev && prev.pid === d.pid && d.total_jiffies > prev.total_jiffies) {
            var dSys = d.total_jiffies - prev.total_jiffies
            var dProc = Math.max(0, (d.cpu_jiffies || 0) - (prev.cpu_jiffies || 0))
            cpuPct = Math.max(0, Math.min(100, (dProc * 100.0) / dSys))
            var dtS = Math.max(0.2, ((d.ts_ms || 0) - (prev.ts_ms || 0)) / 1000.0)
            if (d.io_read_bytes !== null && prev.io_read_bytes !== null) {
              rKbs = Math.max(0, (d.io_read_bytes - prev.io_read_bytes) / 1024.0 / dtS)
              wKbs = Math.max(0, (d.io_write_bytes - prev.io_write_bytes) / 1024.0 / dtS)
            }
            var prevCtxt = (prev.voluntary_ctxt || 0) + (prev.nonvoluntary_ctxt || 0)
            var curCtxt = (d.voluntary_ctxt || 0) + (d.nonvoluntary_ctxt || 0)
            ctxRate = Math.max(0, (curCtxt - prevCtxt) / dtS)
            if (Array.isArray(d.members) && prev._mJiff) {
              for (var i = 0; i < d.members.length; i++) {
                var m = d.members[i]
                var pj = prev._mJiff[m.pid]
                if (pj !== undefined) {
                  var dm = Math.max(0, (m.cpu_jiffies || 0) - pj)
                  mCpu[m.pid] = Math.max(0, Math.min(100, (dm * 100.0) / dSys))
                }
              }
            }
          }
          var mj = ({})
          if (Array.isArray(d.members)) {
            for (var k = 0; k < d.members.length; k++) mj[d.members[k].pid] = d.members[k].cpu_jiffies || 0
          }
          d._mJiff = mj
          win._prevDetail = d
          win.detail = d
          win.liveCpuPct = cpuPct
          win.liveReadKbs = rKbs
          win.liveWriteKbs = wKbs
          win.liveCtxtRate = ctxRate
          win.memberCpu = mCpu

          var nextHist = win.history.slice()
          nextHist.push({
            ts: d.ts_ms || 0,
            cpu: cpuPct,
            pssMb: (Number(d.pss_kb) || 0) / 1024.0,
            rssMb: (Number(d.rss_kb) || 0) / 1024.0,
            gpuMb: Number(d.gpu_mb) || 0,
            readKbs: rKbs,
            writeKbs: wKbs,
            waiting: false,
            restart: restarted
          })
          if (nextHist.length > 180) nextHist = nextHist.slice(nextHist.length - 180)
          win.history = nextHist
        } catch (e) {}
      }
    }
  }

  Rectangle {
    id: frame
    opacity: win.placing ? 0 : 1
    anchors.fill: parent
    radius: win.cornerRadius
    color: Qt.rgba(win.bgColor.r, win.bgColor.g, win.bgColor.b, 0.95)
    border.color: win.borderColor
    border.width: 1
    focus: true
    Keys.onEscapePressed: win.closeRequested(win.winKey)

    // Draggable Wayland titlebar (move window by grabbing anywhere on the bar)
    Rectangle {
      id: titleBar
      anchors.top: parent.top
      anchors.left: parent.left
      anchors.right: parent.right
      height: 32
      radius: win.cornerRadius
      color: Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.05)

      // Square off bottom corners so titlebar meets content cleanly
      Rectangle {
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        height: Math.min(parent.radius, 8)
        color: parent.color
      }
      Rectangle {
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        height: 1
        color: Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.12)
      }

      Item {
        id: dragArea
        anchors.left: parent.left
        anchors.top: parent.top
        anchors.bottom: parent.bottom
        anchors.right: closeBtn.left
        anchors.leftMargin: 10
        anchors.rightMargin: 6
        HoverHandler { cursorShape: Qt.SizeAllCursor }
        DragHandler {
          target: null
          onActiveChanged: if (active) win.startSystemMove()
        }
        Row {
          anchors.verticalCenter: parent.verticalCenter
          spacing: 7
          Text {
            textFormat: Text.PlainText
            anchors.verticalCenter: parent.verticalCenter
            text: "⋮⋮"
            color: Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.45)
            font.family: win.fontFamily
            font.pixelSize: win.captionSize
            font.bold: true
          }
          Rectangle {
            anchors.verticalCenter: parent.verticalCenter
            width: 7; height: 7; radius: 3.5
            color: win.waiting ? win.warnColor : (win.alive ? win.accentColor : win.critColor)
          }
          Text {
            textFormat: Text.PlainText
            anchors.verticalCenter: parent.verticalCenter
            text: win.title
            color: Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.88)
            font.family: win.fontFamily
            font.pixelSize: win.captionSize
            font.bold: true
            elide: Text.ElideRight
            width: Math.max(80, dragArea.width - 32)
          }
        }
      }

      Rectangle {
        id: closeBtn
        anchors.right: parent.right
        anchors.rightMargin: 6
        anchors.verticalCenter: parent.verticalCenter
        width: 22
        height: 22
        radius: Math.max(0, win.cornerRadius - 3)
        color: closeMa.containsMouse
               ? Qt.rgba(win.critColor.r, win.critColor.g, win.critColor.b, 0.24)
               : "transparent"
        Text {
          textFormat: Text.PlainText
          anchors.centerIn: parent
          text: "×"
          color: closeMa.containsMouse ? win.critColor : Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.72)
          font.family: win.fontFamily
          font.pixelSize: 14
          font.bold: true
        }
        MouseArea {
          id: closeMa
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: win.closeRequested(win.winKey)
        }
      }
    }

    ProcessDetailView {
      id: detailView
      anchors.top: titleBar.bottom
      anchors.left: parent.left
      anchors.right: parent.right
      anchors.bottom: parent.bottom
      anchors.margins: 12
      anchors.topMargin: 10
      poppedOut: true
      detail: win.detail
      history: win.history
      memberCpu: win.memberCpu
      liveCpuPct: win.liveCpuPct
      liveReadKbs: win.liveReadKbs
      liveWriteKbs: win.liveWriteKbs
      liveCtxtRate: win.liveCtxtRate
      alive: win.alive
      waiting: win.waiting
      canFocus: !!(win.target && win.target.canFocus)
      followByName: win.followByName
      followName: win.followName
      runCount: win.runCount
      textColor: win.textColor
      accentColor: win.accentColor
      warnColor: win.warnColor
      critColor: win.critColor
      bgColor: win.bgColor
      borderColor: win.borderColor
      fontFamily: win.fontFamily
      iconFamily: win.iconFamily
      cornerRadius: win.cornerRadius
      bodySize: win.bodySize
      captionSize: win.captionSize
      trFn: win.trFn
      fmtMemFn: win.fmtMemFn
      onCloseRequested: win.closeRequested(win.winKey)
      onToggleFollowName: function(on, nameQuery) {
        if (on && nameQuery.trim() !== "") {
          var changed = nameQuery.trim().toLowerCase() !== win.followName.trim().toLowerCase()
          win.followByName = true
          win.followName = nameQuery.trim()
          if (changed) {
            win.history = []
            win.detail = null
            win._prevDetail = null
            win._lastPid = 0
            win.runCount = 1
            win.waiting = false
          }
          win.alive = true
          win.poll()
        } else {
          win.followByName = false
          win.waiting = false
        }
      }
      onActionRequested: function(verb, obj) {
        if (!obj) return
        win.actionRequested(verb, obj)
        Qt.callLater(function() { win.poll() })
      }
    }

    // Bottom-right native Wayland resize grip
    Item {
      z: 10
      anchors.right: parent.right
      anchors.bottom: parent.bottom
      width: 16
      height: 16
      Text {
        textFormat: Text.PlainText
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        anchors.rightMargin: 2
        anchors.bottomMargin: 1
        text: "◢"
        color: resizeMa.containsMouse
               ? win.textColor
               : Qt.rgba(win.textColor.r, win.textColor.g, win.textColor.b, 0.35)
        font.family: win.fontFamily
        font.pixelSize: 10
      }
      MouseArea {
        id: resizeMa
        anchors.fill: parent
        hoverEnabled: true
        acceptedButtons: Qt.NoButton
        cursorShape: Qt.SizeFDiagCursor
      }
      DragHandler {
        target: null
        onActiveChanged: if (active) win.startSystemResize(Qt.RightEdge | Qt.BottomEdge)
      }
    }
  }
}
