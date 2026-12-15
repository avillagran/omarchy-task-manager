//! Hyprland IPC over its sockets, with deadlines and byte caps: a hung or
//! flooding compositor must never stall or bloat the engine.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(2);
/// Largest reply accepted (clients/binds on a busy desktop stay far below).
pub const REPLY_CAP: usize = 4 * 1024 * 1024;
/// Longest socket2 event line forwarded.
pub const EVENT_LINE_CAP: usize = 4096;

/// The live instance signature (the directory holding `.socket.sock`):
/// `$HYPRLAND_INSTANCE_SIGNATURE` when it is live, else the first live one.
fn instance_sig(rt: &str) -> Option<String> {
    let cur = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").unwrap_or_default();
    let ok = |sig: &str| {
        valid_signature(sig) && Path::new(&format!("{rt}/hypr/{sig}/.socket.sock")).exists()
    };
    if ok(&cur) {
        return Some(cur);
    }
    // Stale signature (compositor restarted under us): first live instance.
    let mut names: Vec<String> = std::fs::read_dir(format!("{rt}/hypr"))
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    names.sort();
    names.into_iter().find(|n| ok(n))
}

/// A signature as Hyprland names its runtime directory: one path component
/// of printable ASCII.
pub fn valid_signature(sig: &str) -> bool {
    !sig.is_empty()
        && sig.len() <= 128
        && sig != "."
        && sig != ".."
        && sig.bytes().all(|b| b.is_ascii_graphic() && b != b'/')
}

fn instance_dir(rt: &str) -> Option<String> {
    instance_sig(rt).map(|sig| format!("{rt}/hypr/{sig}"))
}

/// The compositor instance we talk to right now (None: no live compositor).
/// A new session or a compositor restart has a new signature.
pub fn instance_signature() -> Option<String> {
    let rt = crate::safefs::xdg_runtime().ok()?;
    instance_sig(&rt)
}

fn socket(name: &str) -> Option<UnixStream> {
    let rt = crate::safefs::xdg_runtime().ok()?;
    let dir = instance_dir(&rt)?;
    UnixStream::connect(format!("{dir}/{name}")).ok()
}

/// One request on the command socket ("j/clients", "dispatch ...").
/// None on timeout, error or a reply over `cap`.
pub fn request_capped(req: &str, cap: usize) -> Option<String> {
    let mut s = socket(".socket.sock")?;
    s.set_write_timeout(Some(TIMEOUT)).ok()?;
    s.write_all(req.as_bytes()).ok()?;
    let deadline = Instant::now() + TIMEOUT;
    let mut out = Vec::new();
    let mut buf = [0u8; 65536];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        s.set_read_timeout(Some(left.max(Duration::from_millis(1)))).ok()?;
        let n = s.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        if out.len() + n > cap {
            return None;
        }
        out.extend_from_slice(&buf[..n]);
    }
    String::from_utf8(out).ok()
}

pub fn request(req: &str) -> Option<String> {
    request_capped(req, REPLY_CAP)
}

/// Parsed JSON reply of a `j/...` query.
pub fn query(what: &str) -> Option<crate::json::Value> {
    crate::json::from_str(&request(&format!("j/{what}"))?).ok()
}

/// A window address as Hyprland prints it ("0x" + hex): the only shape
/// ever interpolated into a dispatch.
pub fn valid_address(a: &str) -> bool {
    a.len() > 2
        && a.len() <= 34
        && a.starts_with("0x")
        && a[2..].bytes().all(|c| c.is_ascii_hexdigit())
}

pub fn dispatch(lua: &str) -> bool {
    request_capped(&format!("dispatch {lua}"), 4096)
        .map(|r| r.trim() == "ok")
        .unwrap_or(false)
}

/// Option names as Hyprland prints them ("misc:enable_anr_dialog"): the only
/// shape ever sent to `getoption`.
pub fn valid_option(opt: &str) -> bool {
    !opt.is_empty()
        && opt.len() <= 64
        && opt
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b':' | b'.' | b'-'))
}

fn get_option(opt: &str) -> Option<crate::json::Value> {
    if !valid_option(opt) {
        return None;
    }
    crate::json::from_str(&request_capped(&format!("j/getoption {opt}"), 4096)?).ok()
}

/// Boolean option: `.bool`, or `.int != 0` on builds that print ints.
pub fn get_option_bool(opt: &str) -> Option<bool> {
    let v = get_option(opt)?;
    parse_option_bool(&v)
}

/// Integer option: `.int`.
pub fn get_option_int(opt: &str) -> Option<i64> {
    get_option(opt)?.get("int")?.as_i64()
}

pub fn parse_option_bool(v: &crate::json::Value) -> Option<bool> {
    if let Some(b) = v.get("bool").and_then(crate::json::Value::as_bool) {
        return Some(b);
    }
    v.get("int").and_then(crate::json::Value::as_i64).map(|n| n != 0)
}

