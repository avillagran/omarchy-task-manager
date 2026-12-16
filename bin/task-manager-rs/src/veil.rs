//! `task-manager veil-sync [--force-z]`: glue every veil window
//! (`tm-veil:<addr>`, a FloatingWindow of the shell) to the frozen window it
//! covers, in ONE `[[BATCH]]` request on Hyprland's command socket:
//!
//! * geometry both ways: a floating frozen window follows its veil when the
//!   user drags/resizes the veil, otherwise the veil follows the window;
//! * workspace and pin state follow the frozen window;
//! * exact Z-order per visible workspace: a veil over a TILED window goes to
//!   the bottom of the floating layer (above tiled windows, under every
//!   floating one); a veil over a FLOATING window sits right above it, with
//!   the floating windows that were above it raised back over the veil in
//!   their focus order (no focus change, no unmap/remap). Re-sent only when
//!   the workspace's stacking signature changed, or with --force-z.
//!
//! Only window addresses ("0x" + hex) and plain integers are interpolated
//! into the Lua dispatches; titles and classes never are.
//!
//! A client is a veil only when it is ALSO owned by our own shell process
//! (quickshell, same uid), and it is only glued to a window this engine
//! froze (frozen.json): any other client titled `tm-veil:0x...`, or a veil
//! naming a window that is not frozen, is ignored.

use crate::hypr;
use crate::json::Value;
use crate::runtime;
use std::collections::{BTreeMap, BTreeSet};

pub const VEIL_PREFIX: &str = "tm-veil:";
const STATE: &str = "veil-sync.json";
/// Most commands one sync sends.
const MAX_COMMANDS: usize = 512;
/// Most veils tracked (one per frozen window).
const MAX_VEILS: usize = 256;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct VClient {
    pub address: String,
    pub pid: u64,
    pub initial_title: String,
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
    pub ws: i64,
    /// `workspace.name`, kept only when it is a valid special workspace.
    pub ws_name: String,
    pub floating: bool,
    pub pinned: bool,
    pub mapped: bool,
    pub hidden: bool,
    /// focusHistoryID: 0 = most recently focused.
    pub fhid: i64,
    /// TRUE fullscreen only (maximized does not cover floating windows).
    pub fullscreen: bool,
}

impl VClient {
    fn rect(&self) -> [i64; 4] {
        [self.x, self.y, self.w, self.h]
    }
    fn visible(&self) -> bool {
        self.mapped && !self.hidden
    }
    /// The frozen window's address, as the title claims it.
    fn veil_target(&self) -> Option<&str> {
        self.initial_title.strip_prefix(VEIL_PREFIX).filter(|a| hypr::valid_address(a))
    }
    /// The target when this client is a REAL veil (owned by our shell).
    fn veil_for(&self, shell: &BTreeSet<u64>) -> Option<&str> {
        self.veil_target().filter(|_| shell.contains(&self.pid))
    }
}

/// A special workspace name as Hyprland prints it ("special:magic"): the
/// only workspace name ever interpolated into a dispatch.
pub fn valid_special_ws(name: &str) -> bool {
    name.len() <= 72
        && name.strip_prefix("special:").is_some_and(|s| {
            !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        })
}

fn flag(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(x) => x.as_i64().is_some_and(|n| n > 0),
        None => false,
    }
}

/// Hyprland's `fullscreen` client field: 0 none, 1 maximized, 2 fullscreen,
/// 3 both (older builds: a bool). Only real fullscreen covers the workspace.
pub fn fs_covering(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(x) => x.as_i64().is_some_and(|n| n >= 2),
        None => false,
    }
}

/// `j/clients`, validated: entries without a well-formed address are dropped.
pub fn parse_clients(v: &Value) -> Vec<VClient> {
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .take(crate::MAX_CLIENTS)
        .filter_map(|c| {
            let address = c.get("address")?.as_str().filter(|a| hypr::valid_address(a))?.to_string();
            let at = c.get("at").and_then(Value::as_array);
            let size = c.get("size").and_then(Value::as_array);
            let n = |a: Option<&Vec<Value>>, i: usize| a.and_then(|a| a.get(i)).and_then(Value::as_i64).unwrap_or(0);
            Some(VClient {
                address,
                pid: c.get("pid").and_then(Value::as_u64).unwrap_or(0),
                initial_title: c
                    .get("initialTitle")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(64)
                    .collect(),
                x: n(at, 0),
                y: n(at, 1),
                w: n(size, 0),
                h: n(size, 1),
                ws: c.get("workspace").and_then(|w| w.get("id")).and_then(Value::as_i64).unwrap_or(0),
                ws_name: c
                    .get("workspace")
                    .and_then(|w| w.get("name"))
                    .and_then(Value::as_str)
                    .filter(|n| valid_special_ws(n))
                    .unwrap_or("")
                    .to_string(),
                floating: flag(c.get("floating")),
                pinned: flag(c.get("pinned")),
                mapped: c.get("mapped").and_then(Value::as_bool).unwrap_or(true),
                hidden: flag(c.get("hidden")),
                fhid: c.get("focusHistoryID").and_then(Value::as_i64).unwrap_or(i64::MAX),
                fullscreen: fs_covering(c.get("fullscreen")),
            })
        })
        .collect()
}

/// Workspaces shown on some monitor (active and open special ones).
pub fn parse_visible_ws(v: &Value) -> Vec<i64> {
    let mut out = Vec::new();
    for m in v.as_array().map(|a| a.as_slice()).unwrap_or(&[]).iter().take(64) {
        for key in ["activeWorkspace", "specialWorkspace"] {
            if let Some(id) = m.get(key).and_then(|w| w.get("id")).and_then(Value::as_i64) {
                if id != 0 && !out.contains(&id) {
                    out.push(id);
                }
            }
        }
    }
    out
}

/// Where a veil and its window were last glued together: the veil
/// INSTANCE, the workspace and the rect. A drag is only recognised for the
/// same veil on the same workspace: a recreated veil (new address) or a
/// workspace migration never moves the real window.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct GeoEntry {
    pub veil: String,
    pub ws: i64,
    pub rect: [i64; 4],
}

/// What the last sync saw: per frozen window where it was glued, and per
/// workspace the stacking signature last enforced.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct VeilState {
    pub geo: BTreeMap<String, GeoEntry>,
    pub zsig: BTreeMap<i64, String>,
}

impl VeilState {
    pub fn to_json(&self) -> Value {
        let mut geo = crate::json::Map::new();
        for (k, g) in &self.geo {
            geo.insert(
                k.clone(),
                json!({
                    "veil": g.veil.as_str(),
                    "ws": g.ws,
                    "rect": Value::Array(g.rect.iter().map(|n| json!(*n)).collect())
                }),
            );
        }
        let mut z = crate::json::Map::new();
        for (k, s) in &self.zsig {
            z.insert(k.to_string(), json!(s.as_str()));
        }
        json!({"geo": Value::Object(geo), "zsig": Value::Object(z)})
    }

