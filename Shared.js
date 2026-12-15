.pragma library
// State shared by every BarWidget instance of this plugin in the shell.
//
// The Omarchy shell loads the widget more than once in the same process (it
// preloads a ghost BarWidget whose IpcHandler/open() calls may land there).
// A `.pragma library` script is instantiated once per QML engine, so it is
// the in-memory meeting point for those instances: no runtime files, no
// locks, nothing another process can plant or race.
//
// - owner: the one instance that renders the card and the veils and runs
//   the background helpers (two would paint everything twice).
// - popup: whether the card is open; pushed to every live instance.

var instances = []
var owner = null
var popupOpen = false
var activeTab = "processes"
var prefsOpen = false
var openMonitors = []
var lastState = null
var lastStateBrief = true
var lastHist = null
var lastGpuHistory = null
var lastSelectedGpuId = ""

function alive(inst) {
  try {
    return inst !== null && inst.alive === true
  } catch (e) {
    return false
  }
}

function register(inst) {
  if (instances.indexOf(inst) < 0) instances.push(inst)
  inst.popupOpen = popupOpen
  inst.activeTab = activeTab
  inst.prefsOpen = prefsOpen
  inst.openMonitors = openMonitors.slice()
  if (lastGpuHistory !== null) inst.gpuHistory = Object.assign({}, lastGpuHistory)
  if (lastSelectedGpuId !== "") inst.selectedGpuId = lastSelectedGpuId
  if (lastState !== null && typeof inst.applyStateObj === "function")
    inst.applyStateObj(lastState, lastStateBrief)
  if (lastHist !== null && typeof inst.applyHistObj === "function")
    inst.applyHistObj(lastHist)
  return claim(inst)
}

function saveGpuHistory(hist, selectedId) {
  lastGpuHistory = hist ? Object.assign({}, hist) : null
  if (typeof selectedId === "string" && selectedId !== "") lastSelectedGpuId = selectedId
}

function ownerStreamAlive() {
  return alive(owner) && owner.streamAlive === true
}

function setPrefsOpen(open) {
  prefsOpen = !!open
  for (var i = instances.length - 1; i >= 0; i--) {
    if (!alive(instances[i])) {
      instances.splice(i, 1)
      continue
    }
    instances[i].prefsOpen = prefsOpen
  }
}

function setTab(name) {
  activeTab = (name === "gpus" || name === "fps") ? name : "processes"
  for (var i = instances.length - 1; i >= 0; i--) {
    if (!alive(instances[i])) {
      instances.splice(i, 1)
      continue
    }
    instances[i].activeTab = activeTab
  }
}

function publishState(data, brief) {
  if (data && data.mem_only === true) {
    if (lastState && typeof lastState === "object") {
      if (data.mem) lastState.mem = Object.assign({}, lastState.mem || {}, data.mem)
      if (data.now) lastState.now = Object.assign({}, lastState.now || {}, data.now)
    }
  } else {
    lastState = data
    lastStateBrief = !!brief
  }
  for (var i = instances.length - 1; i >= 0; i--) {
    if (!alive(instances[i])) {
      instances.splice(i, 1)
      continue
    }
    if (typeof instances[i].applyStateObj === "function")
      instances[i].applyStateObj(data, lastStateBrief)
  }
}

function publishHistory(data) {
  lastHist = data
  for (var i = instances.length - 1; i >= 0; i--) {
    if (!alive(instances[i])) {
      instances.splice(i, 1)
      continue
    }
    if (typeof instances[i].applyHistObj === "function")
      instances[i].applyHistObj(data)
  }
}

function unregister(inst) {
  var i = instances.indexOf(inst)
  if (i >= 0) instances.splice(i, 1)
  if (owner === inst) {
    owner = null
    // Immediately promote the next live BarWidget instance so monitor unplug
    // or widget reload never leaves a 2-second ownerless gap.
    for (var j = instances.length - 1; j >= 0; j--) {
      if (alive(instances[j])) {
        owner = instances[j]
        if (lastGpuHistory !== null) instances[j].gpuHistory = Object.assign({}, lastGpuHistory)
        if (lastSelectedGpuId !== "") instances[j].selectedGpuId = lastSelectedGpuId
        instances[j].veilOwner = true
        break
      } else {
        instances.splice(j, 1)
      }
    }
  }
}

// True when `inst` owns (or just took over) rendering.
function claim(inst) {
  if (owner === inst) return true
  if (alive(owner)) return false
  owner = inst
  return true
}

function setPopup(open) {
  popupOpen = !!open
  for (var i = instances.length - 1; i >= 0; i--) {
    if (!alive(instances[i])) {
      instances.splice(i, 1)
      continue
    }
    instances[i].popupOpen = popupOpen
  }
}

function setMonitors(list) {
  openMonitors = (list || []).slice()
  for (var i = instances.length - 1; i >= 0; i--) {
    if (!alive(instances[i])) {
      instances.splice(i, 1)
      continue
    }
    instances[i].openMonitors = openMonitors.slice()
  }
}