/// Runtime Lua (`hl.config(...)`): never touches the user's files and dies
/// with the compositor. Callers build `lua` from constants and plain ints.
pub fn eval(lua: &str) -> bool {
    if !safe_command(lua) {
        return false;
    }
    request_capped(&format!("eval {lua}"), 4096)
        .map(|r| r.trim() == "ok")
        .unwrap_or(false)
}

/// One batch command: printable ASCII only, so no newline, `;` (the batch
/// separator) or control character can split or extend it.
pub fn safe_command(c: &str) -> bool {
    !c.is_empty() && c.len() <= 1024 && c.bytes().all(|b| (0x20..0x7f).contains(&b) && b != b';')
}

/// Most commands sent in one `[[BATCH]]` request.
pub const BATCH_MAX: usize = 64;

/// The `[[BATCH]]` request for `cmds`, or None when any command is unsafe.
pub fn batch_request(cmds: &[String]) -> Option<String> {
    if cmds.is_empty() || cmds.len() > BATCH_MAX || !cmds.iter().all(|c| safe_command(c)) {
        return None;
    }
    Some(format!("[[BATCH]]{}", cmds.join(";")))
}

/// True when the batch answered exactly `expected` replies and every one
/// is "ok" (replies are blank-line joined): a short reply means commands
/// were dropped.
pub fn batch_ok(reply: &str, expected: usize) -> bool {
    let mut n = 0;
    for tok in reply.split_whitespace() {
        if tok != "ok" {
            return false;
        }
        n += 1;
    }
    expected > 0 && n == expected
}

/// Several commands over ONE socket round trip (`[[BATCH]]a;b;c`), in
/// chunks of BATCH_MAX. True when every command answered "ok".
pub fn batch(cmds: &[String]) -> bool {
    let mut all = true;
    for chunk in cmds.chunks(BATCH_MAX) {
        let Some(req) = batch_request(chunk) else {
            return false;
        };
        all &= request_capped(&req, 64 * 1024).map(|r| batch_ok(&r, chunk.len())).unwrap_or(false);
    }
    all
}

/// Option keys polled by the Compositor FPS tab.
pub const FPS_OPTION_KEYS: &[&str] = &[
    "debug:overlay",
    "debug:damage_blink",
    "decoration:blur:enabled",
    "decoration:blur:xray",
    "decoration:shadow:enabled",
    "render:cm_enabled",
    "render:direct_scanout",
    "render:new_render_scheduling",
    "animations:enabled",
];

/// Parse a `[[BATCH]]` reply made of JSON-returning commands (`j/...`).
/// Walks with a prefix JSON parser so embedded `\n\n` inside `j/layers` or
/// third-party plugin descriptions can never shift positional replies; any
/// non-JSON error reply (e.g. `no such option`) skips cleanly to `\n\n\n`.
pub fn parse_batch_json_replies(raw: &str, expected: usize) -> Vec<Option<crate::json::Value>> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::with_capacity(expected);
    while i < bytes.len() && out.len() < expected {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if matches!(bytes[i], b'{' | b'[') {
            if let Ok((v, used)) = crate::json::from_prefix(&bytes[i..]) {
                let rest = &raw[i + used..];
                let end_ok = rest.is_empty()
                    || rest.starts_with("\n\n\n")
                    || rest
                        .find("\n\n\n")
                        .map(|p| rest[..p].bytes().all(|b| b.is_ascii_whitespace()))
                        .unwrap_or_else(|| rest.bytes().all(|b| b.is_ascii_whitespace()));
                if end_ok {
                    out.push(Some(v));
                    i += used;
                    continue;
                }
            }
        }
        // Non-JSON error line (e.g. "no such option"): skip to the batch separator.
        out.push(None);
        if let Some(pos) = raw[i..].find("\n\n\n") {
            i += pos + 3;
        } else {
            break;
        }
    }
    out
}

fn fps_monitor_obj(m: &crate::json::Value) -> crate::json::Value {
    crate::json!({
        "name": m.get("name").and_then(crate::json::Value::as_str).unwrap_or(""),
        "w": m.get("width").and_then(crate::json::Value::as_i64).unwrap_or(0),
        "h": m.get("height").and_then(crate::json::Value::as_i64).unwrap_or(0),
        "hz": m.get("refreshRate").and_then(crate::json::Value::as_f64).unwrap_or(60.0),
        "scale": m.get("scale").and_then(crate::json::Value::as_f64).unwrap_or(1.0),
        "focused": m.get("focused").and_then(crate::json::Value::as_bool).unwrap_or(false),
    })
}