    /// Re-validated; legacy entries (a bare rect, no veil instance) are
    /// dropped, so the first sync after an upgrade never drags anything.
    pub fn from_json(v: &Value) -> VeilState {
        let mut st = VeilState::default();
        if let Some(m) = v.get("geo").and_then(Value::as_object) {
            for (k, g) in m.iter().take(MAX_VEILS) {
                if !hypr::valid_address(k) {
                    continue;
                }
                let veil = g.get("veil").and_then(Value::as_str).filter(|a| hypr::valid_address(a));
                let ws = g.get("ws").and_then(Value::as_i64);
                let rect = g.get("rect").and_then(Value::as_array).filter(|a| a.len() == 4);
                let (Some(veil), Some(ws), Some(rect)) = (veil, ws, rect) else {
                    continue;
                };
                let n: Vec<i64> = rect.iter().filter_map(Value::as_i64).collect();
                if n.len() == 4 {
                    st.geo.insert(k.clone(), GeoEntry { veil: veil.to_string(), ws, rect: [n[0], n[1], n[2], n[3]] });
                }
            }
        }
        if let Some(m) = v.get("zsig").and_then(Value::as_object) {
            for (k, s) in m.iter().take(MAX_VEILS) {
                if let (Ok(ws), Some(s)) = (k.parse::<i64>(), s.as_str()) {
                    if s.len() <= 16 * 1024 {
                        st.zsig.insert(ws, s.to_string());
                    }
                }
            }
        }
        st
    }
}

fn lua_int(n: i64) -> i64 {
    n.clamp(-1_000_000, 1_000_000)
}

fn cmd_move(addr: &str, x: i64, y: i64) -> String {
    format!(
        "dispatch hl.dsp.window.move({{ x = {}, y = {}, window = \"address:{addr}\" }})",
        lua_int(x),
        lua_int(y)
    )
}

fn cmd_resize(addr: &str, w: i64, h: i64) -> String {
    format!(
        "dispatch hl.dsp.window.resize({{ window = \"address:{addr}\", x = {}, y = {} }})",
        lua_int(w.max(1)),
        lua_int(h.max(1))
    )
}

fn cmd_workspace(addr: &str, ws: i64) -> String {
    format!(
        "dispatch hl.dsp.window.move({{ workspace = \"{}\", follow = false, window = \"address:{addr}\" }})",
        lua_int(ws)
    )
}

/// Move to a special workspace (name validated by valid_special_ws).
fn cmd_workspace_named(addr: &str, name: &str) -> Option<String> {
    valid_special_ws(name).then(|| {
        format!("dispatch hl.dsp.window.move({{ workspace = \"{name}\", follow = false, window = \"address:{addr}\" }})")
    })
}

fn cmd_pin(addr: &str) -> String {
    format!("dispatch hl.dsp.window.pin({{ window = \"address:{addr}\" }})")
}

fn cmd_z(addr: &str, mode: &str) -> String {
    debug_assert!(mode == "top" || mode == "bottom");
    format!("dispatch hl.dsp.window.alter_zorder({{ mode = \"{mode}\", window = \"address:{addr}\" }})")
}

fn differs(a: &[i64; 4], b: &[i64; 4], px: i64) -> bool {
    a.iter().zip(b.iter()).any(|(x, y)| (x - y).abs() >= px)
}

/// Same place in the compositor's terms: both pinned, or both unpinned on
/// the same workspace.
fn same_place(v: &VClient, rw: &VClient) -> bool {
    (rw.pinned && v.pinned) || (!rw.pinned && !v.pinned && v.ws == rw.ws)
}

/// True when `v` is already in its proper compositor Z-order slot relative to
/// `rw` and sibling real windows on the same workspace (`clients` is in
/// Hyprland's bottom-to-top `m_windows` order). Prevents a newly mapped veil
/// from fading in while still covering a window that sits above `rw`.
fn veil_z_in_place(clients: &[VClient], pos: &BTreeMap<&str, usize>, v: &VClient, rw: &VClient, shell: &BTreeSet<u64>) -> bool {
    let (Some(&vp), Some(&rp)) = (pos.get(v.address.as_str()), pos.get(rw.address.as_str())) else {
        return false;
    };
    if rw.fullscreen {
        return vp > rp;
    }
    if !rw.floating {
        return !clients.iter().enumerate().any(|(i, c)| {
            c.veil_for(shell).is_none()
                && c.visible()
                && c.ws == rw.ws
                && c.floating
                && !c.fullscreen
                && !c.pinned
                && i < vp
        });
    }
    if vp <= rp {
        return false;
    }
    !clients.iter().enumerate().any(|(i, c)| {
        c.address != rw.address
            && c.veil_for(shell).is_none()
            && c.visible()
            && c.ws == rw.ws
            && c.floating
            && !c.fullscreen
            && c.pinned == rw.pinned
            && i > rp
            && i < vp
    })
}

/// target -> veil, for real veils (owned by our shell) over a window we
/// froze and that is still frozen (`frozen`) that already cover it: rect
/// within 4 px, same workspace / pin state, and proper Z-order (a veil still
/// sitting above a front window is not "placed"). An unauthenticated veil or
/// an unfrozen target never appears.
pub fn placed_veils(clients: &[VClient], shell: &BTreeSet<u64>, frozen: &BTreeSet<String>) -> BTreeMap<String, String> {
    let pos: BTreeMap<&str, usize> = clients
        .iter()
        .enumerate()
        .map(|(i, c)| (c.address.as_str(), i))
        .collect();
    let mut out = BTreeMap::new();
    for v in clients.iter().filter(|c| c.visible()) {
        let Some(t) = v.veil_for(shell) else { continue };
        if out.contains_key(t) || !frozen.contains(t) {
            continue;
        }
        if let Some(rw) = clients.iter().find(|c| c.address == t && c.veil_for(shell).is_none()) {
            if !differs(&v.rect(), &rw.rect(), 4)
                && same_place(v, rw)
                && veil_z_in_place(clients, &pos, v, rw, shell)
            {
                out.insert(t.to_string(), v.address.clone());
            }
        }
    }
    out
}

