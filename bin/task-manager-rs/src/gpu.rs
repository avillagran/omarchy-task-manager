//! Rootless multi-GPU telemetry: NVIDIA (direct NVML via `dlopen("libnvidia-ml.so.1")`
//! with `nvidia-smi` fallback and PCI D3cold guard), Apple Silicon (`aurora`/`asahi`
//! `agx_stats` + `gpu_memory`), AMD (`amdgpu`), Intel (`i915`/`xe`), and generic DRM/GEM
//! per-process engine & memory accounting (`/proc/<pid>/fdinfo/*`).

use crate::json::{self, Map, Value};
use crate::{cap_str, read_trim, runtime};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SAMPLE_FILE: &str = "gpu_sample.json";
const MIB: u64 = 1024 * 1024;
const MAX_CMD_OUT: usize = 256 * 1024;
const CAP_FDINFO: u64 = 16 * 1024;
const GLOBAL_DRM_TTL: Duration = Duration::from_millis(1500);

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
    pub power_state: Option<String>,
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
    user_committed: u64,
    user_resident: u64,
    user_unreclaimable: u64,
    kernel_resident: u64,
    limit: u64,
    unreclaimable_limit: u64,
}

impl AgxMem {
    /// Effective upper cap for Apple Silicon `aurora` GPU memory telemetry.
    /// Newer `aurora` kernels set `limit 0` and expose separate `held_limit`
    /// (eviction threshold, NOT a hard cap) and `unreclaimable_limit`. Only
    /// fall back to `unreclaimable_limit` when virtually all committed GPU
    /// memory (`>= 99%`) is unreclaimable (e.g. G13/G14 without idle reclaim).
    fn effective_limit(&self) -> u64 {
        if self.limit > 0 {
            self.limit
        } else if self.user_committed > 0
            && self.unreclaimable_limit > 0
            && (self.user_unreclaimable as u128) * 100 >= (self.user_committed as u128) * 99
        {
            self.unreclaimable_limit
        } else {
            0
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct FdinfoDrm {
    pub driver: String,
    pub pdev: String,
    pub client_id: String,
    pub resident_bytes: u64,
    pub engines_ns: BTreeMap<String, u64>,
}

/// True when a PCI/DRM device is runtime-suspended (D3cold/RTD3). Reading
/// `power/runtime_status` never wakes the device. `unsupported` or missing
/// is treated as active.
pub fn pci_is_suspended(dev_path: &Path) -> bool {
    matches!(
        read_trim(&dev_path.join("power/runtime_status").to_string_lossy()).as_deref(),
        Some("suspended" | "suspending")
    )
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
            "user_committed" => m.user_committed = n,
            "user_resident" => m.user_resident = n,
            "user_unreclaimable" => m.user_unreclaimable = n,
            "kernel_resident" => m.kernel_resident = n,
            "limit" => m.limit = n,
            "unreclaimable_limit" => m.unreclaimable_limit = n,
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
        } else if let Some(v) = line.strip_prefix("drm-pdev:") {
            out.pdev = v.trim().to_ascii_lowercase();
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
            if rest_key.starts_with("capacity-") {
                continue;
            }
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
    fn libc_fcntl(fd: i32, cmd: i32, ...) -> i32;
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn geteuid() -> u32;
    fn prctl(option: c_int, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> c_int;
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
            power_state: Some("active".to_string()),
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

// ── Direct NVML (libnvidia-ml.so.1) zero-fork FFI ────────────────────────────

const RTLD_NOW: c_int = 0x2;
const RTLD_LOCAL: c_int = 0x0;
const NVML_SUCCESS: c_int = 0;
const NVML_ERROR_UNINITIALIZED: c_int = 1;
const NVML_ERROR_NOT_SUPPORTED: c_int = 3;
const NVML_ERROR_NOT_FOUND: c_int = 6;
const NVML_ERROR_INSUFFICIENT_SIZE: c_int = 7;
const NVML_ERROR_GPU_IS_LOST: c_int = 15;
const NVML_ERROR_LIB_RM_VERSION_MISMATCH: c_int = 18;
const NVML_TEMPERATURE_GPU: c_uint = 0;
const NVML_CLOCK_GRAPHICS: c_uint = 0;
const NVML_MEMORY_V2_VERSION: u32 = (std::mem::size_of::<NvmlMemoryV2>() as u32) | (2 << 24);

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlMemoryV1 {
    total: u64,
    free: u64,
    used: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlMemoryV2 {
    version: u32,
    total: u64,
    reserved: u64,
    free: u64,
    used: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlProcessInfoV3 {
    pid: u32,
    used_gpu_memory: u64,
    gpu_instance_id: u32,
    compute_instance_id: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct NvmlProcessUtilizationSample {
    pid: u32,
    timestamp: u64,
    sm_util: u32,
    mem_util: u32,
    enc_util: u32,
    dec_util: u32,
}

struct NvmlApi {
    init_v2: unsafe extern "C" fn() -> c_int,
    shutdown: unsafe extern "C" fn() -> c_int,
    device_get_count_v2: unsafe extern "C" fn(*mut c_uint) -> c_int,
    device_get_handle_by_index_v2: unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_int,
    device_get_name: unsafe extern "C" fn(*mut c_void, *mut c_char, c_uint) -> c_int,
    device_get_utilization_rates: unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> c_int,
    device_get_memory_info_v2: Option<unsafe extern "C" fn(*mut c_void, *mut NvmlMemoryV2) -> c_int>,
    device_get_memory_info_v1: Option<unsafe extern "C" fn(*mut c_void, *mut NvmlMemoryV1) -> c_int>,
    device_get_temperature: unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int,
    device_get_power_usage: Option<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int>,
    device_get_power_mgmt_limit: Option<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int>,
    device_get_clock_info: Option<unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int>,
    device_get_max_clock_info: Option<unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int>,
    device_get_fan_speed: Option<unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int>,
    device_get_pstate: Option<unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int>,
    device_get_encoder_util: Option<unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut c_uint) -> c_int>,
    device_get_decoder_util: Option<unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut c_uint) -> c_int>,
    device_get_compute_procs_v3:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut NvmlProcessInfoV3) -> c_int>,
    device_get_graphics_procs_v3:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut NvmlProcessInfoV3) -> c_int>,
    device_get_process_util: Option<
        unsafe extern "C" fn(*mut c_void, *mut NvmlProcessUtilizationSample, *mut c_uint, u64) -> c_int,
    >,
}

// SAFETY: NVML function pointers loaded from a never-closed process-global library
// handle are thread-safe to share across threads; access to session state is owned
// exclusively by a single `GpuSampler` instance.
unsafe impl Send for NvmlApi {}
unsafe impl Sync for NvmlApi {}

static NVML_API: OnceLock<Option<NvmlApi>> = OnceLock::new();

unsafe fn sym<T: Copy>(h: *mut c_void, name: &[u8]) -> Option<T> {
    debug_assert!(name.ends_with(b"\0"));
    let p = dlsym(h, name.as_ptr() as *const c_char);
    if p.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy::<*mut c_void, T>(&p))
    }
}

fn load_nvml_api() -> Option<&'static NvmlApi> {
    if std::env::var_os("TM_DISABLE_NVML").is_some_and(|v| v == "1") {
        return None;
    }
    NVML_API
        .get_or_init(|| unsafe {
            // Never dlclose: NVML may retain internal worker threads.
            let h = dlopen(b"libnvidia-ml.so.1\0".as_ptr() as *const c_char, RTLD_NOW | RTLD_LOCAL);
            if h.is_null() {
                return None;
            }
            Some(NvmlApi {
                init_v2: sym(h, b"nvmlInit_v2\0")?,
                shutdown: sym(h, b"nvmlShutdown\0")?,
                device_get_count_v2: sym(h, b"nvmlDeviceGetCount_v2\0")?,
                device_get_handle_by_index_v2: sym(h, b"nvmlDeviceGetHandleByIndex_v2\0")?,
                device_get_name: sym(h, b"nvmlDeviceGetName\0")?,
                device_get_utilization_rates: sym(h, b"nvmlDeviceGetUtilizationRates\0")?,
                device_get_memory_info_v2: sym(h, b"nvmlDeviceGetMemoryInfo_v2\0"),
                device_get_memory_info_v1: sym(h, b"nvmlDeviceGetMemoryInfo\0"),
                device_get_temperature: sym(h, b"nvmlDeviceGetTemperature\0")?,
                device_get_power_usage: sym(h, b"nvmlDeviceGetPowerUsage\0"),
                device_get_power_mgmt_limit: sym(h, b"nvmlDeviceGetPowerManagementLimit\0"),
                device_get_clock_info: sym(h, b"nvmlDeviceGetClockInfo\0"),
                device_get_max_clock_info: sym(h, b"nvmlDeviceGetMaxClockInfo\0"),
                device_get_fan_speed: sym(h, b"nvmlDeviceGetFanSpeed\0"),
                device_get_pstate: sym(h, b"nvmlDeviceGetPerformanceState\0"),
                device_get_encoder_util: sym(h, b"nvmlDeviceGetEncoderUtilization\0"),
                device_get_decoder_util: sym(h, b"nvmlDeviceGetDecoderUtilization\0"),
                device_get_compute_procs_v3: sym(h, b"nvmlDeviceGetComputeRunningProcesses_v3\0")
                    .or_else(|| sym(h, b"nvmlDeviceGetComputeRunningProcesses_v2\0")),
                device_get_graphics_procs_v3: sym(h, b"nvmlDeviceGetGraphicsRunningProcesses_v3\0")
                    .or_else(|| sym(h, b"nvmlDeviceGetGraphicsRunningProcesses_v2\0")),
                device_get_process_util: sym(h, b"nvmlDeviceGetProcessUtilization\0"),
            })
        })
        .as_ref()
}

/// Inspect `/sys/bus/pci/drivers/nvidia/*` without touching PCI registers or
/// waking a runtime-suspended hybrid dGPU.
/// Returns `(total_devs, any_active, any_auto_pm)`.
fn nvidia_pci_power_overview() -> (usize, bool, bool) {
    let Ok(rd) = fs::read_dir("/sys/bus/pci/drivers/nvidia") else {
        return (0, false, false);
    };
    let mut total = 0usize;
    let mut any_active = false;
    let mut any_auto = false;
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if !name.contains(':') {
            continue;
        }
        let dev = ent.path();
        if !dev.join("power").is_dir() {
            continue;
        }
        total += 1;
        if !pci_is_suspended(&dev) {
            any_active = true;
        }
        if read_trim(&dev.join("power/control").to_string_lossy()).as_deref() == Some("auto") {
            any_auto = true;
        }
    }
    (total, any_active, any_auto)
}