fn fps_layers_for_monitor(ld: &crate::json::Value, mon_name: &str) -> Vec<crate::json::Value> {
    let Some(obj) = ld.as_object() else {
        return Vec::new();
    };
    let mv = if !mon_name.is_empty() {
        obj.get(mon_name).or_else(|| obj.values().next())
    } else {
        obj.values().next()
    };
    let Some(levels) = mv.and_then(|v| v.get("levels")).and_then(crate::json::Value::as_object) else {
        return Vec::new();
    };
    let mut rows: Vec<(i64, String, i64, i64, String)> = Vec::new();
    for (lvl, items) in levels {
        let Some(arr) = items.as_array() else { continue };
        for s in arr {
            let w = s.get("w").and_then(crate::json::Value::as_i64).unwrap_or(0);
            let h = s.get("h").and_then(crate::json::Value::as_i64).unwrap_or(0);
            let ns = s
                .get("namespace")
                .and_then(crate::json::Value::as_str)
                .unwrap_or("")
                .to_string();
            rows.push((w.saturating_mul(h), ns, w, h, lvl.clone()));
        }
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.into_iter()
        .take(8)
        .map(|(area, ns, w, h, lvl)| {
            crate::json!({
                "ns": ns,
                "w": w,
                "h": h,
                "lvl": lvl,
                "area": area,
            })
        })
        .collect()
}

/// Pure-Rust, zero-fork snapshot for the Compositor FPS tab.
/// Sends all 12 JSON queries in a single `[[BATCH]]` round-trip over `.socket.sock`
/// (~0.07 ms vs ~78 ms / 16 forks in Python+hyprctl), falling back to sequential
/// queries if the batch reply count does not match.
pub fn fps_snapshot_json() -> String {
    let mut cmds: Vec<String> = Vec::with_capacity(3 + FPS_OPTION_KEYS.len());
    cmds.push("j/monitors".to_string());
    for &k in FPS_OPTION_KEYS {
        cmds.push(format!("j/getoption {k}"));
    }
    cmds.push("j/plugin list".to_string());
    cmds.push("j/layers".to_string());
    let expected = cmds.len();

    let replies = batch_request(&cmds)
        .and_then(|req| request_capped(&req, 256 * 1024))
        .map(|raw| parse_batch_json_replies(&raw, expected))
        .filter(|v| v.len() == expected)
        .unwrap_or_else(|| {
            let mut seq = Vec::with_capacity(expected);
            seq.push(query("monitors"));
            for &k in FPS_OPTION_KEYS {
                seq.push(get_option(k));
            }
            seq.push(query("plugin list"));
            seq.push(query("layers"));
            seq
        });

    let mut monitor_val = crate::json::Value::Null;
    let mut monitors_arr: Vec<crate::json::Value> = Vec::new();
    let mut focused_name = String::new();
    if let Some(Some(mons)) = replies.first() {
        if let Some(arr) = mons.as_array() {
            for m in arr {
                monitors_arr.push(fps_monitor_obj(m));
            }
            let picked = arr
                .iter()
                .find(|m| m.get("focused").and_then(crate::json::Value::as_bool) == Some(true))
                .or_else(|| arr.first());
            if let Some(m) = picked {
                focused_name = m
                    .get("name")
                    .and_then(crate::json::Value::as_str)
                    .unwrap_or("")
                    .to_string();
                monitor_val = fps_monitor_obj(m);
            }
        }
    }

    let mut opts = crate::json::Map::new();
    for (idx, &k) in FPS_OPTION_KEYS.iter().enumerate() {
        if let Some(Some(v)) = replies.get(1 + idx) {
            if let Some(b) = parse_option_bool(v) {
                let key = v
                    .get("option")
                    .and_then(crate::json::Value::as_str)
                    .filter(|s| FPS_OPTION_KEYS.contains(s))
                    .unwrap_or(k);
                opts.insert(key.to_string(), crate::json::Value::Bool(b));
            }
        }
    }

    let mut plugins: Vec<crate::json::Value> = Vec::new();
    if let Some(Some(pl)) = replies.get(1 + FPS_OPTION_KEYS.len()) {
        if let Some(arr) = pl.as_array() {
            for item in arr.iter().take(12) {
                if let Some(name) = item.get("name").and_then(crate::json::Value::as_str) {
                    let t = name.trim();
                    if !t.is_empty() {
                        plugins.push(crate::json::Value::String(t.to_string()));
                    }
                }
            }
        }
    }

    let layers = replies
        .get(2 + FPS_OPTION_KEYS.len())
        .and_then(|o| o.as_ref())
        .map(|ld| fps_layers_for_monitor(ld, &focused_name))
        .unwrap_or_default();

    crate::json!({
        "monitor": monitor_val,
        "monitors": monitors_arr,
        "opts": crate::json::Value::Object(opts),
        "plugins": plugins,
        "layers": layers,
    })
    .to_string()
}

/// Event stream (socket2), read line by line with a per-line cap: longer
/// lines are dropped whole and reading continues at the next newline.
/// Returns `false` if the socket cannot be connected (never exits the process).
pub fn try_events(mut on_line: impl FnMut(&str) -> bool) -> bool {
    let Some(mut s) = socket(".socket2.sock") else {
        return false;
    };
    let mut buf = [0u8; 8192];
    let mut line: Vec<u8> = Vec::with_capacity(EVENT_LINE_CAP);
    let mut overflow = false;
    loop {
        let n = match s.read(&mut buf) {
            Ok(0) | Err(_) => return true,
            Ok(n) => n,
        };
        for &b in &buf[..n] {
            if b == b'\n' {
                if !overflow {
                    if let Ok(l) = std::str::from_utf8(&line) {
                        if !on_line(l) {
                            return true;
                        }
                    }
                }
                line.clear();
                overflow = false;
            } else if !overflow {
                if line.len() >= EVENT_LINE_CAP {
                    overflow = true;
                    line.clear();
                } else {
                    line.push(b);
                }
            }
        }
    }
}

/// Event stream (socket2) for the `follow` subcommand (exits 1 if unavailable).
pub fn events(on_line: impl FnMut(&str) -> bool) {
    if !try_events(on_line) {
        eprintln!("follow: cannot connect to the Hyprland event socket");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_and_batches() {
        assert!(valid_option("misc:enable_anr_dialog"));
        assert!(!valid_option("misc:x; dispatch exit"));
        assert!(!valid_option(""));
        let v = crate::json::from_str(r#"{"option": "misc:enable_anr_dialog", "bool": true, "set": false }"#).unwrap();
        assert_eq!(parse_option_bool(&v), Some(true));
        let v = crate::json::from_str(r#"{"option": "x", "int": 0}"#).unwrap();
        assert_eq!(parse_option_bool(&v), Some(false));
        let v = crate::json::from_str(r#"{"option": "x", "str": "y"}"#).unwrap();
        assert_eq!(parse_option_bool(&v), None);
        let ok = vec!["dispatch a".to_string(), "dispatch b".to_string()];
        assert_eq!(batch_request(&ok).as_deref(), Some("[[BATCH]]dispatch a;dispatch b"));
        for bad in ["dispatch a;dispatch exit", "dispatch a\ndispatch exit", "dispatch \u{7}", "dispatch é", ""] {
            assert_eq!(batch_request(&[bad.to_string()]), None, "{bad:?}");
        }
        assert_eq!(batch_request(&[]), None);
        assert_eq!(batch_request(&vec!["dispatch a".to_string(); BATCH_MAX + 1]), None);
        assert!(batch_ok("ok\n\n\nok", 2));
        assert!(!batch_ok("ok\n\n\nerror", 2));
        assert!(!batch_ok("", 0));
        assert!(!batch_ok("", 3));
        // One "ok" for three commands: two were dropped.
        assert!(!batch_ok("ok", 3));
        assert!(!batch_ok("ok\n\nok\n\nok\n\nok", 3));
        assert!(batch_ok("ok\n\nok\n\nok", 3));
    }

    #[test]
    fn batch_json_prefix_handles_errors_and_blank_lines() {
        let raw = concat!(
            "[{\"name\":\"DP-1\",\"focused\":true}]\n\n\n",
            "no such option\n\n\n",
            "{\"option\":\"animations:enabled\",\"bool\":true}\n\n\n",
            "[{\"name\":\"hyprbars\",\"description\":\"a\\n\\n\\nb\"}]\n\n\n",
            "{\"DP-1\":{\"levels\":{\n\n\"2\":[{\"namespace\":\"bar\",\"w\":1920,\"h\":32}]}}}"
        );
        let parts = parse_batch_json_replies(raw, 5);
        assert_eq!(parts.len(), 5);
        assert!(parts[0].as_ref().unwrap().as_array().is_some());
        assert!(parts[1].is_none());
        assert_eq!(
            parts[2].as_ref().unwrap().get("bool").and_then(crate::json::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            parts[3].as_ref().unwrap()[0].get("name").and_then(crate::json::Value::as_str),
            Some("hyprbars")
        );
        let layers = fps_layers_for_monitor(parts[4].as_ref().unwrap(), "DP-1");
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0]["ns"].as_str(), Some("bar"));
        assert_eq!(layers[0]["area"].as_i64(), Some(1920 * 32));
    }

    #[test]
    fn addresses() {
        assert!(valid_address("0xaaab0a3c8500"));
        assert!(!valid_address("0x"));
        assert!(!valid_address("0xzz"));
        assert!(!valid_address("0x1\" }) os.exit() --"));
        assert!(valid_signature("4520b30d_1733150000_123456"));
        for bad in ["", ".", "..", "a/b", "a b", "x\n"] {
            assert!(!valid_signature(bad), "{bad:?}");
        }
    }
}
