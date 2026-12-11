//! Rootless multi-GPU telemetry: NVIDIA (`nvidia-smi` when present), Apple Silicon
//! (`aurora`/`asahi` `agx_stats` + `gpu_memory`), AMD (`amdgpu`), Intel (`i915`/`xe`),
//! and generic DRM/GEM per-process engine & memory accounting (`/proc/<pid>/fdinfo/*`).

use crate::json::{self, Map, Value};
use crate::{cap_str, read_trim, runtime};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SAMPLE_FILE: &str = "gpu_sample.json";
const MIB: u64 = 1024 * 1024;
const MAX_CMD_OUT: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct EngineStat {
    pub name: String,
    pub pct: f64,
}

#[derive(Debug, Clone)]
pub struct GpuInfo {
    pub id: String,
    pub index: usize,
    pub name: String,
    pub vendor: String,
    pub driver: String,
    pub unified: bool,
    pub util_pct: f64,
    pub mem_util_pct: Option<f64>,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub temp_c: Option<f64>,
    pub power_w: Option<f64>,
    pub power_limit_w: Option<f64>,
    pub clock_mhz: Option<u64>,
    pub clock_max_mhz: Option<u64>,
    pub fan_pct: Option<u64>,
    pub pstate: Option<String>,
    pub jobs_per_s: Option<u64>,
    pub engines: Vec<EngineStat>,
}

#[derive(Debug, Clone)]
pub struct GpuProc {
    pub gpu_id: String,
    pub pid: u64,
    pub name: String,
    pub detail: String,
    pub kind: String,
    pub gpu_pct: f64,
    pub mem_mb: u64,
    pub enc_pct: Option<f64>,
    pub dec_pct: Option<f64>,
    pub engines: BTreeMap<String, f64>,
}

#[derive(Debug, Default, Clone)]
struct AgxStats {
    busy_ns: u64,
    jobs: u64,
    pstate: Option<u64>,
    power_mw: Option<u64>,
    util_max: f64,
    temp_c: Option<f64>,
    clock_mhz: Option<u64>,
}

#[derive(Debug, Default, Clone)]
struct AgxMem {
    user_resident: u64,
    kernel_resident: u64,
    limit: u64,
}

#[derive(Debug, Default, Clone)]
pub struct FdinfoDrm {
    pub driver: String,
    pub client_id: String,
    pub resident_bytes: u64,
    pub engines_ns: BTreeMap<String, u64>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn apple_gpu_name(compatible: &str) -> String {
    for tok in compatible.split(|c: char| c == '\0' || c == '\n' || c == ' ') {
        let t = tok.trim();
        let name = match t {
            "apple,agx-t8103" => Some("Apple M1 GPU"),
            "apple,agx-t6000" => Some("Apple M1 Pro GPU"),
            "apple,agx-t6001" => Some("Apple M1 Max GPU"),
            "apple,agx-t6002" => Some("Apple M1 Ultra GPU"),
            "apple,agx-t8112" => Some("Apple M2 GPU"),
            "apple,agx-t6020" => Some("Apple M2 Pro GPU"),
            "apple,agx-t6021" => Some("Apple M2 Max GPU"),
            "apple,agx-t6022" => Some("Apple M2 Ultra GPU"),
            "apple,agx-t8122" => Some("Apple M3 GPU"),
            "apple,agx-t6030" => Some("Apple M3 Pro GPU"),
            "apple,agx-t6031" | "apple,agx-t6034" => Some("Apple M3 Max GPU"),
            "apple,agx-t8132" => Some("Apple M4 GPU"),
            "apple,agx-t6040" => Some("Apple M4 Pro GPU"),
            "apple,agx-t6041" => Some("Apple M4 Max GPU"),
            _ => None,
        };
        if let Some(n) = name {
            return n.to_string();
        }
    }
    "Apple Silicon GPU".to_string()
}

fn parse_agx_stats(text: &str) -> AgxStats {
    let mut s = AgxStats::default();
    let mut temp_raw: Option<f64> = None;
    let mut temp_scale: Option<f64> = None;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else {
            continue;
        };
        match k {
            "busy_ns" => s.busy_ns = v.parse().unwrap_or(0),
            "jobs" => s.jobs = v.parse().unwrap_or(0),
            "pstate" => s.pstate = v.parse().ok(),
            "power_mw" => s.power_mw = v.parse().ok(),
            "util1" | "util2" | "util3" | "util4" => {
                if let Ok(u) = v.parse::<f64>() {
                    if u > s.util_max {
                        s.util_max = u.clamp(0.0, 100.0);
                    }
                }
            }
            "temperature_raw" => temp_raw = v.parse().ok(),
            "temperature_scale" => temp_scale = v.parse().ok(),
            "requested_frequency_hz" => {
                s.clock_mhz = v.parse::<u64>().ok().map(|hz| hz / 1_000_000);
            }
            _ => {}
        }
    }
    if let (Some(raw), Some(scale)) = (temp_raw, temp_scale) {
        if raw > 0.0 && scale > 0.0 {
            let c = raw / (scale * 64.0);
            if (0.0..=150.0).contains(&c) {
                s.temp_c = Some(round1(c));
            }
        }
    }
    s
}