/// True when an NVIDIA GPU is present and at least one NVIDIA PCI device is
/// active (not runtime-suspended in D3cold). Never wakes a suspended dGPU.
pub fn nvidia_has_active_pci() -> bool {
    if !Path::new("/proc/driver/nvidia/gpus").is_dir() {
        return false;
    }
    if std::env::var_os("TM_DISABLE_NVML").is_some_and(|v| v == "1") {
        return false;
    }
    let (total, any_active, _) = nvidia_pci_power_overview();
    total == 0 || any_active
}

/// True when any NVIDIA PCI device uses runtime PM (`power/control == "auto"`),
/// indicating a hybrid laptop where NVML must be released immediately on `g0`.
pub fn nvidia_is_hybrid() -> bool {
    nvidia_pci_power_overview().2
}

/// Build static `GpuInfo` entries for D3cold-suspended NVIDIA GPUs from
/// `/proc/driver/nvidia/gpus/<bdf>/information` (zero wakeup, < 0.05 ms).
fn nvidia_suspended_gpus() -> Vec<GpuInfo> {
    let Ok(rd) = fs::read_dir("/proc/driver/nvidia/gpus") else {
        return Vec::new();
    };
    let mut bdfs: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    bdfs.sort();
    let mut out = Vec::new();
    for (idx, bdf) in bdfs.into_iter().enumerate() {
        let info = fs::read_to_string(format!("/proc/driver/nvidia/gpus/{bdf}/information"))
            .unwrap_or_default();
        let name = info
            .lines()
            .find_map(|l| l.strip_prefix("Model:").map(|v| v.trim().to_string()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "NVIDIA GPU".to_string());
        out.push(GpuInfo {
            id: format!("nvidia:{idx}"),
            index: idx,
            name,
            vendor: "nvidia".to_string(),
            driver: "nvidia".to_string(),
            unified: false,
            util_pct: 0.0,
            mem_util_pct: None,
            mem_used_mb: 0,
            mem_total_mb: 0,
            temp_c: None,
            power_w: None,
            power_limit_w: None,
            clock_mhz: None,
            clock_max_mhz: None,
            fan_pct: None,
            pstate: Some("D3cold".to_string()),
            jobs_per_s: None,
            power_state: Some("suspended".to_string()),
            engines: Vec::new(),
        });
    }
    out
}

/// Pure helper (unit-tested) to deduplicate NVML compute + graphics running
/// process lists and overlay per-PID utilization samples safely.
fn merge_nvml_procs(
    gpu_idx: usize,
    compute: &[(u32, u64)],
    graphics: &[(u32, u64)],
    util_samples: &[(u32, u64, u32, u32, u32, u32)],
) -> Vec<GpuProc> {
    // pid -> (has_c, has_g, max_mem_bytes)
    let mut by_pid: BTreeMap<u32, (bool, bool, u64)> = BTreeMap::new();
    let clean_mem = |b: u64| if b == u64::MAX { 0 } else { b };
    for &(pid, mem) in compute {
        if pid == 0 {
            continue;
        }
        let e = by_pid.entry(pid).or_insert((false, false, 0));
        e.0 = true;
        e.2 = e.2.max(clean_mem(mem));
    }
    for &(pid, mem) in graphics {
        if pid == 0 {
            continue;
        }
        let e = by_pid.entry(pid).or_insert((false, false, 0));
        e.1 = true;
        e.2 = e.2.max(clean_mem(mem));
    }

    // Pick newest timestamp per PID from ProcessUtilization ring.
    // Values > 100 (e.g. NVML_VALUE_NOT_AVAILABLE = u32::MAX) are treated as None/0.
    let mut latest_util: BTreeMap<u32, (u64, f64, f64, Option<f64>, Option<f64>)> = BTreeMap::new();
    for &(pid, ts, sm, mem, enc, dec) in util_samples {
        if pid == 0 {
            continue;
        }
        let replace = latest_util.get(&pid).is_none_or(|prev| ts >= prev.0);
        if replace {
            let sm_f = if sm <= 100 { sm as f64 } else { 0.0 };
            let mem_f = if mem <= 100 { mem as f64 } else { 0.0 };
            let enc_o = if enc <= 100 { Some(round1(enc as f64)) } else { None };
            let dec_o = if dec <= 100 { Some(round1(dec as f64)) } else { None };
            latest_util.insert(pid, (ts, sm_f, mem_f, enc_o, dec_o));
        }
    }

    let mut out = Vec::with_capacity(by_pid.len());
    for (pid, (has_c, has_g, mem_bytes)) in by_pid {
        let kind = match (has_c, has_g) {
            (true, true) => "C+G",
            (true, false) => "C",
            _ => "G",
        }
        .to_string();
        let (sm, mem_u, enc, dec) = latest_util
            .get(&pid)
            .map(|&(_, s, m, e, d)| (s, m, e, d))
            .unwrap_or((0.0, 0.0, None, None));
        let mut engines = BTreeMap::new();
        if sm > 0.0 {
            engines.insert("SM".to_string(), round1(sm));
        }
        if mem_u > 0.0 {
            engines.insert("Mem".to_string(), round1(mem_u));
        }
        if let Some(e) = enc.filter(|v| *v > 0.0) {
            engines.insert("Enc".to_string(), e);
        }
        if let Some(d) = dec.filter(|v| *v > 0.0) {
            engines.insert("Dec".to_string(), d);
        }
        let gpu_pct = round1(sm.max(enc.unwrap_or(0.0)).max(dec.unwrap_or(0.0)));
        let (name, detail) = proc_detail(pid as u64, "");
        out.push(GpuProc {
            gpu_id: format!("nvidia:{gpu_idx}"),
            pid: pid as u64,
            name,
            detail,
            kind,
            gpu_pct,
            mem_mb: mem_bytes / MIB,
            enc_pct: enc,
            dec_pct: dec,
            engines,
        });
    }
    out
}

#[derive(Default)]
struct NvmlCachedDev {
    name: String,
    max_clock_mhz: Option<u64>,
    power_limit_w: Option<f64>,
    power_limit_at: Option<Instant>,
}

#[derive(Default)]
struct NvmlSession {
    initialized: bool,
    backoff_until: Option<Instant>,
    dev_cache: BTreeMap<usize, NvmlCachedDev>,
    hybrid_idle_ticks: u32,
}

impl NvmlSession {
    fn shutdown(&mut self) {
        if self.initialized {
            if let Some(api) = load_nvml_api() {
                unsafe {
                    let _ = (api.shutdown)();
                }
            }
            self.initialized = false;
            self.dev_cache.clear();
            self.hybrid_idle_ticks = 0;
        }
    }

    fn ensure_init(&mut self, api: &NvmlApi) -> Result<bool, c_int> {
        if self.initialized {
            return Ok(false);
        }
        if self.backoff_until.is_some_and(|t| Instant::now() < t) {
            return Err(NVML_ERROR_LIB_RM_VERSION_MISMATCH);
        }
        let rc = unsafe { (api.init_v2)() };
        if rc == NVML_SUCCESS {
            self.initialized = true;
            self.backoff_until = None;
            Ok(true)
        } else {
            if matches!(rc, NVML_ERROR_LIB_RM_VERSION_MISMATCH | NVML_ERROR_GPU_IS_LOST) {
                self.backoff_until = Some(Instant::now() + Duration::from_secs(30));
            }
            Err(rc)
        }
    }

    fn query_procs(
        f: unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut NvmlProcessInfoV3) -> c_int,
        dev: *mut c_void,
    ) -> Vec<(u32, u64)> {
        // Single-call optimistic buffer (avoids 2nd NVML RPC on typical <=64 procs),
        // retrying once with `count + 16` if a process spawned mid-call.
        let mut buf = vec![NvmlProcessInfoV3::default(); 64];
        let mut count: c_uint = buf.len() as c_uint;
        let mut rc = unsafe { f(dev, &mut count, buf.as_mut_ptr()) };
        if rc == NVML_ERROR_INSUFFICIENT_SIZE && count > 0 {
            let cap = (count as usize).saturating_add(16).min(256);
            buf.resize(cap, NvmlProcessInfoV3::default());
            count = cap as c_uint;
            rc = unsafe { f(dev, &mut count, buf.as_mut_ptr()) };
        }
        if rc != NVML_SUCCESS && rc != NVML_ERROR_INSUFFICIENT_SIZE {
            return Vec::new();
        }
        let n = (count as usize).min(buf.len());
        buf[..n]
            .iter()
            .filter(|p| p.pid != 0)
            .map(|p| (p.pid, p.used_gpu_memory))
            .collect()
    }

    fn query_proc_util(
        f: unsafe extern "C" fn(*mut c_void, *mut NvmlProcessUtilizationSample, *mut c_uint, u64) -> c_int,
        dev: *mut c_void,
        last_seen_us: u64,
    ) -> Result<Vec<(u32, u64, u32, u32, u32, u32)>, c_int> {
        let mut buf = vec![NvmlProcessUtilizationSample::default(); 96];
        let mut count: c_uint = buf.len() as c_uint;
        let mut rc = unsafe { f(dev, buf.as_mut_ptr(), &mut count, last_seen_us) };
        if rc == NVML_ERROR_NOT_FOUND || rc == NVML_ERROR_NOT_SUPPORTED {
            return Ok(Vec::new());
        }
        if rc == NVML_ERROR_INSUFFICIENT_SIZE && count > 0 {
            let cap = (count as usize).saturating_add(16).min(256);
            buf.resize(cap, NvmlProcessUtilizationSample::default());
            count = cap as c_uint;
            rc = unsafe { f(dev, buf.as_mut_ptr(), &mut count, last_seen_us) };
            if rc == NVML_ERROR_NOT_FOUND || rc == NVML_ERROR_NOT_SUPPORTED {
                return Ok(Vec::new());
            }
        }
        if rc != NVML_SUCCESS && rc != NVML_ERROR_INSUFFICIENT_SIZE {
            return Err(rc);
        }
        let n = (count as usize).min(buf.len());
        Ok(buf[..n]
            .iter()
            .filter(|s| s.pid != 0)
            .map(|s| (s.pid, s.timestamp, s.sm_util, s.mem_util, s.enc_util, s.dec_util))
            .collect())
    }

    /// Collect NVIDIA GPUs + processes directly via NVML.
    /// Returns `Some((gpus, procs))` when NVML handled the query (including
    /// D3cold-suspended GPUs or driver-mismatch backoff), or `None` to allow
    /// the legacy `nvidia-smi` fallback.
    fn collect(&mut self, allow_cold_wait: bool) -> Option<(Vec<GpuInfo>, Vec<GpuProc>)> {
        if !Path::new("/proc/driver/nvidia/gpus").is_dir() {
            return Some((Vec::new(), Vec::new()));
        }
        // D3cold guard: check sysfs runtime_status BEFORE calling nvmlInit_v2.
        let (pci_total, any_active, any_auto) = nvidia_pci_power_overview();
        if pci_total > 0 && !any_active {
            self.shutdown();
            return Some((nvidia_suspended_gpus(), Vec::new()));
        }
        if self.backoff_until.is_some_and(|t| Instant::now() < t) {
            return Some((Vec::new(), Vec::new()));
        }
        let api = load_nvml_api()?;
        let freshly_inited = match self.ensure_init(api) {
            Ok(fresh) => fresh,
            Err(NVML_ERROR_LIB_RM_VERSION_MISMATCH | NVML_ERROR_GPU_IS_LOST) => {
                return Some((Vec::new(), Vec::new()));
            }
            Err(_) => return None,
        };

        let mut count: c_uint = 0;
        let rc = unsafe { (api.device_get_count_v2)(&mut count) };
        if rc != NVML_SUCCESS {
            if matches!(
                rc,
                NVML_ERROR_UNINITIALIZED | NVML_ERROR_GPU_IS_LOST | NVML_ERROR_LIB_RM_VERSION_MISMATCH
            ) {
                self.shutdown();
                if rc == NVML_ERROR_LIB_RM_VERSION_MISMATCH || rc == NVML_ERROR_GPU_IS_LOST {
                    self.backoff_until = Some(Instant::now() + Duration::from_secs(30));
                    return Some((Vec::new(), Vec::new()));
                }
            }
            return None;
        }
        if count == 0 {
            return Some((Vec::new(), Vec::new()));
        }

        let now = Instant::now();
        let now_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(0);
        // 2.5 s lookback window prevents 1 Hz beat-frequency flicker against
        // NVML's ~600-1000 ms internal accounting ring update cadence.
        let last_seen_us = now_us.saturating_sub(2_500_000);

        let mut gpus = Vec::with_capacity(count as usize);
        let mut procs = Vec::new();
        let mut all_idle = true;

        for idx in 0..(count as usize) {
            let mut dev: *mut c_void = std::ptr::null_mut();
            let rc = unsafe { (api.device_get_handle_by_index_v2)(idx as c_uint, &mut dev) };
            if rc != NVML_SUCCESS || dev.is_null() {
                continue;
            }

            let entry = self.dev_cache.entry(idx).or_default();
            if entry.name.is_empty() {
                let mut name_buf = [0 as c_char; 128];
                if unsafe { (api.device_get_name)(dev, name_buf.as_mut_ptr(), name_buf.len() as c_uint) }
                    == NVML_SUCCESS
                {
                    let s = unsafe { CStr::from_ptr(name_buf.as_ptr()) }
                        .to_string_lossy()
                        .trim()
                        .to_string();
                    if !s.is_empty() {
                        entry.name = s;
                    }
                }
                if entry.name.is_empty() {
                    entry.name = format!("NVIDIA GPU {idx}");
                }
            }
            if entry.max_clock_mhz.is_none() {
                if let Some(f) = api.device_get_max_clock_info {
                    let mut mhz: c_uint = 0;
                    if unsafe { f(dev, NVML_CLOCK_GRAPHICS, &mut mhz) } == NVML_SUCCESS && mhz > 0 {
                        entry.max_clock_mhz = Some(mhz as u64);
                    }
                }
            }
            if entry.power_limit_at.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(30)) {
                if let Some(f) = api.device_get_power_mgmt_limit {
                    let mut mw: c_uint = 0;
                    entry.power_limit_w = if unsafe { f(dev, &mut mw) } == NVML_SUCCESS && mw > 0 {
                        Some(round1(mw as f64 / 1000.0))
                    } else {
                        None
                    };
                    entry.power_limit_at = Some(now);
                }
            }
            let dev_name = entry.name.clone();
            let clock_max_mhz = entry.max_clock_mhz;
            let power_limit_w = entry.power_limit_w;

            let mut util = NvmlUtilization::default();
            let (util_pct, mem_util_pct) =
                if unsafe { (api.device_get_utilization_rates)(dev, &mut util) } == NVML_SUCCESS {
                    let g = (util.gpu as f64).clamp(0.0, 100.0);
                    let m = (util.memory as f64).clamp(0.0, 100.0);
                    (round1(g), Some(round1(m)))
                } else {
                    (0.0, None)
                };

            // Prefer nvmlDeviceGetMemoryInfo_v2 (matches nvidia-smi by excluding
            // GSP/RM reserved memory); fall back to v1 on pre-R450 drivers.
            let (mem_used_mb, mem_total_mb) = if let Some(f) = api.device_get_memory_info_v2 {
                let mut m2 = NvmlMemoryV2 {
                    version: NVML_MEMORY_V2_VERSION,
                    ..Default::default()
                };
                if unsafe { f(dev, &mut m2) } == NVML_SUCCESS {
                    (m2.used / MIB, m2.total / MIB)
                } else {
                    (0, 0)
                }
            } else if let Some(f) = api.device_get_memory_info_v1 {
                let mut m1 = NvmlMemoryV1::default();
                if unsafe { f(dev, &mut m1) } == NVML_SUCCESS {
                    (m1.used / MIB, m1.total / MIB)
                } else {
                    (0, 0)
                }
            } else {
                (0, 0)
            };

            let mut temp_u: c_uint = 0;
            let temp_c = if unsafe { (api.device_get_temperature)(dev, NVML_TEMPERATURE_GPU, &mut temp_u) }
                == NVML_SUCCESS
            {
                Some(round1(temp_u as f64))
            } else {
                None
            };

            let power_w = api.device_get_power_usage.and_then(|f| {
                let mut mw: c_uint = 0;
                (unsafe { f(dev, &mut mw) } == NVML_SUCCESS).then(|| round1(mw as f64 / 1000.0))
            });

            let clock_mhz = api.device_get_clock_info.and_then(|f| {
                let mut mhz: c_uint = 0;
                (unsafe { f(dev, NVML_CLOCK_GRAPHICS, &mut mhz) } == NVML_SUCCESS).then_some(mhz as u64)
            });

            let fan_pct = api.device_get_fan_speed.and_then(|f| {
                let mut pct: c_uint = 0;
                (unsafe { f(dev, &mut pct) } == NVML_SUCCESS).then_some((pct as u64).min(100))
            });

            let pstate = api.device_get_pstate.and_then(|f| {
                let mut ps: c_int = 32;
                if unsafe { f(dev, &mut ps) } == NVML_SUCCESS && (0..=15).contains(&ps) {
                    Some(format!("P{ps}"))
                } else {
                    None
                }
            });

            let dev_enc = api.device_get_encoder_util.and_then(|f| {
                let (mut u, mut period): (c_uint, c_uint) = (0, 0);
                (unsafe { f(dev, &mut u, &mut period) } == NVML_SUCCESS && u <= 100)
                    .then(|| round1(u as f64))
            });
            let dev_dec = api.device_get_decoder_util.and_then(|f| {
                let (mut u, mut period): (c_uint, c_uint) = (0, 0);
                (unsafe { f(dev, &mut u, &mut period) } == NVML_SUCCESS && u <= 100)
                    .then(|| round1(u as f64))
            });

            let comp_procs = api
                .device_get_compute_procs_v3
                .map(|f| Self::query_procs(f, dev))
                .unwrap_or_default();
            let gfx_procs = api
                .device_get_graphics_procs_v3
                .map(|f| Self::query_procs(f, dev))
                .unwrap_or_default();

            let has_procs = !comp_procs.is_empty() || !gfx_procs.is_empty();
            let gpu_busy = util_pct > 0.0
                || dev_enc.unwrap_or(0.0) > 0.0
                || dev_dec.unwrap_or(0.0) > 0.0;
            if has_procs || gpu_busy {
                all_idle = false;
            }

            // Skip ProcessUtilization (~1.8 ms/GPU) when GPU has no active load.
            let mut util_samples = Vec::new();
            if has_procs && gpu_busy {
                if let Some(f) = api.device_get_process_util {
                    if let Ok(mut s) = Self::query_proc_util(f, dev, last_seen_us) {
                        if s.is_empty() && freshly_inited && allow_cold_wait {
                            std::thread::sleep(Duration::from_millis(105));
                            if let Ok(s2) = Self::query_proc_util(f, dev, last_seen_us) {
                                s = s2;
                            }
                        }
                        util_samples = s;
                    }
                }
            }

            let dev_procs = merge_nvml_procs(idx, &comp_procs, &gfx_procs, &util_samples);

            let mut engines = vec![EngineStat {
                name: "SM".to_string(),
                pct: util_pct,
            }];
            if let Some(mu) = mem_util_pct {
                engines.push(EngineStat {
                    name: "Mem".to_string(),
                    pct: mu,
                });
            }
            let max_proc_enc = dev_procs
                .iter()
                .filter_map(|p| p.enc_pct)
                .fold(0.0f64, f64::max);
            let max_proc_dec = dev_procs
                .iter()
                .filter_map(|p| p.dec_pct)
                .fold(0.0f64, f64::max);
            let enc_bar = dev_enc.unwrap_or(0.0).max(max_proc_enc);
            let dec_bar = dev_dec.unwrap_or(0.0).max(max_proc_dec);
            if enc_bar > 0.0 {
                engines.push(EngineStat {
                    name: "Enc".to_string(),
                    pct: round1(enc_bar),
                });
            }
            if dec_bar > 0.0 {
                engines.push(EngineStat {
                    name: "Dec".to_string(),
                    pct: round1(dec_bar),
                });
            }

            procs.extend(dev_procs);
            gpus.push(GpuInfo {
                id: format!("nvidia:{idx}"),
                index: idx,
                name: dev_name,
                vendor: "nvidia".to_string(),
                driver: "nvidia".to_string(),
                unified: false,
                util_pct,
                mem_util_pct,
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
                power_state: Some("active".to_string()),
                engines,
            });
        }

        // On hybrid laptops (`power/control == "auto"`), release NVML after 5
        // consecutive completely-idle ticks so RTD3/D3cold can re-engage.
        if any_auto {
            if all_idle {
                self.hybrid_idle_ticks = self.hybrid_idle_ticks.saturating_add(1);
                if self.hybrid_idle_ticks >= 5 {
                    self.shutdown();
                }
            } else {
                self.hybrid_idle_ticks = 0;
            }
        }

        Some((gpus, procs))
    }
}