/// Pure planner: (commands, next state, placed target -> veil).
/// `visible_ws` are the workspaces on screen (Z-order only matters there);
/// `shell` the pids of our own shell (the only veil owners); `frozen` the
/// addresses of windows this engine froze (the only veil targets).
#[cfg_attr(not(test), allow(dead_code))]
pub fn plan_veil_sync(
    clients: &[VClient],
    visible_ws: &[i64],
    prev: &VeilState,
    force_z: bool,
    shell: &BTreeSet<u64>,
    frozen: &BTreeSet<String>,
) -> (Vec<String>, VeilState, BTreeMap<String, String>) {
    let p = plan_veil_sync_full(clients, visible_ws, prev, force_z, shell, frozen);
    (p.cmds, p.next, p.placed)
}

/// One sync's plan: the commands, the state they lead to, what is already
/// placed, and the workspaces whose restack is among the commands.
pub struct VeilPlan {
    pub cmds: Vec<String>,
    pub next: VeilState,
    pub placed: BTreeMap<String, String>,
    pub restacked: Vec<i64>,
}

pub fn plan_veil_sync_full(
    clients: &[VClient],
    visible_ws: &[i64],
    prev: &VeilState,
    force_z: bool,
    shell: &BTreeSet<u64>,
    frozen: &BTreeSet<String>,
) -> VeilPlan {
    let mut cmds: Vec<String> = Vec::new();
    let mut next = VeilState::default();
    let real: BTreeMap<&str, &VClient> = clients
        .iter()
        .filter(|c| c.veil_for(shell).is_none())
        .map(|c| (c.address.as_str(), c))
        .collect();
    // (veil, frozen window) pairs, one veil per target.
    let mut pairs: Vec<(&VClient, &VClient)> = Vec::new();
    for v in clients.iter().filter(|c| c.visible()) {
        let Some(t) = v.veil_for(shell) else { continue };
        if !frozen.contains(t) {
            continue;
        }
        let Some(rw) = real.get(t).copied().filter(|r| r.visible()) else { continue };
        if pairs.len() < MAX_VEILS && !pairs.iter().any(|(_, r)| r.address == rw.address) {
            pairs.push((v, rw));
        }
    }

    // Workspace, pin, then geometry (workspace moves can reposition a floating
    // window on the destination monitor, so resize+move must follow them).
    for (vw, rw) in &pairs {
        // Regular workspaces by id, special ones by their validated name.
        if !rw.pinned && rw.ws != vw.ws {
            if rw.ws >= 1 {
                cmds.push(cmd_workspace(&vw.address, rw.ws));
            } else if rw.ws < 0 {
                if let Some(c) = cmd_workspace_named(&vw.address, &rw.ws_name) {
                    cmds.push(c);
                }
            }
        }
        if rw.pinned != vw.pinned {
            cmds.push(cmd_pin(&vw.address));
        }
        let (rr, vr) = (rw.rect(), vw.rect());
        let dragged = prev.geo.get(&rw.address).is_some_and(|last| {
            rw.floating
                && last.veil == vw.address
                && last.ws == rw.ws
                && vw.ws == rw.ws
                && differs(&vr, &last.rect, 3)
                && !differs(&rr, &last.rect, 3)
        });
        let glued = if dragged {
            // The user moved/resized the VEIL: glue the floating window to it.
            cmds.push(cmd_resize(&rw.address, vr[2], vr[3]));
            cmds.push(cmd_move(&rw.address, vr[0], vr[1]));
            vr
        } else {
            if differs(&vr, &rr, 2) {
                cmds.push(cmd_resize(&vw.address, rr[2], rr[3]));
                cmds.push(cmd_move(&vw.address, rr[0], rr[1]));
            }
            rr
        };
        next.geo.insert(rw.address.clone(), GeoEntry { veil: vw.address.clone(), ws: rw.ws, rect: glued });
    }

    // Z-order per visible workspace.
    // Hyprland's `j/clients` returns `m_windows` in true compositor Z-order
    // (bottom-to-top). Never sort by `focusHistoryID`: under `follow_mouse` or
    // `hl.dsp.focus`, a buried window can hold `fhid = 0` while remaining behind
    // another floating window, which would otherwise raise its veil above the
    // front window. Also check every veil's actual slot in `clients` directly so
    // a newly mapped or misplaced veil self-heals even without `--force-z`.
    let pos: BTreeMap<&str, usize> = clients
        .iter()
        .enumerate()
        .map(|(i, c)| (c.address.as_str(), i))
        .collect();
    let veil_of: BTreeMap<&str, &str> = pairs.iter().map(|(v, r)| (r.address.as_str(), v.address.as_str())).collect();
    let moved_or_pinned: BTreeSet<&str> = pairs
        .iter()
        .filter(|(vw, rw)| (!rw.pinned && rw.ws != vw.ws) || rw.pinned != vw.pinned)
        .map(|(vw, _)| vw.address.as_str())
        .collect();
    let workspaces: BTreeSet<i64> = pairs
        .iter()
        .map(|(_, r)| r.ws)
        .filter(|ws| visible_ws.contains(ws))
        .collect();
    // Commands each workspace's restack ends at (to undo a truncated one).
    let mut ws_end: Vec<(i64, usize)> = Vec::new();
    for ws in workspaces {
        // Keep `on_ws` in exact `clients` (`m_windows`) bottom-to-top Z-order.
        let on_ws: Vec<&VClient> = clients
            .iter()
            .filter(|c| c.veil_for(shell).is_none() && c.visible() && c.ws == ws)
            .collect();
        // A non-frozen fullscreen window covers the workspace: nothing to stack.
        if on_ws.iter().any(|c| c.fullscreen && !veil_of.contains_key(c.address.as_str())) {
            continue;
        }
        let mut fs_frozen: Vec<&str> = pairs
            .iter()
            .filter(|(_, r)| r.ws == ws && r.fullscreen)
            .map(|(v, _)| v.address.as_str())
            .collect();
        fs_frozen.sort();
        let mut tiled: Vec<&str> = pairs
            .iter()
            .filter(|(_, r)| r.ws == ws && !r.floating && !r.fullscreen)
            .map(|(v, _)| v.address.as_str())
            .collect();
        tiled.sort();
        // Partition floating windows by pin plane (pinned always renders above
        // unpinned in Hyprland), preserving exact `clients` bottom-to-top order.
        let unpinned_stack: Vec<&VClient> = on_ws
            .iter()
            .copied()
            .filter(|c| c.floating && !c.fullscreen && !c.pinned)
            .collect();
        let pinned_stack: Vec<&VClient> = on_ws
            .iter()
            .copied()
            .filter(|c| c.floating && !c.fullscreen && c.pinned)
            .collect();
        let min_unpinned_pos = unpinned_stack
            .first()
            .and_then(|c| pos.get(c.address.as_str()).copied());
        let tiled_ok = tiled.iter().all(|v| {
            !moved_or_pinned.contains(v)
                && match (pos.get(v).copied(), min_unpinned_pos) {
                    (Some(vp), Some(fp)) => vp < fp,
                    (Some(_), None) => true,
                    _ => false,
                }
        });
        let stack_ok = |stack: &[&VClient]| -> bool {
            for (i, c) in stack.iter().enumerate() {
                let Some(v) = veil_of.get(c.address.as_str()) else { continue };
                if moved_or_pinned.contains(v) {
                    return false;
                }
                let (Some(cp), Some(vp)) = (pos.get(c.address.as_str()).copied(), pos.get(v).copied()) else {
                    return false;
                };
                if vp <= cp {
                    return false;
                }
                if let Some(next_c) = stack.get(i + 1) {
                    let Some(np) = pos.get(next_c.address.as_str()).copied() else {
                        return false;
                    };
                    if vp >= np {
                        return false;
                    }
                }
            }
            true
        };
        let max_real_pos = on_ws.last().and_then(|c| pos.get(c.address.as_str()).copied());
        let fs_ok = fs_frozen.iter().all(|v| {
            !moved_or_pinned.contains(v)
                && match (pos.get(v).copied(), max_real_pos) {
                    (Some(vp), Some(mp)) => vp > mp,
                    (Some(_), None) => true,
                    _ => false,
                }
        });
        let z_ok = tiled_ok && stack_ok(&unpinned_stack) && stack_ok(&pinned_stack) && fs_ok;

        let mut sig = format!("fs:{}|t:{}|u:", fs_frozen.join(","), tiled.join(","));
        for c in &unpinned_stack {
            sig.push_str(c.address.as_str());
            if let Some(v) = veil_of.get(c.address.as_str()) {
                sig.push_str(&format!("={v}"));
            }
            sig.push(',');
        }
        sig.push_str("|p:");
        for c in &pinned_stack {
            sig.push_str(c.address.as_str());
            if let Some(v) = veil_of.get(c.address.as_str()) {
                sig.push_str(&format!("={v}"));
            }
            sig.push(',');
        }
        next.zsig.insert(ws, sig);
        if z_ok && !force_z {
            // Every veil is already in its exact compositor Z-order slot: record
            // the new signature without sending redundant alter_zorder commands.
            continue;
        }
        for v in &tiled {
            cmds.push(cmd_z(v, "bottom"));
        }
        for stack in [&unpinned_stack, &pinned_stack] {
            if let Some(i0) = stack.iter().position(|c| veil_of.contains_key(c.address.as_str())) {
                for (k, c) in stack[i0..].iter().enumerate() {
                    if k > 0 {
                        cmds.push(cmd_z(&c.address, "top"));
                    }
                    if let Some(v) = veil_of.get(c.address.as_str()) {
                        cmds.push(cmd_z(v, "top"));
                    }
                }
            }
        }
        for v in &fs_frozen {
            cmds.push(cmd_z(v, "top"));
        }
        ws_end.push((ws, cmds.len()));
    }
    if cmds.len() > MAX_COMMANDS {
        // A workspace whose restack did not fit is NOT recorded as enforced:
        // the next sync sees it as changed and sends it again.
        for (ws, end) in &ws_end {
            if *end > MAX_COMMANDS {
                next.zsig.remove(ws);
            }
        }
        cmds.truncate(MAX_COMMANDS);
    }
    let restacked = ws_end.iter().map(|(ws, _)| *ws).collect();
    // Placement only from authenticated pairs (shell veil, frozen target).
    let placed = placed_veils(clients, shell, frozen);
    VeilPlan { cmds, next, placed, restacked }
}