fn parse_agx_mem(text: &str) -> AgxMem {
    let mut m = AgxMem::default();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else {
            continue;
        };
        let Ok(n) = v.parse::<u64>() else { continue };
        match k {
            "user_resident" => m.user_resident = n,
            "kernel_resident" => m.kernel_resident = n,
            "limit" => m.limit = n,
            _ => {}
        }
    }
    m
}

pub fn agx_resident_bytes(text: &str) -> u64 {
    let m = parse_agx_mem(text);
    m.user_resident.saturating_add(m.kernel_resident)
}

/// Parse `/proc/PID/fdinfo/FD` for both DRM resident memory (including raw
/// unitless bytes used by `aurora`) and `drm-engine-*` nanoseconds.
pub fn parse_drm_fdinfo_full(text: &str) -> Option<FdinfoDrm> {
    let mut out = FdinfoDrm::default();
    let mut found = false;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("drm-driver:") {
            out.driver = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("drm-client-id:") {
            out.client_id = v.trim().to_string();
        } else if line.starts_with("drm-resident-") {
            if let Some((_, rest)) = line.split_once(':') {
                let mut parts = rest.split_whitespace();
                let Some(val) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let bytes = match parts.next() {
                    None | Some("B") => val,
                    Some("KiB") | Some("kB") => val.saturating_mul(1024),
                    Some("MiB") | Some("MB") => val.saturating_mul(1024 * 1024),
                    Some("GiB") | Some("GB") => val.saturating_mul(1024 * 1024 * 1024),
                    _ => continue,
                };
                out.resident_bytes = out.resident_bytes.saturating_add(bytes);
                found = true;
            }
        } else if let Some(rest_key) = line.strip_prefix("drm-engine-") {
            if let Some((eng, rest)) = rest_key.split_once(':') {
                let mut parts = rest.split_whitespace();
                let Some(val) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
                    continue;
                };
                let ns = match parts.next() {
                    None | Some("ns") => val,
                    Some("us") => val.saturating_mul(1_000),
                    Some("ms") => val.saturating_mul(1_000_000),
                    Some("s") => val.saturating_mul(1_000_000_000),
                    _ => continue,
                };
                let norm = normalize_engine_name(eng.trim());
                *out.engines_ns.entry(norm).or_insert(0) += ns;
                found = true;
            }
        }
    }
    if found && !out.driver.is_empty() && !out.client_id.is_empty() {
        Some(out)
    } else {
        None
    }
}

fn normalize_engine_name(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "fragment" => "Fragment".to_string(),
        "vertex" => "Vertex".to_string(),
        "compute" | "ccs" => "Compute".to_string(),
        "render" | "rcs" | "3d" | "gfx" => "Render".to_string(),
        "video" | "vcs" | "vcn" | "dec" | "enc" | "media" => "Video".to_string(),
        "copy" | "bcs" | "dma" | "sdma" => "Copy".to_string(),
        other => {
            let mut c = other.chars();
            match c.next() {
                Some(f) => format!("{}{}", f.to_ascii_uppercase(), c.as_str()),
                None => "Engine".to_string(),
            }
        }
    }
}

fn parse_pp_dpm_sclk(text: &str) -> (Option<u64>, Option<u64>) {
    let mut cur = None;
    let mut max = None;
    for line in text.lines() {
        let active = line.contains('*');
        for tok in line.split_whitespace() {
            if let Some(mhz_s) = tok.strip_suffix("Mhz").or_else(|| tok.strip_suffix("MHz")) {
                if let Ok(mhz) = mhz_s.parse::<u64>() {
                    if max.is_none_or(|m| mhz > m) {
                        max = Some(mhz);
                    }
                    if active {
                        cur = Some(mhz);
                    }
                }
            }
        }
    }
    (cur, max)
}