fn collect_nvidia_smi_fallback() -> (Vec<GpuInfo>, Vec<GpuProc>) {
    if !Path::new("/proc/driver/nvidia/gpus").is_dir() {
        return (Vec::new(), Vec::new());
    }
    let (pci_total, any_active, _) = nvidia_pci_power_overview();
    if pci_total > 0 && !any_active {
        return (nvidia_suspended_gpus(), Vec::new());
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

/// Parse `(ppid, starttime)` from raw `/proc/{pid}/stat` bytes (lossy UTF-8 so
/// 15-byte kernel `comm` truncation of multibyte characters never fails).
pub fn parse_proc_stat_ppid_start(bytes: &[u8]) -> Option<(u64, u64)> {
    let s = String::from_utf8_lossy(bytes);
    let after = s.rsplit_once(')')?.1;
    let mut it = after.split_whitespace();
    let _state = it.next()?;
    let ppid = it.next()?.parse::<u64>().ok()?;
    // After `ppid` (index 1 in `after`), `starttime` is index 19 -> skip 17 fields.
    let start = it.nth(17)?.parse::<u64>().ok()?;
    Some((ppid, start))
}

/// Read `/proc/{pid}/stat` fields 4 (`ppid`) and 22 (`starttime`) in one pass.
fn pid_ppid_starttime(pid: u64) -> Option<(u64, u64)> {
    let bytes = fs::read(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_ppid_start(&bytes)
}

/// Read `/proc/{pid}/stat` field 22 (`starttime`) for PID-reuse safety.
fn pid_starttime(pid: u64) -> Option<u64> {
    pid_ppid_starttime(pid).map(|(_, st)| st)
}

/// Populate `(ppid, starttime)` for every PID in `pids` AND all of their living
/// ancestors so `resolve_drm_client_owner` can climb past intermediate processes
/// that do not themselves hold the DRM FD.
fn collect_proc_ancestry_meta(pids: &[u64]) -> BTreeMap<u64, (u64, u64)> {
    let mut meta: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    for &start_pid in pids {
        let mut cur = start_pid;
        for _ in 0..64 {
            if cur <= 1 || meta.contains_key(&cur) {
                break;
            }
            let Some((ppid, st)) = pid_ppid_starttime(cur) else {
                break;
            };
            meta.insert(cur, (ppid, st));
            if ppid == cur {
                break;
            }
            cur = ppid;
        }
    }
    meta
}

/// Pick the single owning PID for a shared DRM client (`(driver, pdev, client_id)`).
/// Climbs each holder's `ppid` chain past non-holder ancestors so any descendant
/// that inherited a non-`O_CLOEXEC` DRM FD yields to its topmost holder ancestor;
/// among root holders, breaks ties by earliest `/proc/<pid>/stat` `starttime`,
/// then lowest PID (safe against PID wraparound).
pub fn resolve_drm_client_owner(holders: &[u64], meta: &BTreeMap<u64, (u64, u64)>) -> u64 {
    let holder_set: BTreeSet<u64> = holders.iter().copied().collect();
    let mut roots: Vec<u64> = Vec::new();
    for &h in &holder_set {
        let mut has_holder_ancestor = false;
        let mut cur = h;
        let mut visited: BTreeSet<u64> = BTreeSet::new();
        for _ in 0..64 {
            visited.insert(cur);
            let Some(&(ppid, _)) = meta.get(&cur) else {
                break;
            };
            if ppid <= 1 || ppid == cur || visited.contains(&ppid) {
                break;
            }
            if holder_set.contains(&ppid) {
                has_holder_ancestor = true;
                break;
            }
            cur = ppid;
        }
        if !has_holder_ancestor {
            roots.push(h);
        }
    }
    if roots.is_empty() {
        roots = holder_set.into_iter().collect();
    }
    roots
        .into_iter()
        .min_by_key(|&p| (meta.get(&p).map(|&(_, st)| st).unwrap_or(u64::MAX), p))
        .unwrap_or(0)
}

/// Globally deduplicate `(driver, pdev, client_id)` across all processes for
/// both resident memory and engine nanoseconds (taking max across holders and
/// attributing the client to its single process-tree owner).
pub fn dedup_drm_clients(
    entries: &[(u64, FdinfoDrm)],
    meta: &BTreeMap<u64, (u64, u64)>,
) -> Vec<(u64, FdinfoDrm)> {
    struct Acc {
        holders: Vec<u64>,
        info: FdinfoDrm,
    }
    let mut by_client: BTreeMap<(String, String, String), Acc> = BTreeMap::new();
    for (pid, fd) in entries {
        let key = (fd.driver.clone(), fd.pdev.clone(), fd.client_id.clone());
        match by_client.get_mut(&key) {
            Some(acc) => {
                acc.holders.push(*pid);
                if fd.resident_bytes > acc.info.resident_bytes {
                    acc.info.resident_bytes = fd.resident_bytes;
                }
                for (eng, &ns) in &fd.engines_ns {
                    let e = acc.info.engines_ns.entry(eng.clone()).or_insert(0);
                    if ns > *e {
                        *e = ns;
                    }
                }
            }
            None => {
                by_client.insert(
                    key,
                    Acc {
                        holders: vec![*pid],
                        info: fd.clone(),
                    },
                );
            }
        }
    }
    by_client
        .into_values()
        .map(|acc| {
            let owner = resolve_drm_client_owner(&acc.holders, meta);
            (owner, acc.info)
        })
        .collect()
}

#[derive(Default)]
struct GlobalDrmCache {
    fd_cache: BTreeMap<(u64, u64), Vec<String>>,
    last_result: BTreeMap<u64, u64>,
    last_at: Option<Instant>,
    refresh_count: u64,
}

/// Fast 8-byte kthread check on `/proc/{pid}/statm` without reading the whole file.
fn is_kthread_statm_fast(pid: u64) -> bool {
    use std::io::Read;
    let Ok(mut f) = fs::File::open(format!("/proc/{pid}/statm")) else {
        return false;
    };
    let mut buf = [0u8; 8];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    n >= 2 && buf[0] == b'0' && buf[1] == b' '
}

/// Single-pass global DRM resident memory map (`owning_pid -> KiB`), deduplicated
/// across all processes of the current user by `(driver, pdev, client_id)` so
/// leaked non-`O_CLOEXEC` DRM FDs are never double-billed to child apps.
/// Uses a short 1.5 s result TTL + cached `(pid, starttime) -> fd` list across
/// ticks so open-card streams, `procs`, and emergency freezes avoid redundant
/// full `/proc/*/fd` `readlink` storms.
pub fn global_drm_per_pid_kb() -> BTreeMap<u64, u64> {
    static CACHE: OnceLock<Mutex<GlobalDrmCache>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(GlobalDrmCache::default()));
    let Ok(mut state) = lock.lock() else {
        return BTreeMap::new();
    };
    if let Some(at) = state.last_at {
        if at.elapsed() < GLOBAL_DRM_TTL {
            return state.last_result.clone();
        }
    }
    let full_scan = state.refresh_count % 5 == 0 || state.fd_cache.is_empty();
    state.refresh_count = state.refresh_count.wrapping_add(1);
    let raw = scan_drm_procs_cached(Some(&mut state.fd_cache), full_scan);
    let mut per_pid: BTreeMap<u64, u64> = BTreeMap::new();
    if !raw.is_empty() {
        let pids: Vec<u64> = raw.iter().map(|(p, _)| *p).collect();
        let meta = collect_proc_ancestry_meta(&pids);
        for (owner, fd) in dedup_drm_clients(&raw, &meta) {
            let kb = fd.resident_bytes / 1024;
            if kb > 0 {
                let e = per_pid.entry(owner).or_insert(0);
                *e = e.saturating_add(kb);
            }
        }
    }
    state.last_result = per_pid.clone();
    state.last_at = Some(Instant::now());
    per_pid
}

/// Scan DRM `/proc/<pid>/fdinfo/*` entries, skipping kernel threads and foreign
/// UIDs to avoid `EACCES` storms. When `cache` is provided (stream mode), full
/// `/proc/<pid>/fd` `readlink` discovery runs every 5th tick while intermediate
/// ticks only re-read the cached `/proc/<pid>/fdinfo/<fd>` files directly.
fn scan_drm_procs_cached(
    cache: Option<&mut BTreeMap<(u64, u64), Vec<String>>>,
    full_scan: bool,
) -> Vec<(u64, FdinfoDrm)> {
    let mut out = Vec::new();
    let my_uid = unsafe { geteuid() };

    if !full_scan {
        if let Some(c) = cache {
            let mut dead = Vec::new();
            for (&(pid, start), fds) in c.iter() {
                if pid_starttime(pid) != Some(start) {
                    dead.push((pid, start));
                    continue;
                }
                let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
                for fd_name in fds {
                    let Some(text) = crate::read_capped(&format!("/proc/{pid}/fdinfo/{fd_name}"), CAP_FDINFO) else {
                        continue;
                    };
                    if let Some(info) = parse_drm_fdinfo_full(&text) {
                        if seen.insert((info.driver.clone(), info.pdev.clone(), info.client_id.clone())) {
                            out.push((pid, info));
                        }
                    }
                }
            }
            for k in dead {
                c.remove(&k);
            }
            return out;
        }
    }

    let Ok(proc_rd) = fs::read_dir("/proc") else {
        return out;
    };
    let mut next_cache: BTreeMap<(u64, u64), Vec<String>> = BTreeMap::new();
    for ent in proc_rd.flatten() {
        let fname = ent.file_name();
        let Some(pid) = fname.to_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        // Skip foreign-UID processes (avoids hundreds of EACCES openat failures).
        if let Ok(meta) = ent.metadata() {
            if meta.uid() != my_uid && my_uid != 0 {
                continue;
            }
        }
        // Skip kernel threads (statm starts with "0 ").
        if is_kthread_statm_fast(pid) {
            continue;
        }
        let fd_dir = format!("/proc/{pid}/fd");
        let Ok(fds) = fs::read_dir(&fd_dir) else {
            continue;
        };
        let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
        let mut matched_fds: Vec<String> = Vec::new();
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
            let Some(text) = crate::read_capped(&format!("/proc/{pid}/fdinfo/{fd_name}"), CAP_FDINFO) else {
                continue;
            };
            if let Some(info) = parse_drm_fdinfo_full(&text) {
                matched_fds.push(fd_name);
                if seen.insert((info.driver.clone(), info.pdev.clone(), info.client_id.clone())) {
                    out.push((pid, info));
                }
            }
        }
        if !matched_fds.is_empty() && cache.is_some() {
            if let Some(start) = pid_starttime(pid) {
                next_cache.insert((pid, start), matched_fds);
            }
        }
    }
    if let Some(c) = cache {
        *c = next_cache;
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
    fd_cache: Option<&mut BTreeMap<(u64, u64), Vec<String>>>,
    full_fd_scan: bool,
) -> (Vec<GpuInfo>, Vec<GpuProc>) {
    let mut gpus = Vec::new();
    let mut pdev_to_gpu: BTreeMap<String, usize> = BTreeMap::new();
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
        if let Ok(target) = fs::read_link(&dev_path) {
            if let Some(bdf) = target.file_name().and_then(|s| s.to_str()) {
                pdev_to_gpu.insert(bdf.to_ascii_lowercase(), idx);
            }
        }
        driver_to_gpu.entry(driver.clone()).or_insert(idx);

        // PCI D3cold guard: skip sysfs register / hwmon reads on suspended GPUs
        // so hybrid laptops never wake an idle dGPU.
        if !has_agx && pci_is_suspended(&dev_path) {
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
            gpus.push(GpuInfo {
                id: gpu_id,
                index: idx,
                name,
                vendor: vendor.to_string(),
                driver,
                unified: false,
                util_pct: 0.0,
                mem_util_pct: None,
                mem_used_mb: 0,
                mem_total_mb: 0,
                temp_c: None,
                power_w: None,
                power_limit_w: None,
                clock_mhz: None,
                clock_max_mhz: None,
                fan_pct: None,
                pstate: Some("D3cold".to_string()),
                jobs_per_s: None,
                power_state: Some("suspended".to_string()),
                engines: Vec::new(),
            });
            continue;
        }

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
            let total_mb = mem.effective_limit() / MIB;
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
                power_state: Some("active".to_string()),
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
                power_state: Some("active".to_string()),
                engines: Vec::new(),
            });
        }
    }

    if gpus.is_empty() {
        return (Vec::new(), Vec::new());
    }

    // Per-process DRM fdinfo scan (resident memory + live engine % deltas),
    // globally deduplicated across all PIDs by `(driver, pdev, client_id)`.
    let prev_procs = prev.get("procs").and_then(Value::as_object);
    let mut by_gpu_pid: BTreeMap<(usize, u64), (u64, BTreeMap<String, f64>)> = BTreeMap::new();
    let mut gpu_eng_totals: BTreeMap<(usize, String), f64> = BTreeMap::new();

    let raw_drm = scan_drm_procs_cached(fd_cache, full_fd_scan);
    let raw_pids: Vec<u64> = raw_drm.iter().map(|(p, _)| *p).collect();
    let proc_meta = collect_proc_ancestry_meta(&raw_pids);
    for (pid, fd) in dedup_drm_clients(&raw_drm, &proc_meta) {
        // Match by PCI BDF (`drm-pdev`) first so dual-AMD APU+dGPU systems attribute
        // processes to the right card; fall back to driver name, then single-GPU
        // family match (e.g. sysfs `aurora-g16` vs fdinfo `aurora`/`asahi`, never
        // DisplayLink `evdi`/`udl`, `vgem`/`vkms`, or Optimus `nvidia-drm`).
        let Some(&g_idx) = (!fd.pdev.is_empty())
            .then(|| pdev_to_gpu.get(&fd.pdev))
            .flatten()
            .or_else(|| driver_to_gpu.get(&fd.driver))
            .or_else(|| {
                if gpus.len() == 1 && fd.pdev.is_empty() && !fd.driver.starts_with("nvidia") {
                    let gd = &gpus[0].driver;
                    let same_family = gd.starts_with(&format!("{}-", fd.driver))
                        || fd.driver.starts_with(&format!("{}-", gd))
                        || (gd.starts_with("aurora") && fd.driver == "asahi")
                        || (gd == "asahi" && fd.driver.starts_with("aurora"));
                    same_family.then_some(&0)
                } else {
                    None
                }
            })
        else {
            continue;
        };
        // Key previous engine timestamps by DRM client (not PID) so owner
        // transitions never create a false engine % spike.
        let key = format!("{}:{}:{}", fd.driver, fd.pdev, fd.client_id);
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

/// Stateful, in-memory GPU sampler owned by the dedicated `tm-gpu` worker thread
/// (zero tmpfs writes, zero subprocess forks via NVML, cached DRM fd table).
#[derive(Default)]
pub struct GpuSampler {
    nvml: NvmlSession,
    prev_sample: Option<Value>,
    drm_fd_cache: BTreeMap<(u64, u64), Vec<String>>,
    drm_scan_tick: u64,
}

impl GpuSampler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn shutdown_nvml(&mut self) {
        self.nvml.shutdown();
    }

    pub fn clear_stream_caches(&mut self) {
        self.drm_fd_cache.clear();
        self.drm_scan_tick = 0;
    }

    pub fn sample_json(&mut self, persist_file: bool) -> String {
        self.sample_json_with(persist_file, true)
    }

    /// Sample GPUs without ever loading `libnvidia-ml.so.1` in-process.
    /// Used by the parent `watch` `tm-gpu` thread so helper fallback/backoff
    /// never pins NVML's ~27 MB anonymous mmap inside the long-lived daemon.
    pub fn sample_json_no_nvml(&mut self, persist_file: bool) -> String {
        self.sample_json_with(persist_file, false)
    }

    fn sample_json_with(&mut self, persist_file: bool, allow_nvml: bool) -> String {
        let now = now_ms();
        let prev = if persist_file {
            read_prev_sample()
        } else {
            self.prev_sample.clone().unwrap_or_else(|| json!({}))
        };
        let prev_ts = prev.get("ts_ms").and_then(Value::as_u64);
        let dt_s = prev_ts
            .and_then(|t| now.checked_sub(t))
            .map(|ms| ms as f64 / 1000.0)
            .filter(|dt| (0.2..=30.0).contains(dt));

        let (mut gpus, mut procs) = if allow_nvml {
            self.nvml
                .collect(persist_file)
                .unwrap_or_else(collect_nvidia_smi_fallback)
        } else {
            collect_nvidia_smi_fallback()
        };
        let has_nvidia = !gpus.is_empty();
        let mut next_agx = Map::new();
        let mut next_procs = Map::new();
        // Tick 0 always runs a full scan; thereafter refresh every 5th tick so
        // headless / 0-DRM-client sessions don't re-walk all of `/proc` every second.
        let full_scan = persist_file || self.drm_scan_tick % 5 == 0;
        self.drm_scan_tick = self.drm_scan_tick.wrapping_add(1);
        let (drm_gpus, drm_procs) = collect_drm(
            has_nvidia,
            &prev,
            dt_s,
            &mut next_agx,
            &mut next_procs,
            if persist_file { None } else { Some(&mut self.drm_fd_cache) },
            full_scan,
        );
        let base_idx = gpus.len();
        for (i, mut g) in drm_gpus.into_iter().enumerate() {
            g.index = base_idx + i;
            gpus.push(g);
        }
        procs.extend(drm_procs);

        if !next_agx.is_empty() || !next_procs.is_empty() {
            let snap = json!({
                "ts_ms": now,
                "agx": Value::Object(next_agx),
                "procs": Value::Object(next_procs),
            });
            if persist_file {
                write_sample(&snap);
            } else {
                self.prev_sample = Some(snap);
            }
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
                    "power_state": g.power_state.map(Value::from).unwrap_or(Value::Null),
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

        json!({
            "gpus": gpus_json,
            "procs": procs_json,
        })
        .to_string()
    }
    pub fn nvml_version_mismatch(&self) -> bool {
        self.nvml.backoff_until.is_some()
    }
}

pub fn cmd_gpus() {
    let mut sampler = GpuSampler::new();
    println!("{}", sampler.sample_json(true));
    sampler.shutdown_nvml();
}

/// On-demand isolated GPU stream child (`task-manager gpu-stream`):
/// keeps `libnvidia-ml.so.1`'s ~27 MB anonymous mmap + NVML internal worker thread
/// out of the long-lived `watch` daemon. Spawned ONCE on `g1`/`g2` (0 forks/min
/// steady-state while open) and exited cleanly on stdin EOF (reclaiming 100% of
/// the 27 MB back to the OS and enabling clean reload after NVIDIA driver upgrades).
/// Pull protocol: parent writes `s <seq>\n`, child replies `{"seq":<seq>,"data":...}\n`.
pub fn cmd_gpu_stream() {
    use std::io::{BufRead, Write};
    // Ensure child dies immediately if parent `watch` is SIGKILLed.
    unsafe {
        let _ = prctl(1 /* PR_SET_PDEATHSIG */, 9 /* SIGKILL */, 0, 0, 0);
    }
    let mut sampler = GpuSampler::new();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(l) = line else { break };
        let t = l.trim();
        let Some(seq_s) = t.strip_prefix("s ") else {
            if t == "q" {
                break;
            }
            continue;
        };
        let Ok(seq) = seq_s.trim().parse::<u64>() else { continue };
        let payload = sampler.sample_json(false);
        if sampler.nvml_version_mismatch() {
            sampler.shutdown_nvml();
            std::process::exit(18);
        }
        if writeln!(stdout, "{{\"seq\":{seq},\"data\":{payload}}}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
    sampler.shutdown_nvml();
    std::process::exit(0);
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
        assert_eq!(mem.effective_limit() / MIB, 10303);
        assert_eq!(apple_gpu_name("apple,agx-t6020\0apple,agx-g14x"), "Apple M2 Pro GPU");

        // Modern aurora G14 (`limit 0`, 100% unreclaimable) falls back to unreclaimable_limit.
        let g14 = parse_agx_mem(
            "user_committed 1441939672\nuser_resident 1441937512\nkernel_resident 7618560\nlimit 0\nheld_limit 8061313024\nuser_unreclaimable 1441939672\nunreclaimable_limit 10802159452\n",
        );
        assert_eq!(g14.effective_limit(), 10802159452);

        // Modern aurora G17 (`limit 0`, 43.8% unreclaimable) must NOT use unreclaimable_limit or held_limit.
        let g17 = parse_agx_mem(
            "user_committed 778772480\nuser_resident 778772480\nkernel_resident 471859200\nlimit 0\nheld_limit 24159191040\nuser_unreclaimable 341204992\nunreclaimable_limit 32212254720\n",
        );
        assert_eq!(g17.effective_limit(), 0);
    }

    #[test]
    fn global_drm_dedup_climbs_past_non_holder_and_dedups_engines() {
        // 1. Real M2 Pro Apple Silicon leak shape: Hyprland (3245) owns cid=14 (88.7 MiB);
        // non-holder intermediate (3368) sits between Hyprland and quickshell (3381),
        // which spawns task-manager (6713) and wrapped-PID grandchild (50).
        let mut meta = BTreeMap::new();
        meta.insert(3245, (2323, 2008)); // Hyprland
        meta.insert(3368, (3245, 2095)); // intermediate NOT holding cid=14
        meta.insert(3381, (3368, 2096)); // quickshell
        meta.insert(6713, (3381, 2709)); // task-manager
        meta.insert(50, (3381, 9000));   // wrapped-PID grandchild

        let mut eng_h = BTreeMap::new();
        eng_h.insert("Fragment".to_string(), 1_000_000);
        let mut eng_q = BTreeMap::new();
        eng_q.insert("Fragment".to_string(), 1_000_500);

        let entries = vec![
            (3245, FdinfoDrm { driver: "aurora".into(), pdev: "".into(), client_id: "14".into(), resident_bytes: 92_997_264, engines_ns: eng_h }),
            (3381, FdinfoDrm { driver: "aurora".into(), pdev: "".into(), client_id: "14".into(), resident_bytes: 92_997_264, engines_ns: eng_q }),
            (6713, FdinfoDrm { driver: "aurora".into(), pdev: "".into(), client_id: "14".into(), resident_bytes: 92_997_264, engines_ns: BTreeMap::new() }),
            (50,   FdinfoDrm { driver: "aurora".into(), pdev: "".into(), client_id: "14".into(), resident_bytes: 92_997_264, engines_ns: BTreeMap::new() }),
            (3381, FdinfoDrm { driver: "aurora".into(), pdev: "".into(), client_id: "24".into(), resident_bytes: 463_825_288, engines_ns: BTreeMap::new() }),
        ];

        let deduped = dedup_drm_clients(&entries, &meta);
        assert_eq!(deduped.len(), 2);
        let c14 = deduped.iter().find(|(_, f)| f.client_id == "14").unwrap();
        assert_eq!(c14.0, 3245);
        assert_eq!(c14.1.resident_bytes, 92_997_264);
        assert_eq!(c14.1.engines_ns.get("Fragment"), Some(&1_000_500));
        let c24 = deduped.iter().find(|(_, f)| f.client_id == "24").unwrap();
        assert_eq!(c24.0, 3381);
        assert_eq!(c24.1.resident_bytes, 463_825_288);

        // 2. Same-tick starttime tie with lower child PID: proves ancestor climbing
        // (past non-holder 4001) beats lowest-PID fallback.
        let mut tie_meta = BTreeMap::new();
        tie_meta.insert(5000, (1, 100));    // parent holder (higher PID, same starttime)
        tie_meta.insert(4001, (5000, 100)); // non-holder intermediate
        tie_meta.insert(42, (4001, 100));   // child holder (lower PID, same starttime)
        assert_eq!(resolve_drm_client_owner(&[42, 5000], &tie_meta), 5000);

        // 3. Unrelated root holders (or reparented child with ppid=1 after launcher exit):
        // proves starttime tie-break picks the older process even when its PID is higher.
        let mut rep_meta = BTreeMap::new();
        rep_meta.insert(9000, (2323, 500)); // older live holder (higher PID)
        rep_meta.insert(120, (1, 800));     // reparented younger holder (lower PID)
        assert_eq!(resolve_drm_client_owner(&[120, 9000], &rep_meta), 9000);

        // 4. Dual-GPU same driver (`amdgpu`), same client_id ("14"), different `drm-pdev`:
        // MUST stay two separate clients, never collapsed into one.
        let dual = vec![
            (3245, FdinfoDrm { driver: "amdgpu".into(), pdev: "0000:03:00.0".into(), client_id: "14".into(), resident_bytes: 100 * MIB, engines_ns: BTreeMap::new() }),
            (3245, FdinfoDrm { driver: "amdgpu".into(), pdev: "0000:0c:00.0".into(), client_id: "14".into(), resident_bytes: 200 * MIB, engines_ns: BTreeMap::new() }),
        ];
        let dual_out = dedup_drm_clients(&dual, &meta);
        assert_eq!(dual_out.len(), 2);
        assert_eq!(dual_out.iter().map(|(_, f)| f.resident_bytes).sum::<u64>(), 300 * MIB);

        // 5. `/proc/<pid>/stat` parsing survives spaces, parens, and truncated non-UTF-8 `comm`.
        let mut bad_utf8 = b"1234 (app (x) ".to_vec();
        bad_utf8.extend_from_slice(&[0xC3]); // truncated 2-byte UTF-8 sequence
        bad_utf8.extend_from_slice(b") S 999 1234 1234 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 424242 0\n");
        assert_eq!(parse_proc_stat_ppid_start(&bad_utf8), Some((999, 424242)));
    }

    #[test]
    fn parses_aurora_fdinfo_unitless_bytes_and_engines() {
        let fd = "pos:\t0\nflags:\t02400002\ndrm-driver:\taurora\ndrm-pdev:\t0000:03:00.0\ndrm-client-id:\t17\ndrm-engine-vertex:\t724526118842 ns\ndrm-engine-fragment:\t6742127190332 ns\ndrm-engine-compute:\t932085489 ns\ndrm-resident-system:\t871271944\n";
        let parsed = parse_drm_fdinfo_full(fd).expect("parsed");
        assert_eq!(parsed.driver, "aurora");
        assert_eq!(parsed.pdev, "0000:03:00.0");
        assert_eq!(parsed.client_id, "17");
        assert_eq!(parsed.resident_bytes, 871271944);
        assert_eq!(parsed.engines_ns.get("Fragment"), Some(&6742127190332));
        assert_eq!(parsed.engines_ns.get("Vertex"), Some(&724526118842));
        assert_eq!(parsed.engines_ns.get("Compute"), Some(&932085489));
    }

    #[test]
    fn nvml_abi_layouts_and_proc_merge() {
        assert_eq!(std::mem::size_of::<NvmlUtilization>(), 8);
        assert_eq!(std::mem::size_of::<NvmlMemoryV1>(), 24);
        assert_eq!(std::mem::size_of::<NvmlMemoryV2>(), 40);
        assert_eq!(NVML_MEMORY_V2_VERSION, 0x0200_0028);
        assert_eq!(std::mem::size_of::<NvmlProcessInfoV3>(), 24);
        assert_eq!(std::mem::size_of::<NvmlProcessUtilizationSample>(), 32);

        // PID 42 appears in both compute and graphics lists (C+G): memory must take
        // max (not sum!), u64::MAX must map to 0, and u32::MAX sentinel must NOT clamp to 100%.
        let comp = [(42, 300 * MIB), (99, u64::MAX)];
        let gfx = [(42, 300 * MIB), (77, 120 * MIB)];
        let utils = [
            (42, 100, 10, 5, 19, u32::MAX),
            (42, 200, 14, 7, 22, u32::MAX),
            (99, 150, u32::MAX, u32::MAX, u32::MAX, u32::MAX),
        ];
        let merged = merge_nvml_procs(1, &comp, &gfx, &utils);
        assert_eq!(merged.len(), 3);
        let p42 = merged.iter().find(|p| p.pid == 42).unwrap();
        assert_eq!(p42.gpu_id, "nvidia:1");
        assert_eq!(p42.kind, "C+G");
        assert_eq!(p42.mem_mb, 300);
        assert_eq!(p42.enc_pct, Some(22.0));
        assert_eq!(p42.dec_pct, None);
        assert_eq!(p42.gpu_pct, 22.0);
        let p99 = merged.iter().find(|p| p.pid == 99).unwrap();
        assert_eq!(p99.kind, "C");
        assert_eq!(p99.mem_mb, 0);
        assert_eq!(p99.gpu_pct, 0.0);
        assert_eq!(p99.enc_pct, None);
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