/// The state to keep after a FAILED batch: the previous glue points (an
/// unmoved veil is never mistaken for a drag), minus the stacking signature
/// of every workspace a restack was attempted on, so even a failed
/// `--force-z` restack is retried by the very next normal sync.
pub fn state_after_failed_batch(prev: &VeilState, restacked: &[i64]) -> VeilState {
    let mut st = prev.clone();
    for ws in restacked {
        st.zsig.remove(ws);
    }
    st
}

fn load_state() -> VeilState {
    runtime()
        .and_then(|d| d.read_string(STATE))
        .and_then(|t| crate::json::from_str(&t).ok())
        .map(|v| VeilState::from_json(&v))
        .unwrap_or_default()
}

fn save_state(st: &VeilState) {
    if let Some(d) = runtime() {
        let _ = d.write_atomic(STATE, st.to_json().to_string().as_bytes());
    }
}

/// Our own shell: a quickshell/qs process of ours (comm or executable).
pub fn is_shell_veil_owner(pid: u64) -> bool {
    pid > 1 && crate::owned_by_us(pid) && crate::is_shell_process(pid)
}

/// Pids of veil-titled clients that really are our shell.
fn shell_pids(clients: &[VClient]) -> BTreeSet<u64> {
    let claimed: BTreeSet<u64> = clients.iter().filter(|c| c.veil_target().is_some()).map(|c| c.pid).collect();
    claimed.into_iter().filter(|p| is_shell_veil_owner(*p)).collect()
}

/// Window addresses a real veil points at whose process we froze.
fn frozen_targets(clients: &[VClient], shell: &BTreeSet<u64>) -> BTreeSet<String> {
    let wanted: BTreeSet<&str> = clients.iter().filter_map(|c| c.veil_for(shell)).collect();
    let windows: Vec<(u64, String)> = clients
        .iter()
        .filter(|c| c.veil_for(shell).is_none() && wanted.contains(c.address.as_str()))
        .map(|c| (c.pid, c.address.clone()))
        .collect();
    crate::frozen_window_addrs(&windows)
}

fn print_result(placed: &BTreeMap<String, String>, commands: usize) {
    let targets: Vec<Value> = placed.keys().map(|k| Value::from(k.as_str())).collect();
    let mut map = crate::json::Map::new();
    for (t, v) in placed {
        map.insert(t.clone(), Value::from(v.as_str()));
    }
    println!("{}", json!({"placed": targets, "placed_veils": Value::Object(map), "commands": commands}));
}