fn run_bounded(bin: &str, args: &[&str], timeout_ms: u64) -> Option<String> {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;

    if !Path::new(bin).is_file() {
        return None;
    }
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Put child in its own process group so timeout/cap cleanup kills descendants too.
    unsafe {
        cmd.pre_exec(|| {
            if libc_setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().ok()?;
    let pid = child.id() as i32;
    let mut stdout = child.stdout.take()?;
    let fd = stdout.as_raw_fd();
    unsafe {
        let flags = libc_fcntl(fd, 3 /* F_GETFL */, 0);
        if flags >= 0 {
            let _ = libc_fcntl(fd, 4 /* F_SETFL */, flags | 0o4000 /* O_NONBLOCK */);
        }
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let mut eof = false;
    loop {
        if Instant::now() >= deadline {
            unsafe { libc_kill(-pid, 9); }
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        if !eof && buf.len() < MAX_CMD_OUT {
            let want = tmp.len().min(MAX_CMD_OUT - buf.len());
            match stdout.read(&mut tmp[..want]) {
                Ok(0) => eof = true,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => eof = true,
            }
        }
        if buf.len() >= MAX_CMD_OUT {
            unsafe { libc_kill(-pid, 9); }
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        if eof {
            if let Ok(Some(st)) = child.try_wait() {
                return if st.success() { String::from_utf8(buf).ok() } else { None };
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    String::from_utf8(buf).ok()
}

extern "C" {
    #[link_name = "setpgid"]
    fn libc_setpgid(pid: i32, pgid: i32) -> i32;
    #[link_name = "fcntl"]
    fn libc_fcntl(fd: i32, cmd: i32, arg: i32) -> i32;
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

fn parse_opt_f64(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() || t == "-" || t.eq_ignore_ascii_case("n/a") || t.eq_ignore_ascii_case("[n/a]") {
        return None;
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn parse_opt_u64(s: &str) -> Option<u64> {
    parse_opt_f64(s).map(|v| v.max(0.0).round() as u64)
}

fn parse_nvidia_gpus_csv(text: &str) -> Vec<GpuInfo> {
    let mut out = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split(',').map(str::trim).collect();
        if cols.len() < 14 {
            continue;
        }
        let idx: usize = match cols[0].parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let name = cols[2].to_string();
        let util_pct = parse_opt_f64(cols[3]).unwrap_or(0.0).clamp(0.0, 100.0);
        let mem_util_pct = parse_opt_f64(cols[4]).map(|v| v.clamp(0.0, 100.0));
        let mem_used_mb = parse_opt_u64(cols[5]).unwrap_or(0);
        let mem_total_mb = parse_opt_u64(cols[6]).unwrap_or(0);
        let temp_c = parse_opt_f64(cols[7]).map(round1);
        let power_w = parse_opt_f64(cols[8]).map(round1);
        let power_limit_w = parse_opt_f64(cols[9]).map(round1);
        let clock_mhz = parse_opt_u64(cols[10]);
        let clock_max_mhz = parse_opt_u64(cols[11]);
        let fan_pct = parse_opt_u64(cols[12]);
        let pstate = {
            let p = cols[13];
            if p.is_empty() || p.eq_ignore_ascii_case("n/a") {
                None
            } else {
                Some(p.to_string())
            }
        };
        let mut engines = vec![EngineStat {
            name: "SM".to_string(),
            pct: round1(util_pct),
        }];
        if let Some(mu) = mem_util_pct {
            engines.push(EngineStat {
                name: "Mem".to_string(),
                pct: round1(mu),
            });
        }
        out.push(GpuInfo {
            id: format!("nvidia:{idx}"),
            index: idx,
            name,
            vendor: "nvidia".to_string(),
            driver: "nvidia".to_string(),
            unified: false,
            util_pct: round1(util_pct),
            mem_util_pct: mem_util_pct.map(round1),
            mem_used_mb,
            mem_total_mb,
            temp_c,
            power_w,
            power_limit_w,
            clock_mhz,
            clock_max_mhz,
            fan_pct,
            pstate,
            jobs_per_s: None,
            engines,
        });
    }
    out
}

fn proc_detail(pid: u64, fallback_cmd: &str) -> (String, String) {
    let comm = read_trim(&format!("/proc/{pid}/comm")).unwrap_or_else(|| fallback_cmd.to_string());
    let detail = fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .map(|bytes| {
            let parts: Vec<String> = bytes
                .split(|b| *b == 0)
                .filter(|s| !s.is_empty())
                .take(4)
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            if parts.is_empty() {
                String::new()
            } else {
                // Keep basename of argv[0] + short hint of argv[1]
                let first = parts[0].rsplit('/').next().unwrap_or(&parts[0]);
                if parts.len() > 1 {
                    let arg = parts[1].rsplit('/').next().unwrap_or(&parts[1]);
                    if !arg.starts_with("--") && arg != first {
                        format!("{first} {arg}")
                    } else {
                        first.to_string()
                    }
                } else {
                    first.to_string()
                }
            }
        })
        .unwrap_or_default();
    let name = if comm.is_empty() {
        fallback_cmd.to_string()
    } else {
        comm
    };
    let clean_detail = if detail.is_empty() || detail == name {
        String::new()
    } else {
        cap_str(&detail)
    };
    (cap_str(&name), clean_detail)
}

fn parse_nvidia_pmon(text: &str) -> Vec<GpuProc> {
    // Columns with `-s um`:
    // gpu  pid  type  sm  mem  enc  dec  jpg  ofa  fb  ccpm  command...
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = t.split_whitespace().collect();
        if cols.len() < 11 {
            continue;
        }
        let Ok(gpu_idx) = cols[0].parse::<usize>() else { continue };
        let Ok(pid) = cols[1].parse::<u64>() else { continue };
        let kind = cols[2].to_string();
        let sm = parse_opt_f64(cols[3]).unwrap_or(0.0).clamp(0.0, 100.0);
        let mem = parse_opt_f64(cols[4]).unwrap_or(0.0).clamp(0.0, 100.0);
        let enc = parse_opt_f64(cols[5]).map(|v| round1(v.clamp(0.0, 100.0)));
        let dec = parse_opt_f64(cols[6]).map(|v| round1(v.clamp(0.0, 100.0)));
        // `fb` is column 9 (when jpg+ofa present, cols.len() >= 12) or col 7 on older drivers
        let (fb_mb, cmd_col) = if cols.len() >= 12 {
            (parse_opt_u64(cols[9]).unwrap_or(0), cols[11])
        } else {
            (parse_opt_u64(cols[7]).unwrap_or(0), cols[cols.len() - 1])
        };
        let (name, detail) = proc_detail(pid, cmd_col);
        let mut engines = BTreeMap::new();
        if sm > 0.0 {
            engines.insert("SM".to_string(), round1(sm));
        }
        if mem > 0.0 {
            engines.insert("Mem".to_string(), round1(mem));
        }
        if let Some(e) = enc.filter(|v| *v > 0.0) {
            engines.insert("Enc".to_string(), e);
        }
        if let Some(d) = dec.filter(|v| *v > 0.0) {
            engines.insert("Dec".to_string(), d);
        }
        let gpu_pct = round1(sm.max(enc.unwrap_or(0.0)).max(dec.unwrap_or(0.0)));
        out.push(GpuProc {
            gpu_id: format!("nvidia:{gpu_idx}"),
            pid,
            name,
            detail,
            kind,
            gpu_pct,
            mem_mb: fb_mb,
            enc_pct: enc,
            dec_pct: dec,
            engines,
        });
    }
    out
}

fn collect_nvidia() -> (Vec<GpuInfo>, Vec<GpuProc>) {
    if !Path::new("/proc/driver/nvidia/gpus").is_dir() {
        return (Vec::new(), Vec::new());
    }
    let Some(csv) = run_bounded(
        "/usr/bin/nvidia-smi",
        &[
            "--query-gpu=index,uuid,name,utilization.gpu,utilization.memory,memory.used,memory.total,temperature.gpu,power.draw,power.limit,clocks.current.graphics,clocks.max.graphics,fan.speed,pstate",
            "--format=csv,noheader,nounits",
        ],
        2000,
    ) else {
        return (Vec::new(), Vec::new());
    };
    let mut gpus = parse_nvidia_gpus_csv(&csv);
    if gpus.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let procs = run_bounded("/usr/bin/nvidia-smi", &["pmon", "-c", "1", "-s", "um"], 2000)
        .map(|t| parse_nvidia_pmon(&t))
        .unwrap_or_default();
    // Fold peak enc/dec from pmon into GPU engine bars when active.
    for g in &mut gpus {
        let mut max_enc = 0.0f64;
        let mut max_dec = 0.0f64;
        for p in procs.iter().filter(|p| p.gpu_id == g.id) {
            if let Some(e) = p.enc_pct {
                max_enc = max_enc.max(e);
            }
            if let Some(d) = p.dec_pct {
                max_dec = max_dec.max(d);
            }
        }
        if max_enc > 0.0 {
            g.engines.push(EngineStat { name: "Enc".to_string(), pct: round1(max_enc) });
        }
        if max_dec > 0.0 {
            g.engines.push(EngineStat { name: "Dec".to_string(), pct: round1(max_dec) });
        }
    }
    (gpus, procs)
}

fn read_prev_sample() -> Value {
    runtime()
        .and_then(|d| d.read_string(SAMPLE_FILE))
        .and_then(|s| json::from_str(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn write_sample(v: &Value) {
    if let Some(d) = runtime() {
        let _ = d.write_atomic(SAMPLE_FILE, v.to_string().as_bytes());
    }
}

fn scan_drm_procs() -> Vec<(u64, FdinfoDrm)> {
    let mut out = Vec::new();
    let Ok(proc_rd) = fs::read_dir("/proc") else {
        return out;
    };
    for ent in proc_rd.flatten() {
        let fname = ent.file_name();
        let Some(pid) = fname.to_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let fd_dir = format!("/proc/{pid}/fd");
        let Ok(fds) = fs::read_dir(&fd_dir) else {
            continue;
        };
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        for f in fds.flatten().take(1024) {
            let Ok(target) = fs::read_link(f.path()) else {
                continue;
            };
            if !target.to_string_lossy().starts_with("/dev/dri/") {
                continue;
            }
            let Some(fd_name) = f.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(text) = read_trim(&format!("/proc/{pid}/fdinfo/{fd_name}")) else {
                continue;
            };
            if let Some(info) = parse_drm_fdinfo_full(&text) {
                if seen.insert((info.driver.clone(), info.client_id.clone())) {
                    out.push((pid, info));
                }
            }
        }
    }
    out
}

fn read_hwmon_metrics(dev_path: &Path) -> (Option<f64>, Option<f64>, Option<f64>, Option<u64>) {
    let hwmon_dir = dev_path.join("hwmon");
    let Ok(rd) = fs::read_dir(&hwmon_dir) else {
        return (None, None, None, None);
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let temp_c = read_trim(&p.join("temp1_input").to_string_lossy())
            .and_then(|s| s.parse::<f64>().ok())
            .map(|mc| round1(mc / 1000.0));
        let power_w = read_trim(&p.join("power1_average").to_string_lossy())
            .or_else(|| read_trim(&p.join("power1_input").to_string_lossy()))
            .and_then(|s| s.parse::<f64>().ok())
            .map(|uw| round1(uw / 1_000_000.0));
        let power_lim = read_trim(&p.join("power1_cap").to_string_lossy())
            .and_then(|s| s.parse::<f64>().ok())
            .map(|uw| round1(uw / 1_000_000.0));
        let fan_pct = read_trim(&p.join("pwm1").to_string_lossy())
            .and_then(|s| s.parse::<u64>().ok())
            .map(|v| (v.min(255) * 100) / 255);
        return (temp_c, power_w, power_lim, fan_pct);
    }
    (None, None, None, None)
}

fn card_has_render_node(dev_path: &Path) -> bool {
    fs::read_dir(dev_path.join("drm"))
        .ok()
        .is_some_and(|rd| {
            rd.flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("renderD"))
        })
}

fn collect_drm(
    skip_nvidia: bool,
    prev: &Value,
    dt_s: Option<f64>,
    next_agx: &mut Map,
    next_procs: &mut Map,
) -> (Vec<GpuInfo>, Vec<GpuProc>) {
    let mut gpus = Vec::new();
    let mut driver_to_gpu: BTreeMap<String, usize> = BTreeMap::new();
    let Ok(rd) = fs::read_dir("/sys/class/drm") else {
        return (Vec::new(), Vec::new());
    };
    let mut cards: Vec<String> = rd
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("card") && n[4..].bytes().all(|b| b.is_ascii_digit()) && n.len() > 4 {
                Some(n)
            } else {
                None
            }
        })
        .collect();
    cards.sort();

    for card in cards {
        let dev_path = Path::new("/sys/class/drm").join(&card).join("device");
        if !dev_path.exists() {
            continue;
        }
        let driver = fs::read_link(dev_path.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        if driver.is_empty() || driver == "apple-drm" || driver == "simpledrm" {
            continue;
        }
        if skip_nvidia && driver == "nvidia" {
            continue;
        }
        let has_agx = dev_path.join("agx_stats").is_file();
        let has_amd = dev_path.join("gpu_busy_percent").is_file() || dev_path.join("mem_info_vram_total").is_file();
        if !has_agx && !has_amd && !card_has_render_node(&dev_path) {
            continue;
        }

        let gpu_id = format!("drm:{card}");
        let idx = gpus.len();
        driver_to_gpu.entry(driver.clone()).or_insert(idx);

        if has_agx {
            let stats = read_trim(&dev_path.join("agx_stats").to_string_lossy())
                .map(|s| parse_agx_stats(&s))
                .unwrap_or_default();
            let mem = read_trim(&dev_path.join("gpu_memory").to_string_lossy())
                .map(|s| parse_agx_mem(&s))
                .unwrap_or_default();
            let compat = fs::read(dev_path.join("of_node/compatible"))
                .ok()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            let name = apple_gpu_name(&compat);
            let mut jobs_per_s = None;
            if let Some(dt) = dt_s {
                if let Some(prev_jobs) = prev
                    .get("agx")
                    .and_then(|a| a.get(&card))
                    .and_then(|c| c.get("jobs"))
                    .and_then(Value::as_u64)
                {
                    if stats.jobs >= prev_jobs {
                        jobs_per_s = Some(((stats.jobs - prev_jobs) as f64 / dt).round() as u64);
                    }
                }
            }
            next_agx.insert(
                card.clone(),
                json!({"jobs": stats.jobs, "busy_ns": stats.busy_ns}),
            );
            let used_mb = (mem.user_resident.saturating_add(mem.kernel_resident)) / MIB;
            let total_mb = mem.limit / MIB;
            gpus.push(GpuInfo {
                id: gpu_id,
                index: idx,
                name,
                vendor: "apple".to_string(),
                driver,
                unified: true,
                util_pct: round1(stats.util_max),
                mem_util_pct: if total_mb > 0 {
                    Some(round1((used_mb as f64 / total_mb as f64) * 100.0))
                } else {
                    None
                },
                mem_used_mb: used_mb,
                mem_total_mb: total_mb,
                temp_c: stats.temp_c,
                power_w: stats.power_mw.map(|mw| round1(mw as f64 / 1000.0)),
                power_limit_w: None,
                clock_mhz: stats.clock_mhz,
                clock_max_mhz: stats.clock_mhz.map(|c| c.max(1398)),
                fan_pct: None,
                pstate: stats.pstate.map(|p| format!("P{p}")),
                jobs_per_s,
                engines: Vec::new(),
            });
        } else {
            let vendor_hex = read_trim(&dev_path.join("vendor").to_string_lossy()).unwrap_or_default();
            let (vendor, default_name) = match vendor_hex.as_str() {
                "0x1002" => ("amd", "AMD Radeon GPU"),
                "0x8086" => ("intel", "Intel Graphics"),
                "0x10de" => ("nvidia", "NVIDIA GPU"),
                _ => ("drm", "DRM GPU"),
            };
            let name = read_trim(&dev_path.join("product_name").to_string_lossy())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{default_name} ({driver})"));
            let util_pct = read_trim(&dev_path.join("gpu_busy_percent").to_string_lossy())
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
                .clamp(0.0, 100.0);
            let vram_used = read_trim(&dev_path.join("mem_info_vram_used").to_string_lossy())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let vram_total = read_trim(&dev_path.join("mem_info_vram_total").to_string_lossy())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let (clock_mhz, clock_max_mhz) = read_trim(&dev_path.join("pp_dpm_sclk").to_string_lossy())
                .map(|s| parse_pp_dpm_sclk(&s))
                .unwrap_or_else(|| {
                    let cur = read_trim(&Path::new("/sys/class/drm").join(&card).join("gt_cur_freq_mhz").to_string_lossy())
                        .or_else(|| read_trim(&dev_path.join("tile0/gt0/freq0/cur_freq").to_string_lossy()))
                        .and_then(|s| s.parse::<u64>().ok());
                    let max = read_trim(&Path::new("/sys/class/drm").join(&card).join("gt_max_freq_mhz").to_string_lossy())
                        .or_else(|| read_trim(&dev_path.join("tile0/gt0/freq0/max_freq").to_string_lossy()))
                        .and_then(|s| s.parse::<u64>().ok());
                    (cur, max)
                });
            let (temp_c, power_w, power_limit_w, fan_pct) = read_hwmon_metrics(&dev_path);
            let unified = vram_total == 0 || (vendor == "intel" && vram_total < 512 * MIB);
            gpus.push(GpuInfo {
                id: gpu_id,
                index: idx,
                name,
                vendor: vendor.to_string(),
                driver,
                unified,
                util_pct: round1(util_pct),
                mem_util_pct: if vram_total > 0 {
                    Some(round1((vram_used as f64 / vram_total as f64) * 100.0))
                } else {
                    None
                },
                mem_used_mb: vram_used / MIB,
                mem_total_mb: vram_total / MIB,
                temp_c,
                power_w,
                power_limit_w,
                clock_mhz,
                clock_max_mhz,
                fan_pct,
                pstate: None,
                jobs_per_s: None,
                engines: Vec::new(),
            });
        }
    }

    if gpus.is_empty() {
        return (Vec::new(), Vec::new());
    }

    // Per-process DRM fdinfo scan (resident memory + live engine % deltas).
    let prev_procs = prev.get("procs").and_then(Value::as_object);
    let mut by_gpu_pid: BTreeMap<(usize, u64), (u64, BTreeMap<String, f64>)> = BTreeMap::new();
    let mut gpu_eng_totals: BTreeMap<(usize, String), f64> = BTreeMap::new();

    for (pid, fd) in scan_drm_procs() {
        let Some(&g_idx) = driver_to_gpu.get(&fd.driver) else {
            continue;
        };
        let key = format!("{pid}:{}:{}", fd.driver, fd.client_id);
        let mut eng_ns_obj = Map::new();
        let entry = by_gpu_pid.entry((g_idx, pid)).or_insert_with(|| (0, BTreeMap::new()));
        entry.0 = entry.0.saturating_add(fd.resident_bytes);

        for (eng_name, &ns) in &fd.engines_ns {
            eng_ns_obj.insert(eng_name.clone(), Value::from(ns));
            if let Some(dt) = dt_s {
                if let Some(prev_ns) = prev_procs
                    .and_then(|m| m.get(&key))
                    .and_then(|o| o.get(eng_name))
                    .and_then(Value::as_u64)
                {
                    if ns >= prev_ns {
                        let pct = ((ns - prev_ns) as f64 / (dt * 1e7)).clamp(0.0, 100.0);
                        if pct >= 0.05 {
                            *entry.1.entry(eng_name.clone()).or_insert(0.0) += pct;
                            *gpu_eng_totals.entry((g_idx, eng_name.clone())).or_insert(0.0) += pct;
                        }
                    }
                }
            }
        }
        if !eng_ns_obj.is_empty() {
            next_procs.insert(key, Value::Object(eng_ns_obj));
        }
    }

    // Populate per-GPU engine bars and fallback util_pct when sysfs has none.
    for (g_idx, g) in gpus.iter_mut().enumerate() {
        let mut engs: Vec<EngineStat> = gpu_eng_totals
            .iter()
            .filter(|((idx, _), _)| *idx == g_idx)
            .map(|((_, name), pct)| EngineStat {
                name: name.clone(),
                pct: round1(pct.clamp(0.0, 100.0)),
            })
            .collect();
        engs.sort_by(|a, b| b.pct.partial_cmp(&a.pct).unwrap_or(std::cmp::Ordering::Equal));
        let max_eng = engs.first().map(|e| e.pct).unwrap_or(0.0);
        if max_eng > g.util_pct && (g.util_pct < 1.0 || g.vendor == "intel") {
            g.util_pct = round1(max_eng);
        }
        g.engines = engs;
    }

    let mut procs = Vec::new();
    for ((g_idx, pid), (res_bytes, eng_map)) in by_gpu_pid {
        let mem_mb = res_bytes / MIB;
        let max_pct = eng_map.values().copied().fold(0.0f64, f64::max).clamp(0.0, 100.0);
        if mem_mb == 0 && max_pct < 0.1 {
            continue;
        }
        let has_comp = eng_map.get("Compute").copied().unwrap_or(0.0) >= 0.1;
        let has_gfx = eng_map
            .iter()
            .any(|(k, v)| k != "Compute" && *v >= 0.1);
        let kind = match (has_comp, has_gfx) {
            (true, true) => "C+G",
            (true, false) => "C",
            _ => "G",
        }
        .to_string();
        let (name, detail) = proc_detail(pid, "");
        let engines: BTreeMap<String, f64> = eng_map
            .into_iter()
            .map(|(k, v)| (k, round1(v.clamp(0.0, 100.0))))
            .collect();
        procs.push(GpuProc {
            gpu_id: gpus[g_idx].id.clone(),
            pid,
            name,
            detail,
            kind,
            gpu_pct: round1(max_pct),
            mem_mb,
            enc_pct: None,
            dec_pct: engines.get("Video").copied(),
            engines,
        });
    }

    (gpus, procs)
}

pub fn cmd_gpus() {
    let now = now_ms();
    let prev = read_prev_sample();
    let prev_ts = prev.get("ts_ms").and_then(Value::as_u64);
    let dt_s = prev_ts
        .and_then(|t| now.checked_sub(t))
        .map(|ms| ms as f64 / 1000.0)
        .filter(|dt| (0.2..=30.0).contains(dt));

    let (mut gpus, mut procs) = collect_nvidia();
    let has_nvidia = !gpus.is_empty();
    let mut next_agx = Map::new();
    let mut next_procs = Map::new();
    let (drm_gpus, drm_procs) = collect_drm(has_nvidia, &prev, dt_s, &mut next_agx, &mut next_procs);
    let base_idx = gpus.len();
    for (i, mut g) in drm_gpus.into_iter().enumerate() {
        g.index = base_idx + i;
        gpus.push(g);
    }
    procs.extend(drm_procs);

    if !next_agx.is_empty() || !next_procs.is_empty() {
        write_sample(&json!({
            "ts_ms": now,
            "agx": Value::Object(next_agx),
            "procs": Value::Object(next_procs),
        }));
    }

    procs.sort_by(|a, b| {
        b.gpu_pct
            .partial_cmp(&a.gpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.mem_mb.cmp(&a.mem_mb))
            .then_with(|| a.pid.cmp(&b.pid))
    });

    let gpus_json: Vec<Value> = gpus
        .into_iter()
        .map(|g| {
            let engs: Vec<Value> = g
                .engines
                .into_iter()
                .map(|e| json!({"name": e.name, "pct": e.pct}))
                .collect();
            json!({
                "id": g.id,
                "index": g.index as u64,
                "name": g.name,
                "vendor": g.vendor,
                "driver": g.driver,
                "unified": g.unified,
                "util_pct": g.util_pct,
                "mem_util_pct": g.mem_util_pct.map(Value::from).unwrap_or(Value::Null),
                "mem_used_mb": g.mem_used_mb,
                "mem_total_mb": g.mem_total_mb,
                "temp_c": g.temp_c.map(Value::from).unwrap_or(Value::Null),
                "power_w": g.power_w.map(Value::from).unwrap_or(Value::Null),
                "power_limit_w": g.power_limit_w.map(Value::from).unwrap_or(Value::Null),
                "clock_mhz": g.clock_mhz.map(Value::from).unwrap_or(Value::Null),
                "clock_max_mhz": g.clock_max_mhz.map(Value::from).unwrap_or(Value::Null),
                "fan_pct": g.fan_pct.map(Value::from).unwrap_or(Value::Null),
                "pstate": g.pstate.map(Value::from).unwrap_or(Value::Null),
                "jobs_per_s": g.jobs_per_s.map(Value::from).unwrap_or(Value::Null),
                "engines": engs,
            })
        })
        .collect();

    let procs_json: Vec<Value> = procs
        .into_iter()
        .take(128)
        .map(|p| {
            let em: Map = p
                .engines
                .into_iter()
                .map(|(k, v)| (k, Value::from(v)))
                .collect();
            json!({
                "gpu_id": p.gpu_id,
                "pid": p.pid,
                "name": p.name,
                "detail": p.detail,
                "kind": p.kind,
                "gpu_pct": p.gpu_pct,
                "mem_mb": p.mem_mb,
                "enc_pct": p.enc_pct.map(Value::from).unwrap_or(Value::Null),
                "dec_pct": p.dec_pct.map(Value::from).unwrap_or(Value::Null),
                "engines": Value::Object(em),
            })
        })
        .collect();

    println!(
        "{}",
        json!({
            "gpus": gpus_json,
            "procs": procs_json,
        })
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_apple_agx_stats_and_memory() {
        let s1 = "busy_ns 4771720778894\njobs 38215202\npstate 7\npower_mw 944\nutil1 75\nutil2 75\nutil3 0\nutil4 75\ntemperature_raw 5858\ntemperature_scale 2\nrequested_frequency_hz 1338000000\n";
        let a = parse_agx_stats(s1);
        assert_eq!(a.jobs, 38215202);
        assert_eq!(a.pstate, Some(7));
        assert_eq!(a.power_mw, Some(944));
        assert_eq!(a.util_max, 75.0);
        assert_eq!(a.clock_mhz, Some(1338));
        assert_eq!(a.temp_c, Some(45.8));

        // Dynamic temperature_scale=1 produces consistent Celsius reading.
        let s2 = "temperature_raw 2824\ntemperature_scale 1\n";
        assert_eq!(parse_agx_stats(s2).temp_c, Some(44.1));

        let mem = parse_agx_mem("user_committed 2942786456\nuser_resident 2942783416\nkernel_resident 13402112\nlimit 10803564544\n");
        assert_eq!((mem.user_resident + mem.kernel_resident) / MIB, 2819);
        assert_eq!(mem.limit / MIB, 10303);
        assert_eq!(apple_gpu_name("apple,agx-t6020\0apple,agx-g14x"), "Apple M2 Pro GPU");
    }

    #[test]
    fn parses_aurora_fdinfo_unitless_bytes_and_engines() {
        let fd = "pos:\t0\nflags:\t02400002\ndrm-driver:\taurora\ndrm-client-id:\t17\ndrm-engine-vertex:\t724526118842 ns\ndrm-engine-fragment:\t6742127190332 ns\ndrm-engine-compute:\t932085489 ns\ndrm-resident-system:\t871271944\n";
        let parsed = parse_drm_fdinfo_full(fd).expect("parsed");
        assert_eq!(parsed.driver, "aurora");
        assert_eq!(parsed.client_id, "17");
        assert_eq!(parsed.resident_bytes, 871271944);
        assert_eq!(parsed.engines_ns.get("Fragment"), Some(&6742127190332));
        assert_eq!(parsed.engines_ns.get("Vertex"), Some(&724526118842));
        assert_eq!(parsed.engines_ns.get("Compute"), Some(&932085489));
    }

    #[test]
    fn parses_nvidia_csv_and_pmon() {
        let csv = "0, GPU-aaa, NVIDIA GeForce RTX 3070 Ti, 36, 12, 6792, 8192, 58.72, 87.50, 290.00, 1770, 2100, 59, P2\n1, GPU-bbb, NVIDIA GeForce RTX 3080 Ti, 15, 4, 4057, 12288, 59.19, 52.48, 400.00, 210, 2100, 61, P2\n";
        let gpus = parse_nvidia_gpus_csv(csv);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].id, "nvidia:0");
        assert_eq!(gpus[0].mem_used_mb, 6792);
        assert_eq!(gpus[0].power_w, Some(87.5));
        assert_eq!(gpus[1].mem_total_mb, 12288);
        assert_eq!(gpus[1].pstate.as_deref(), Some("P2"));

        let pmon = "# gpu pid type sm mem enc dec jpg ofa fb ccpm command\n    0 1846783 C 34 11 - - - - 4430 0 python\n    1 1723 G 2 0 - - - - 210 0 Hyprland\n";
        let procs = parse_nvidia_pmon(pmon);
        assert_eq!(procs.len(), 2);
        assert_eq!(procs[0].gpu_id, "nvidia:0");
        assert_eq!(procs[0].kind, "C");
        assert_eq!(procs[0].gpu_pct, 34.0);
        assert_eq!(procs[0].mem_mb, 4430);
        assert_eq!(procs[1].gpu_id, "nvidia:1");
        assert_eq!(procs[1].mem_mb, 210);
    }

    #[test]
    fn parses_amd_pp_dpm_sclk() {
        let sclk = "0: 500Mhz \n1: 1800Mhz *\n2: 2450Mhz \n";
        assert_eq!(parse_pp_dpm_sclk(sclk), (Some(1800), Some(2450)));
    }
}