pub fn cmd_veil_sync(force_z: bool) {
    let clients = hypr::query("clients").map(|v| parse_clients(&v));
    let visible = hypr::query("monitors").map(|v| parse_visible_ws(&v)).unwrap_or_default();
    let Some(clients) = clients else {
        print_result(&BTreeMap::new(), 0);
        return;
    };
    let shell = shell_pids(&clients);
    let frozen = frozen_targets(&clients, &shell);
    let prev = load_state();
    let plan = plan_veil_sync_full(&clients, &visible, &prev, force_z, &shell, &frozen);
    let (cmds, mut next, mut placed) = (plan.cmds, plan.next, plan.placed);
    if !cmds.is_empty() {
        if !hypr::batch(&cmds) {
            // Nothing is known to have taken: keep the previous glue points
            // and invalidate every attempted restack so it is retried.
            next = state_after_failed_batch(&prev, &plan.restacked);
        }
        // Confirm what the compositor now shows after ANY non-empty batch
        // (geometry OR restack-only), recomputing shell owners and live
        // frozen targets from the confirmation snapshot so a window resumed
        // mid-batch is never revealed as frozen.
        if let Some(v) = hypr::query("clients") {
            let after = parse_clients(&v);
            let after_shell = shell_pids(&after);
            let after_frozen = frozen_targets(&after, &after_shell);
            placed = placed_veils(&after, &after_shell, &after_frozen);
        } else {
            placed.clear();
        }
    }
    if next != prev {
        save_state(&next);
    }
    print_result(&placed, cmds.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHELL: u64 = 7;

    fn win(addr: &str, ws: i64, floating: bool, fhid: i64, r: [i64; 4]) -> VClient {
        VClient {
            address: addr.into(),
            pid: 100,
            initial_title: "x".into(),
            x: r[0],
            y: r[1],
            w: r[2],
            h: r[3],
            ws,
            floating,
            mapped: true,
            fhid,
            ..Default::default()
        }
    }

    fn veil(addr: &str, target: &str, ws: i64, r: [i64; 4]) -> VClient {
        let mut v = win(addr, ws, true, 50, r);
        v.pid = SHELL;
        v.initial_title = format!("tm-veil:{target}");
        v
    }

    fn shell() -> BTreeSet<u64> {
        [SHELL].into_iter().collect()
    }

    /// Every veil target counts as frozen.
    fn all_frozen(cs: &[VClient]) -> BTreeSet<String> {
        cs.iter().filter_map(|c| c.veil_target()).map(str::to_string).collect()
    }

    fn plan(cs: &[VClient], vis: &[i64], prev: &VeilState, force: bool) -> (Vec<String>, VeilState, Vec<String>) {
        let (c, n, p) = plan_veil_sync(cs, vis, prev, force, &shell(), &all_frozen(cs));
        (c, n, p.into_keys().collect())
    }

    fn frozen_a() -> BTreeSet<String> {
        ["0xa".to_string()].into_iter().collect()
    }

    fn geo(veil: &str, ws: i64, rect: [i64; 4]) -> GeoEntry {
        GeoEntry { veil: veil.into(), ws, rect }
    }

    fn z(addr: &str, mode: &str) -> String {
        cmd_z(addr, mode)
    }

    const R: [i64; 4] = [100, 100, 800, 600];

    #[test]
    fn buried_floating_window_restacks_without_focus_change() {
        // Bottom->top in compositor m_windows: Chrome (frozen), T3Code, Gliff,
        // with newly mapped veil on top of all of them.
        let misplaced = vec![
            win("0xc", 1, true, 2, R),
            win("0xt", 1, true, 1, [50, 50, 300, 300]),
            win("0xg", 1, true, 0, [60, 60, 300, 300]),
            veil("0xv", "0xc", 1, R),
        ];
        let (cmds, next, placed) = plan(&misplaced, &[1], &VeilState::default(), false);
        assert_eq!(cmds, vec![z("0xv", "top"), z("0xt", "top"), z("0xg", "top")]);
        // Not confirmed placed while still sitting above T3Code and Gliff.
        assert!(placed.is_empty(), "{placed:?}");
        // Still misplaced in clients -> self-heals even without --force-z.
        let (retry, _, _) = plan(&misplaced, &[1], &next, false);
        assert_eq!(retry, vec![z("0xv", "top"), z("0xt", "top"), z("0xg", "top")]);
        // Once Hyprland puts 0xv right above 0xc (below 0xt and 0xg): placed
        // and steady-state emits 0 commands...
        let stacked = vec![
            win("0xc", 1, true, 2, R),
            veil("0xv", "0xc", 1, R),
            win("0xt", 1, true, 1, [50, 50, 300, 300]),
            win("0xg", 1, true, 0, [60, 60, 300, 300]),
        ];
        let (again, next2, placed2) = plan(&stacked, &[1], &next, false);
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(placed2, vec!["0xc".to_string()]);
        // ...unless forced.
        let (forced, _, _) = plan(&stacked, &[1], &next2, true);
        assert_eq!(forced.len(), 3);
        assert!(forced.iter().all(|c| !c.contains("focus")));
    }

    #[test]
    fn buried_window_focused_via_follow_mouse_never_raises_veil_over_front_window() {
        // Exact follow_mouse / hl.dsp.focus repro: Chrome (0xc) is BEHIND
        // T3Code (0xt) in Hyprland's m_windows order, yet holds fhid=0 while
        // T3Code holds fhid=1. The veil must still land between 0xc and 0xt,
        // NEVER on top of 0xt.
        let misplaced = vec![
            win("0xc", 1, true, 0, R),
            win("0xt", 1, true, 1, [50, 50, 300, 300]),
            veil("0xv", "0xc", 1, R),
        ];
        let (cmds, _, placed) = plan(&misplaced, &[1], &VeilState::default(), false);
        assert_eq!(cmds, vec![z("0xv", "top"), z("0xt", "top")]);
        assert!(placed.is_empty());
        // Already in [0xc, 0xv, 0xt]: flipping fhid back and forth sends 0 cmds.
        let stacked = vec![
            win("0xc", 1, true, 0, R),
            veil("0xv", "0xc", 1, R),
            win("0xt", 1, true, 1, [50, 50, 300, 300]),
        ];
        let (steady, _, placed_ok) = plan(&stacked, &[1], &VeilState::default(), false);
        assert!(steady.is_empty(), "{steady:?}");
        assert_eq!(placed_ok, vec!["0xc".to_string()]);
    }

    #[test]
    fn tiled_veils_go_under_every_floating_window() {
        let cs = vec![
            win("0xa", 2, false, 3, R),
            win("0xf", 2, true, 0, [10, 10, 200, 200]),
            veil("0xva", "0xa", 2, R),
        ];
        let (cmds, _, placed) = plan(&cs, &[2], &VeilState::default(), false);
        assert_eq!(cmds, vec![z("0xva", "bottom")]);
        assert!(placed.is_empty());
        // Once under the floating window: placed and 0 commands.
        let settled = vec![
            veil("0xva", "0xa", 2, R),
            win("0xa", 2, false, 3, R),
            win("0xf", 2, true, 0, [10, 10, 200, 200]),
        ];
        let (cmds2, _, placed2) = plan(&settled, &[2], &VeilState::default(), false);
        assert!(cmds2.is_empty(), "{cmds2:?}");
        assert_eq!(placed2, vec!["0xa".to_string()]);
    }

    #[test]
    fn interleaved_frozen_windows() {
        // Bottom->top: A(frozen) B C(frozen) D, both veils still on top.
        let cs = vec![
            win("0xa", 1, true, 3, R),
            win("0xb", 1, true, 2, R),
            win("0xc", 1, true, 1, R),
            win("0xd", 1, true, 0, R),
            veil("0x1a", "0xa", 1, R),
            veil("0x1c", "0xc", 1, R),
        ];
        let (cmds, _, _) = plan(&cs, &[1], &VeilState::default(), false);
        assert_eq!(
            cmds,
            vec![z("0x1a", "top"), z("0xb", "top"), z("0xc", "top"), z("0x1c", "top"), z("0xd", "top")]
        );
        // Top-most frozen window already covered by its veil: 0 commands.
        let cs = vec![win("0xb", 1, true, 1, R), win("0xa", 1, true, 0, R), veil("0x1a", "0xa", 1, R)];
        let (cmds, _, _) = plan(&cs, &[1], &VeilState::default(), false);
        assert!(cmds.is_empty(), "{cmds:?}");
        // Top-most frozen window raised above its own veil: re-top only its veil.
        let cs = vec![win("0xb", 1, true, 1, R), veil("0x1a", "0xa", 1, R), win("0xa", 1, true, 0, R)];
        let (cmds, _, _) = plan(&cs, &[1], &VeilState::default(), false);
        assert_eq!(cmds, vec![z("0x1a", "top")]);
    }

    #[test]
    fn hidden_workspaces_and_fullscreen_are_not_stacked() {
        let cs = vec![win("0xa", 3, true, 0, R), veil("0x1a", "0xa", 3, R)];
        let (cmds, next, _) = plan(&cs, &[1], &VeilState::default(), true);
        assert!(cmds.is_empty() && next.zsig.is_empty());
        let mut fs = win("0xf", 1, false, 0, [0, 0, 1920, 1080]);
        fs.fullscreen = true;
        let cs = vec![fs.clone(), win("0xa", 1, true, 1, R), veil("0x1a", "0xa", 1, R)];
        let (cmds, _, _) = plan(&cs, &[1], &VeilState::default(), true);
        assert!(cmds.is_empty(), "{cmds:?}");
        // When the fullscreen window ITSELF is frozen, its veil sits on top.
        let cs = vec![fs, veil("0x1f", "0xf", 1, [0, 0, 1920, 1080])];
        let (cmds, _, _) = plan(&cs, &[1], &VeilState::default(), true);
        assert_eq!(cmds, vec![z("0x1f", "top")]);
    }

    #[test]
    fn maximized_is_not_fullscreen() {
        let raw = crate::json::from_str(
            r#"[{"address":"0xe1","pid":5,"at":[0,0],"size":[1920,1080],"workspace":{"id":1},"fullscreen":1},
                {"address":"0xf","pid":6,"at":[0,0],"size":[1920,1080],"workspace":{"id":1},"fullscreen":2},
                {"address":"0xb","pid":6,"at":[0,0],"size":[1920,1080],"workspace":{"id":1},"fullscreen":true},
                {"address":"0xe2","pid":6,"at":[0,0],"size":[1920,1080],"workspace":{"id":1},"fullscreen":0}]"#,
        )
        .unwrap();
        let cs = parse_clients(&raw);
        assert_eq!(cs.iter().map(|c| c.fullscreen).collect::<Vec<_>>(), vec![false, true, true, false]);
        // A MAXIMIZED unfrozen window does not hide the floating veil's stack.
        let mut max = win("0xe1", 1, false, 0, [0, 0, 1920, 1080]);
        max.fullscreen = cs[0].fullscreen;
        let cs = vec![max, win("0xa", 1, true, 2, R), win("0xb", 1, true, 1, R), veil("0x1a", "0xa", 1, R)];
        let (cmds, _, _) = plan(&cs, &[1], &VeilState::default(), true);
        assert_eq!(cmds, vec![z("0x1a", "top"), z("0xb", "top")]);
    }

    #[test]
    fn veil_follows_window_workspace_and_pin() {
        let mut rw = win("0xa", 4, true, 0, [300, 200, 640, 480]);
        rw.pinned = false;
        let v = veil("0x1a", "0xa", 1, [0, 0, 100, 100]);
        let (cmds, next, placed) = plan(&[rw.clone(), v.clone()], &[], &VeilState::default(), false);
        assert_eq!(
            cmds,
            vec![cmd_workspace("0x1a", 4), cmd_resize("0x1a", 640, 480), cmd_move("0x1a", 300, 200)]
        );
        assert_eq!(next.geo.get("0xa"), Some(&geo("0x1a", 4, [300, 200, 640, 480])));
        assert!(placed.is_empty());
        // Pinned window: pin the veil, no workspace move; not placed until
        // the veil is pinned too.
        let mut pinned = rw.clone();
        pinned.pinned = true;
        let v2 = veil("0x1a", "0xa", 1, [300, 200, 640, 480]);
        let (cmds, _, placed) = plan(&[pinned.clone(), v2.clone()], &[], &VeilState::default(), false);
        assert_eq!(cmds, vec![cmd_pin("0x1a")]);
        assert!(placed.is_empty());
        let mut v2p = v2.clone();
        v2p.pinned = true;
        let (_, _, placed) = plan(&[pinned, v2p], &[], &VeilState::default(), false);
        assert_eq!(placed, vec!["0xa".to_string()]);
        // 1 px off is already placed (no command).
        let v3 = veil("0x1a", "0xa", 4, [301, 200, 640, 480]);
        let (cmds, _, placed) = plan(&[rw, v3], &[], &VeilState::default(), false);
        assert!(cmds.is_empty());
        assert_eq!(placed, vec!["0xa".to_string()]);
    }

    #[test]
    fn placement_needs_the_same_workspace_and_pin() {
        let rw = win("0xa", 2, true, 0, R);
        // Matching rect, wrong workspace: not placed.
        let wrong_ws = veil("0x1a", "0xa", 5, R);
        assert!(placed_veils(&[rw.clone(), wrong_ws], &shell(), &frozen_a()).is_empty());
        // Matching rect, pin mismatch: not placed.
        let mut pinned = veil("0x1a", "0xa", 2, R);
        pinned.pinned = true;
        assert!(placed_veils(&[rw.clone(), pinned], &shell(), &frozen_a()).is_empty());
        // Right place: target -> the live veil instance.
        let ok = veil("0x1a", "0xa", 2, R);
        let m = placed_veils(&[rw, ok], &shell(), &frozen_a());
        assert_eq!(m.get("0xa").map(String::as_str), Some("0x1a"));
    }

    #[test]
    fn dragging_the_veil_moves_a_floating_window() {
        let mut prev = VeilState::default();
        prev.geo.insert("0xa".into(), geo("0x1a", 1, R));
        let rw = win("0xa", 1, true, 0, R);
        let v = veil("0x1a", "0xa", 1, [400, 300, 800, 600]);
        let (cmds, next, _) = plan(&[rw.clone(), v.clone()], &[], &prev, false);
        assert_eq!(cmds, vec![cmd_resize("0xa", 800, 600), cmd_move("0xa", 400, 300)]);
        assert_eq!(next.geo.get("0xa"), Some(&geo("0x1a", 1, [400, 300, 800, 600])));
        // A tiled window is owned by the layout: the veil snaps back.
        let mut tiled = rw.clone();
        tiled.floating = false;
        let (cmds, _, _) = plan(&[tiled, v.clone()], &[], &prev, false);
        assert_eq!(cmds, vec![cmd_resize("0x1a", 800, 600), cmd_move("0x1a", 100, 100)]);
        // Both moved (the window was moved by the user): the veil follows.
        let moved = win("0xa", 1, true, 0, [10, 10, 800, 600]);
        let (cmds, _, _) = plan(&[moved, v.clone()], &[], &prev, false);
        assert_eq!(cmds, vec![cmd_resize("0x1a", 800, 600), cmd_move("0x1a", 10, 10)]);
        // No history (a new veil spawned anywhere): never drag the window.
        let (cmds, _, _) = plan(&[rw, v], &[], &VeilState::default(), false);
        assert_eq!(cmds, vec![cmd_resize("0x1a", 800, 600), cmd_move("0x1a", 100, 100)]);
    }

    #[test]
    fn a_replaced_veil_never_drags_the_window() {
        let mut prev = VeilState::default();
        prev.geo.insert("0xa".into(), geo("0x1a", 1, R));
        let rw = win("0xa", 1, true, 0, R);
        // The veil was recreated (new address) and mapped elsewhere.
        let fresh = veil("0x2b", "0xa", 1, [0, 0, 300, 200]);
        let (cmds, next, _) = plan(&[rw.clone(), fresh], &[], &prev, false);
        assert_eq!(cmds, vec![cmd_resize("0x2b", 800, 600), cmd_move("0x2b", 100, 100)]);
        assert_eq!(next.geo.get("0xa"), Some(&geo("0x2b", 1, R)));
        // Same veil, but it is mid-migration on another workspace.
        let migrating = veil("0x1a", "0xa", 3, [400, 300, 800, 600]);
        let (cmds, _, _) = plan(&[rw.clone(), migrating], &[], &prev, false);
        assert!(!cmds.iter().any(|c| c.contains("address:0xa\"")), "{cmds:?}");
        // The window moved to another workspace since the last glue.
        let mut prev2 = VeilState::default();
        prev2.geo.insert("0xa".into(), geo("0x1a", 2, R));
        let v = veil("0x1a", "0xa", 1, [400, 300, 800, 600]);
        let (cmds, _, _) = plan(&[rw, v], &[], &prev2, false);
        assert!(!cmds.iter().any(|c| c.contains("address:0xa\"")), "{cmds:?}");
    }

    #[test]
    fn only_shell_veils_over_frozen_windows_count() {
        let rw = win("0xa", 1, true, 0, [0, 0, 10, 10]);
        // Some other client titled like a veil: not a veil at all.
        let mut fake = veil("0x1a", "0xa", 1, R);
        fake.pid = 4242;
        let (cmds, _, placed) =
            plan_veil_sync(&[rw.clone(), fake.clone()], &[1], &VeilState::default(), true, &shell(), &all_frozen(&[fake]));
        assert!(cmds.is_empty() && placed.is_empty(), "{cmds:?}");
        // A real veil naming a window that is NOT frozen: ignored.
        let v = veil("0x1a", "0xa", 1, R);
        let (cmds, next, _) =
            plan_veil_sync(&[rw.clone(), v.clone()], &[1], &VeilState::default(), true, &shell(), &BTreeSet::new());
        assert!(cmds.is_empty() && next.geo.is_empty(), "{cmds:?}");
        // Both authentic: glued.
        let (cmds, _, _) = plan_veil_sync(&[rw, v.clone()], &[1], &VeilState::default(), true, &shell(), &all_frozen(&[v]));
        assert!(!cmds.is_empty());
    }

    #[test]
    fn truncated_restacks_are_not_committed() {
        // 400 interleaved floating windows on one workspace: the restack
        // does not fit in MAX_COMMANDS.
        let mut cs = Vec::new();
        for i in 0..400 {
            cs.push(win(&format!("0x{:x}", 0x1000 + i), 1, true, 400 - i as i64, R));
        }
        for i in 0..200 {
            cs.push(veil(&format!("0x{:x}", 0x9000 + i), &format!("0x{:x}", 0x1000 + 2 * i), 1, R));
        }
        let (cmds, next, _) = plan(&cs, &[1], &VeilState::default(), false);
        assert_eq!(cmds.len(), MAX_COMMANDS);
        assert!(!next.zsig.contains_key(&1), "a truncated workspace must be retried");
        let (again, _, _) = plan(&cs, &[1], &next, false);
        assert!(!again.is_empty());
    }

    #[test]
    fn signature_changes_with_zorder_and_new_veils() {
        let base = vec![win("0xc", 1, true, 1, R), veil("0xv", "0xc", 1, R), win("0xt", 1, true, 0, R)];
        let (cmds0, s1, _) = plan(&base, &[1], &VeilState::default(), false);
        assert!(cmds0.is_empty(), "{cmds0:?}");
        // The frozen window itself is raised above 0xt in m_windows: 0xv is now
        // below 0xc and must re-top over 0xc.
        let raised = vec![veil("0xv", "0xc", 1, R), win("0xt", 1, true, 1, R), win("0xc", 1, true, 0, R)];
        let (cmds, _, _) = plan(&raised, &[1], &s1, false);
        assert_eq!(cmds, vec![z("0xv", "top")]);
        // The veil was recreated (new address, spawned at top above 0xt): restack.
        let renewed = vec![win("0xc", 1, true, 1, R), win("0xt", 1, true, 0, R), veil("0xw", "0xc", 1, R)];
        let (cmds, _, _) = plan(&renewed, &[1], &s1, false);
        assert_eq!(cmds, vec![z("0xw", "top"), z("0xt", "top")]);
    }

    #[test]
    fn hostile_titles_and_bad_addresses_are_ignored() {
        let mut v = veil("0x1a", "0xa", 1, R);
        v.initial_title = "tm-veil:0xa\" }) os.exit() --".into();
        let cs = vec![win("0xa", 1, true, 0, [0, 0, 10, 10]), v];
        let (cmds, _, placed) = plan(&cs, &[1], &VeilState::default(), true);
        assert!(cmds.is_empty() && placed.is_empty());
        let raw = crate::json::from_str(
            r#"[{"address":"0xzz","at":[0,0],"size":[1,1]},{"address":"0xab","pid":7,"initialTitle":"tm-veil:0xcd","at":[1,2],"size":[3,4],"workspace":{"id":5},"floating":true,"pinned":false,"mapped":true,"hidden":false,"focusHistoryID":2,"fullscreen":0}]"#,
        )
        .unwrap();
        let cs = parse_clients(&raw);
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].rect(), [1, 2, 3, 4]);
        assert_eq!((cs[0].ws, cs[0].floating, cs[0].fhid, cs[0].fullscreen, cs[0].pid), (5, true, 2, false, 7));
        for c in plan(&cs, &[5], &VeilState::default(), true).0 {
            assert!(hypr::safe_command(&c));
        }
    }

    #[test]
    fn veil_follows_a_window_into_a_special_workspace() {
        let raw = crate::json::from_str(
            r#"[{"address":"0xa","pid":100,"at":[300,200],"size":[640,480],"workspace":{"id":-98,"name":"special:magic"},"floating":true},
                {"address":"0xb","pid":100,"at":[0,0],"size":[1,1],"workspace":{"id":-97,"name":"special:a\" }) os.exit() --"}},
                {"address":"0x1a","pid":7,"initialTitle":"tm-veil:0xa","at":[300,200],"size":[640,480],"workspace":{"id":1,"name":"1"},"floating":true}]"#,
        )
        .unwrap();
        let cs = parse_clients(&raw);
        assert_eq!(cs[0].ws_name, "special:magic");
        assert_eq!(cs[1].ws_name, "", "hostile names are dropped");
        assert_eq!(cs[2].ws_name, "", "regular workspaces carry no name");
        let (cmds, _, _) = plan(&[cs[0].clone(), cs[2].clone()], &[], &VeilState::default(), false);
        assert_eq!(
            cmds,
            vec![r#"dispatch hl.dsp.window.move({ workspace = "special:magic", follow = false, window = "address:0x1a" })"#.to_string()]
        );
        assert!(cmds.iter().all(|c| hypr::safe_command(c)));
        // A special workspace without a valid name: no move at all.
        let mut nameless = cs[0].clone();
        nameless.ws_name.clear();
        let (cmds, _, _) = plan(&[nameless, cs[2].clone()], &[], &VeilState::default(), false);
        assert!(cmds.is_empty(), "{cmds:?}");
        for ok in ["special:magic", "special:a.b_c-1"] {
            assert!(valid_special_ws(ok), "{ok}");
        }
        let long = format!("special:{}", "x".repeat(70));
        for bad in ["special:", "magic", "special:a b", "special:a\"", "special:é", long.as_str()] {
            assert!(!valid_special_ws(bad), "{bad:?}");
        }
    }

    #[test]
    fn placed_never_lists_unauthenticated_or_unfrozen_targets() {
        let rw = win("0xa", 1, true, 0, R);
        let v = veil("0x1a", "0xa", 1, R);
        // Authentic veil, frozen target: placed.
        assert_eq!(placed_veils(&[rw.clone(), v.clone()], &shell(), &frozen_a()).len(), 1);
        // The target was resumed (not frozen any more): never placed.
        assert!(placed_veils(&[rw.clone(), v.clone()], &shell(), &BTreeSet::new()).is_empty());
        let (_, _, placed) =
            plan_veil_sync(&[rw.clone(), v.clone()], &[1], &VeilState::default(), false, &shell(), &BTreeSet::new());
        assert!(placed.is_empty());
        // A client titled like a veil but not owned by our shell.
        let mut fake = v;
        fake.pid = 4242;
        assert!(placed_veils(&[rw, fake], &shell(), &frozen_a()).is_empty());
    }

    #[test]
    fn failed_forced_restack_is_retried_by_the_next_normal_sync() {
        let cs = vec![win("0xc", 1, true, 2, R), win("0xt", 1, true, 1, [50, 50, 300, 300]), veil("0xv", "0xc", 1, R)];
        let frozen = all_frozen(&cs);
        let first = plan_veil_sync_full(&cs, &[1], &VeilState::default(), false, &shell(), &frozen);
        assert!(!first.cmds.is_empty());
        let enforced = first.next.clone();
        // Same misplaced stack, forced: the restack is sent again...
        let forced = plan_veil_sync_full(&cs, &[1], &enforced, true, &shell(), &frozen);
        assert!(!forced.cmds.is_empty());
        assert_eq!(forced.restacked, vec![1]);
        // ...and if the batch fails, zsig is invalidated and normal sync retries.
        let kept = state_after_failed_batch(&enforced, &forced.restacked);
        assert!(!kept.zsig.contains_key(&1));
        assert_eq!(kept.geo, enforced.geo, "glue points are kept");
        let retry = plan_veil_sync_full(&cs, &[1], &kept, false, &shell(), &frozen);
        assert!(!retry.cmds.is_empty(), "the next normal sync restacks again");
        // Once clients actually reflects the restacked order, normal sync is a no-op.
        let stacked = vec![win("0xc", 1, true, 2, R), veil("0xv", "0xc", 1, R), win("0xt", 1, true, 1, [50, 50, 300, 300])];
        assert!(plan_veil_sync_full(&stacked, &[1], &enforced, false, &shell(), &frozen).cmds.is_empty());
    }

    #[test]
    fn state_roundtrip_is_validated() {
        let mut st = VeilState::default();
        st.geo.insert("0xa".into(), geo("0x1a", 3, [1, 2, 3, 4]));
        st.zsig.insert(-98, "t:|f:".into());
        assert_eq!(VeilState::from_json(&st.to_json()), st);
        // Legacy bare rects (no veil instance) are dropped.
        let bad = crate::json::from_str(
            r#"{"geo":{"nope":{"veil":"0x1","ws":1,"rect":[1,2,3,4]},"0xb":[1,2,3,4],"0xc":{"veil":"bad","ws":1,"rect":[1,2,3,4]}},"zsig":{"x":"y"}}"#,
        )
        .unwrap();
        assert_eq!(VeilState::from_json(&bad), VeilState::default());
        let mons = crate::json::from_str(
            r#"[{"activeWorkspace":{"id":1},"specialWorkspace":{"id":0}},{"activeWorkspace":{"id":2},"specialWorkspace":{"id":-98}}]"#,
        )
        .unwrap();
        assert_eq!(parse_visible_ws(&mons), vec![1, 2, -98]);
    }
}
