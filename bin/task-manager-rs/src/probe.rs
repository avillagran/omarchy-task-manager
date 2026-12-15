//! Deterministic Hardware & Kernel Capability Auto-Probe (`task-manager probe`).
//!
//! Strictly 100% rootless, zero sudo, zero synthetic load, zero desktop PID
//! writes, and D3cold-safe (never wakes a suspended dGPU).
//!
//! 1. Reads deterministic hardware/kernel invariants (RAM, zram, CPU P/E
//!    topology, sched_ext, root disk scheduler & rotational flag, btrfs,
//!    active GPU driver class, battery, +cpu / RLIMIT_NICE drop-ins).
//! 2. Runs a `< 25 ms` live binary syscall verification on ONE ephemeral
//!    self-owned thread (uclamp, EEVDF slice, timerslack_ns, ioprio_set,
//!    RLIMIT_NICE >= 20) and restores every value before exiting.
//! 3. Maps `(HardwareSnapshot, LiveCaps)` through a pure, unit-tested policy
//!    table into transparent per-toggle recommendations for `Settings -> Lab`.

use crate::json::{Map, Value};
use crate::{governor, read_capped, read_trim, sys};
use std::fs;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuClass {
    /// Software rendering (`llvmpipe`/`lavapipe`), unknown, or legacy fillrate-bound iGPU (`<= 4 GB` / old Intel).
    LegacyOrSw,
    /// Modern entry-level integrated/UMA GPU (`<= 8 GB` Apple Silicon / modern Intel i915/xe).
    EntryIntegrated,
    /// Capable discrete or Pro/Max/16+ GB unified GPU (NVIDIA RTX, AMD RDNA, M-series >= 16 GB).
    ProOrDiscrete,
}

impl GpuClass {
    pub fn as_str(self) -> &'static str {
        match self {
            GpuClass::LegacyOrSw => "legacy_or_sw",
            GpuClass::EntryIntegrated => "entry_igpu",
            GpuClass::ProOrDiscrete => "pro_or_dgpu",
        }
    }
}

#[derive(Clone, Debug)]
pub struct HardwareSnapshot {
    pub mem_total_mb: u64,
    pub page_size_kb: u64,
    pub logical_cpus: usize,
    pub p_cores: Option<usize>,
    pub ecore_uclamp_pct: Option<u32>,
    pub sched_ext_ops: Option<String>,
    pub root_io_sched: String,
    pub root_rotational: bool,
    pub btrfs_root: bool,
    pub gpu_driver: String,
    pub gpu_class: GpuClass,
    pub zram_mb: u64,
    pub zram_algo: String,
    pub has_swap: bool,
    pub has_battery: bool,
    pub has_cpu_ctrl: bool,
    pub has_rlimit_nice: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveCaps {
    pub uclamp: bool,
    pub eevdf_slice: bool,
    pub timerslack: bool,
    pub ioprio: bool,
    pub nice_20: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Recommendation {
    pub key: &'static str,
    pub value: Value,
    /// `"on"` | `"off"` | `"value"` | `"unsupported"` | `"needs_dropin"`
    pub status: &'static str,
    pub reason_code: &'static str,
    pub reason_arg: String,
}

fn read_mem_total_mb() -> u64 {
    let Some(text) = read_capped("/proc/meminfo", 64 * 1024) else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            if let Some(kib) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                return kib / 1024;
            }
        }
    }
    0
}

fn read_page_size_kb() -> u64 {
    // Parse KernelPageSize from /proc/self/smaps_rollup or fallback to 4 KiB
    // via auxiliary /proc/self/smaps; pure safe Rust without unsafe sysconf.
    if let Some(text) = read_capped("/proc/self/smaps", 64 * 1024) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("KernelPageSize:") {
                if let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                    if kb > 0 {
                        return kb;
                    }
                }
            }
        }
    }
    4
}

fn read_logical_cpus() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

fn read_zram_info() -> (u64, String, bool) {
    let zram_bytes = read_trim("/sys/block/zram0/disksize")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let zram_mb = zram_bytes / (1024 * 1024);
    let mut algo = String::new();
    if let Some(comp) = read_trim("/sys/block/zram0/comp_algorithm") {
        for tok in comp.split_whitespace() {
            if tok.starts_with('[') && tok.ends_with(']') && tok.len() > 2 {
                algo = tok[1..tok.len() - 1].to_string();
                break;
            }
        }
    }
    let has_swap = zram_mb > 0
        || read_capped("/proc/swaps", 32 * 1024)
            .is_some_and(|s| s.lines().skip(1).any(|l| !l.trim().is_empty()));
    (zram_mb, algo, has_swap)
}

fn read_has_battery() -> bool {
    let Ok(rd) = fs::read_dir("/sys/class/power_supply") else {
        return false;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let kind = read_trim(&p.join("type").to_string_lossy()).unwrap_or_default();
        if kind != "Battery" {
            continue;
        }
        let scope = read_trim(&p.join("scope").to_string_lossy()).unwrap_or_default();
        if scope == "Device" {
            continue;
        }
        return true;
    }
    false
}

fn read_rlimit_nice_20() -> bool {
    let Some(text) = read_capped("/proc/self/limits", 16 * 1024) else {
        return false;
    };
    for line in text.lines() {
        if line.starts_with("Max nice priority") {
            if let Some(hard) = line.split_whitespace().last().and_then(|s| s.parse::<u64>().ok()) {
                return hard >= 20;
            }
        }
    }
    false
}

fn read_has_cpu_ctrl() -> bool {
    if governor::user_has_cpu_controller() {
        return true;
    }
    let xdg = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOME").ok().map(|h| format!("{h}/.config")));
    let mut paths = vec![
        "/etc/systemd/user/app-.scope.d/10-omarchy.conf".to_string(),
        "/usr/lib/systemd/user/app-.scope.d/10-omarchy.conf".to_string(),
    ];
    if let Some(c) = xdg {
        paths.push(format!("{c}/systemd/user/app-.scope.d/10-omarchy-tm-cpu.conf"));
        paths.push(format!("{c}/systemd/user/app-.scope.d/10-omarchy-cpu.conf"));
    }
    paths.iter().any(|p| {
        read_capped(p, 4096)
            .is_some_and(|t| t.lines().any(|l| l.trim_start().starts_with("CPUWeight=")))
    })
}

/// D3cold-safe DRM driver discovery: inspects `/sys/class/drm/card*/device/driver`
/// symlink targets without opening device nodes or waking suspended PCI dGPUs.
pub fn classify_gpu(drivers: &[String], mem_total_mb: u64) -> (String, GpuClass) {
    let mut primary = String::new();
    let mut best = GpuClass::LegacyOrSw;
    let rank = |c: GpuClass| match c {
        GpuClass::LegacyOrSw => 0,
        GpuClass::EntryIntegrated => 1,
        GpuClass::ProOrDiscrete => 2,
    };
    for drv in drivers {
        let d = drv.as_str();
        if matches!(d, "apple-drm" | "simpledrm" | "vkms" | "vgem" | "evdi" | "udl") {
            continue;
        }
        let cls = match d {
            "nvidia" | "amdgpu" | "nouveau" => {
                if mem_total_mb <= 4096 {
                    GpuClass::EntryIntegrated
                } else {
                    GpuClass::ProOrDiscrete
                }
            }
            s if s.starts_with("aurora") || s == "asahi" => {
                if mem_total_mb >= 12288 {
                    GpuClass::ProOrDiscrete
                } else {
                    GpuClass::EntryIntegrated
                }
            }
            "xe" => {
                if mem_total_mb >= 16384 {
                    GpuClass::ProOrDiscrete
                } else {
                    GpuClass::EntryIntegrated
                }
            }
            "i915" => {
                if mem_total_mb <= 4096 {
                    GpuClass::LegacyOrSw
                } else {
                    GpuClass::EntryIntegrated
                }
            }
            _ => GpuClass::LegacyOrSw,
        };
        if primary.is_empty() || rank(cls) > rank(best) {
            primary = drv.clone();
            best = cls;
        }
    }
    if primary.is_empty() {
        primary = "software".to_string();
        best = GpuClass::LegacyOrSw;
    }
    (primary, best)
}

fn read_gpu_drivers_d3cold_safe() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/class/drm") else {
        return out;
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("card") && !n.contains('-'))
        .collect();
    names.sort();
    for name in names {
        let dev = Path::new("/sys/class/drm").join(&name).join("device");
        if let Ok(link) = fs::read_link(dev.join("driver")) {
            if let Some(drv) = link.file_name().and_then(|s| s.to_str()) {
                if !drv.is_empty() && !out.iter().any(|x| x == drv) {
                    out.push(drv.to_string());
                }
            }
        }
    }
    out
}

pub fn collect_hardware() -> HardwareSnapshot {
    let mem_total_mb = read_mem_total_mb();
    let page_size_kb = read_page_size_kb();
    let logical_cpus = read_logical_cpus();
    let topo = governor::cpu_topology();
    let (ecore_uclamp_pct, p_cores) = match topo {
        Some((e, p)) => (Some(e), Some(p)),
        None => (None, None),
    };
    let sched_ext_ops = sys::read_sched_ext_ops();
    let (root_dev, root_io_sched) = sys::read_root_block_io();
    let root_rotational = root_dev
        .as_deref()
        .and_then(|dev| read_trim(&format!("/sys/dev/block/{dev}/queue/rotational")))
        .is_some_and(|v| v == "1");
    let btrfs_root = governor::btrfs_root();
    let drivers = read_gpu_drivers_d3cold_safe();
    let (gpu_driver, gpu_class) = classify_gpu(&drivers, mem_total_mb);
    let (zram_mb, zram_algo, has_swap) = read_zram_info();
    let has_battery = read_has_battery();
    let has_cpu_ctrl = read_has_cpu_ctrl();
    let has_rlimit_nice = read_rlimit_nice_20();
    HardwareSnapshot {
        mem_total_mb,
        page_size_kb,
        logical_cpus,
        p_cores,
        ecore_uclamp_pct,
        sched_ext_ops,
        root_io_sched,
        root_rotational,
        btrfs_root,
        gpu_driver,
        gpu_class,
        zram_mb,
        zram_algo,
        has_swap,
        has_battery,
        has_cpu_ctrl,
        has_rlimit_nice,
    }
}

fn current_tid() -> Option<u32> {
    let link = fs::read_link("/proc/thread-self").ok()?;
    link.to_string_lossy().rsplit('/').next()?.parse::<u32>().ok()
}

/// Runs fast (`< 20 ms`), side-effect-free binary syscall verification on ONE
/// ephemeral self-owned thread that restores every attribute before exiting.
pub fn probe_live_caps(has_rlimit_nice: bool) -> LiveCaps {
    std::thread::spawn(move || {
        let Some(tid) = current_tid() else {
            return LiveCaps::default();
        };

        // 1. timerslack_ns write + exact readback + restore (Linux exposes
        //    timerslack_ns at `/proc/<tid>/timerslack_ns`; writing own tid
        //    succeeds rootlessly with `task == current`).
        let slack_path = format!("/proc/{tid}/timerslack_ns");
        let timerslack = if let Some(orig) = read_trim(&slack_path) {
            let ok = fs::write(&slack_path, b"50000000\n").is_ok()
                && read_trim(&slack_path).as_deref() == Some("50000000");
            let _ = fs::write(&slack_path, format!("{orig}\n"));
            ok
        } else {
            false
        };

        // 2. rootless ioprio_set(IDLE) + readback + restore
        let ioprio = if let Some(orig) = sys::ioprio_get(tid) {
            let ok = sys::ioprio_set(tid, sys::IOPRIO_IDLE)
                && sys::ioprio_get(tid) == Some(sys::IOPRIO_IDLE);
            let _ = sys::ioprio_set(tid, orig);
            ok
        } else {
            false
        };

        // 3. sched_setattr uclamp_max + readback + restore
        let uclamp = if let Some(orig) = sys::get_task_uclamp_max(tid) {
            let test_val = if orig == 512 { 768 } else { 512 };
            let ok = sys::set_task_uclamp_max(tid, test_val)
                && sys::get_task_uclamp_max(tid) == Some(test_val);
            let _ = sys::set_task_uclamp_max(tid, orig);
            ok
        } else {
            false
        };

        // 4. EEVDF sched_runtime 2.0 ms slice + readback + restore
        let eevdf_slice = if let Some(orig) = sys::get_task_sched_slice(tid) {
            if orig >= 2_500_000 {
                let ok = sys::set_task_sched_slice(tid, 2_000_000)
                    && sys::get_task_sched_slice(tid) == Some(2_000_000);
                let _ = sys::set_task_sched_slice(tid, 0);
                ok
            } else {
                false
            }
        } else {
            false
        };

        // 5. RLIMIT_NICE >= 20 live lower (+5) and restore (0) round-trip
        let nice_20 = has_rlimit_nice
            && sys::set_process_nice(tid, 5)
            && sys::set_process_nice(tid, 0);

        LiveCaps { uclamp, eevdf_slice, timerslack, ioprio, nice_20 }
    })
    .join()
    .unwrap_or_default()
}

/// Pure, deterministic recommendation policy mapping hardware & verified
/// syscall capabilities to the existing rootless Task Manager settings.
pub fn recommend(hw: &HardwareSnapshot, caps: &LiveCaps) -> Vec<Recommendation> {
    let mut out = Vec::with_capacity(10);
    let scx_active = hw.sched_ext_ops.is_some();
    let scx_name = hw.sched_ext_ops.clone().unwrap_or_default();

    // 1. governorProfile
    if hw.mem_total_mb > 0 && hw.mem_total_mb <= 4096 {
        out.push(Recommendation {
            key: "governorProfile",
            value: Value::String("proactive".into()),
            status: "value",
            reason_code: "probeGovProactiveLowRam",
            reason_arg: format!("{} GB", ((hw.mem_total_mb + 512) / 1024).max(1)),
        });
    } else {
        out.push(Recommendation {
            key: "governorProfile",
            value: Value::String("auto".into()),
            status: "value",
            reason_code: "probeGovAuto",
            reason_arg: format!("{} GB", ((hw.mem_total_mb + 512) / 1024).max(1)),
        });
    }

    // 2. watchMaxRam
    let ram_cap: u64 = if hw.mem_total_mb > 0 && hw.mem_total_mb <= 4096 {
        85
    } else if hw.mem_total_mb <= 9216 {
        91
    } else if hw.mem_total_mb <= 18432 {
        90
    } else if hw.mem_total_mb <= 36864 {
        92
    } else {
        94
    };
    out.push(Recommendation {
        key: "watchMaxRam",
        value: Value::from(ram_cap),
        status: "value",
        reason_code: "probeWatchRamTier",
        reason_arg: format!("{}%", ram_cap),
    });

    // 3. govReclaim
    if hw.has_swap {
        let arg = if hw.zram_mb > 0 {
            if hw.zram_algo.is_empty() {
                "zram".to_string()
            } else {
                format!("zram {}", hw.zram_algo)
            }
        } else {
            "swap".to_string()
        };
        out.push(Recommendation {
            key: "govReclaim",
            value: Value::Bool(true),
            status: "on",
            reason_code: "probeReclaimOn",
            reason_arg: arg,
        });
    } else {
        out.push(Recommendation {
            key: "govReclaim",
            value: Value::Bool(false),
            status: "unsupported",
            reason_code: "probeReclaimNoSwap",
            reason_arg: String::new(),
        });
    }

    // 4. govAppNap
    if scx_active {
        out.push(Recommendation {
            key: "govAppNap",
            value: Value::Bool(true),
            status: "on",
            reason_code: "probeAppNapScx",
            reason_arg: scx_name.clone(),
        });
    } else if !hw.has_cpu_ctrl {
        out.push(Recommendation {
            key: "govAppNap",
            value: Value::Bool(true),
            status: "needs_dropin",
            reason_code: "probeNeedsCpuDropin",
            reason_arg: "+cpu".into(),
        });
    } else {
        out.push(Recommendation {
            key: "govAppNap",
            value: Value::Bool(true),
            status: "on",
            reason_code: "probeAppNapOn",
            reason_arg: String::new(),
        });
    }

    // 5. govSessionBoost (compositor P-core boost on hybrid >= 4 P-cores)
    if scx_active {
        out.push(Recommendation {
            key: "govSessionBoost",
            value: Value::String("off".into()),
            status: "off",
            reason_code: "probeDeferScx",
            reason_arg: scx_name.clone(),
        });
    } else if let Some(pcores) = hw.p_cores {
        if pcores >= 4 && caps.uclamp {
            out.push(Recommendation {
                key: "govSessionBoost",
                value: Value::String("auto".into()),
                status: "value",
                reason_code: "probeSessionBoostHybrid",
                reason_arg: format!("{}P", pcores),
            });
        } else {
            out.push(Recommendation {
                key: "govSessionBoost",
                value: Value::String("off".into()),
                status: "off",
                reason_code: "probeSessionBoostFewPcores",
                reason_arg: format!("{}P", pcores),
            });
        }
    } else {
        out.push(Recommendation {
            key: "govSessionBoost",
            value: Value::String("off".into()),
            status: "unsupported",
            reason_code: "probeSessionBoostHomog",
            reason_arg: String::new(),
        });
    }

    // 6. govTimerslack
    if caps.timerslack {
        out.push(Recommendation {
            key: "govTimerslack",
            value: Value::Bool(true),
            status: "on",
            reason_code: "probeTimerslackOn",
            reason_arg: String::new(),
        });
    } else {
        out.push(Recommendation {
            key: "govTimerslack",
            value: Value::Bool(false),
            status: "unsupported",
            reason_code: "probeTimerslackUnsupported",
            reason_arg: String::new(),
        });
    }

    // 7. govIoQos (rootless ioprio_set: only effective on bfq / mq-deadline)
    if governor::io_prio_supported(&hw.root_io_sched) && caps.ioprio {
        out.push(Recommendation {
            key: "govIoQos",
            value: Value::Bool(true),
            status: "on",
            reason_code: "probeIoQosSupported",
            reason_arg: hw.root_io_sched.clone(),
        });
    } else {
        let sched = if hw.root_io_sched.is_empty() {
            "unknown".to_string()
        } else {
            hw.root_io_sched.clone()
        };
        out.push(Recommendation {
            key: "govIoQos",
            value: Value::Bool(false),
            status: "unsupported",
            reason_code: "probeIoQosInactive",
            reason_arg: sched,
        });
    }

    // 8. govFrameGuard (only ON on legacy/software GPUs; keeps 10 s calm fast-path on modern GPUs)
    if hw.gpu_class == GpuClass::LegacyOrSw {
        out.push(Recommendation {
            key: "govFrameGuard",
            value: Value::Bool(true),
            status: "on",
            reason_code: "probeFrameGuardLegacyGpu",
            reason_arg: hw.gpu_driver.clone(),
        });
    } else {
        out.push(Recommendation {
            key: "govFrameGuard",
            value: Value::Bool(false),
            status: "off",
            reason_code: "probeFrameGuardFastGpu",
            reason_arg: hw.gpu_driver.clone(),
        });
    }

    // 9. govFocusBoost (requires !scx, +cpu, >= 12 GB RAM, and >= 4P hybrid or >= 8 logical homog)
    let enough_cores = match hw.p_cores {
        Some(p) => p >= 4,
        None => hw.logical_cpus >= 8,
    };
    if scx_active {
        out.push(Recommendation {
            key: "govFocusBoost",
            value: Value::Bool(false),
            status: "off",
            reason_code: "probeDeferScx",
            reason_arg: scx_name,
        });
    } else if !enough_cores || hw.mem_total_mb < 12288 {
        let arg = match hw.p_cores {
            Some(p) => format!("{}P", p),
            None => format!("{}C / {} GB", hw.logical_cpus, ((hw.mem_total_mb + 512) / 1024).max(1)),
        };
        out.push(Recommendation {
            key: "govFocusBoost",
            value: Value::Bool(false),
            status: "off",
            reason_code: "probeFocusBoostThermalGuard",
            reason_arg: arg,
        });
    } else if !hw.has_cpu_ctrl {
        out.push(Recommendation {
            key: "govFocusBoost",
            value: Value::Bool(false),
            status: "needs_dropin",
            reason_code: "probeNeedsCpuDropin",
            reason_arg: "+cpu".into(),
        });
    } else {
        let arg = if caps.eevdf_slice {
            "EEVDF 2ms".to_string()
        } else {
            "cpu.weight 500".to_string()
        };
        out.push(Recommendation {
            key: "govFocusBoost",
            value: Value::Bool(true),
            status: "on",
            reason_code: "probeFocusBoostOn",
            reason_arg: arg,
        });
    }

    // 10. smoothGraphs (off on <= 4 GB or legacy/software GPU to save Canvas CPU)
    if (hw.mem_total_mb > 0 && hw.mem_total_mb <= 4096) || hw.gpu_class == GpuClass::LegacyOrSw {
        out.push(Recommendation {
            key: "smoothGraphs",
            value: Value::Bool(false),
            status: "off",
            reason_code: "probeSmoothGraphsOff",
            reason_arg: hw.gpu_driver.clone(),
        });
    } else {
        out.push(Recommendation {
            key: "smoothGraphs",
            value: Value::Bool(true),
            status: "on",
            reason_code: "probeSmoothGraphsOn",
            reason_arg: String::new(),
        });
    }

    out
}

pub fn probe_json() -> Value {
    let hw = collect_hardware();
    let caps = probe_live_caps(hw.has_rlimit_nice);
    let recs = recommend(&hw, &caps);
    let rec_vals: Vec<Value> = recs
        .into_iter()
        .map(|r| {
            let mut m = Map::new();
            m.insert("key".into(), Value::String(r.key.into()));
            m.insert("value".into(), r.value);
            m.insert("status".into(), Value::String(r.status.into()));
            m.insert("reason_code".into(), Value::String(r.reason_code.into()));
            m.insert("reason_arg".into(), Value::String(r.reason_arg));
            Value::Object(m)
        })
        .collect();
    let mut hw_m = Map::new();
    hw_m.insert("mem_total_mb".into(), Value::from(hw.mem_total_mb));
    hw_m.insert("page_size_kb".into(), Value::from(hw.page_size_kb));
    hw_m.insert("logical_cpus".into(), Value::from(hw.logical_cpus as u64));
    hw_m.insert("p_cores".into(), hw.p_cores.map(|p| Value::from(p as u64)).unwrap_or(Value::Null));
    hw_m.insert(
        "ecore_uclamp_pct".into(),
        hw.ecore_uclamp_pct.map(|e| Value::from(e as u64)).unwrap_or(Value::Null),
    );
    hw_m.insert(
        "sched_ext_ops".into(),
        hw.sched_ext_ops.map(Value::String).unwrap_or(Value::Null),
    );
    hw_m.insert("root_io_sched".into(), Value::String(hw.root_io_sched));
    hw_m.insert("root_rotational".into(), Value::Bool(hw.root_rotational));
    hw_m.insert("btrfs_root".into(), Value::Bool(hw.btrfs_root));
    hw_m.insert("gpu_driver".into(), Value::String(hw.gpu_driver));
    hw_m.insert("gpu_class".into(), Value::String(hw.gpu_class.as_str().into()));
    hw_m.insert("zram_mb".into(), Value::from(hw.zram_mb));
    hw_m.insert("zram_algo".into(), Value::String(hw.zram_algo));
    hw_m.insert("has_swap".into(), Value::Bool(hw.has_swap));
    hw_m.insert("has_battery".into(), Value::Bool(hw.has_battery));
    hw_m.insert("has_cpu_ctrl".into(), Value::Bool(hw.has_cpu_ctrl));
    hw_m.insert("has_rlimit_nice".into(), Value::Bool(hw.has_rlimit_nice));

    let mut caps_m = Map::new();
    caps_m.insert("uclamp".into(), Value::Bool(caps.uclamp));
    caps_m.insert("eevdf_slice".into(), Value::Bool(caps.eevdf_slice));
    caps_m.insert("timerslack".into(), Value::Bool(caps.timerslack));
    caps_m.insert("ioprio".into(), Value::Bool(caps.ioprio));
    caps_m.insert("nice_20".into(), Value::Bool(caps.nice_20));

    let mut root = Map::new();
    root.insert("hardware".into(), Value::Object(hw_m));
    root.insert("caps".into(), Value::Object(caps_m));
    root.insert("recommendations".into(), Value::Array(rec_vals));
    Value::Object(root)
}

pub fn cmd_probe() {
    let v = probe_json();
    println!("{v}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_rec<'a>(recs: &'a [Recommendation], key: &str) -> &'a Recommendation {
        recs.iter().find(|r| r.key == key).unwrap_or_else(|| panic!("missing rec {key}"))
    }

    fn all_caps() -> LiveCaps {
        LiveCaps { uclamp: true, eevdf_slice: true, timerslack: true, ioprio: true, nice_20: true }
    }

    #[test]
    fn policy_matrix_covers_all_six_hardware_archetypes() {
        // 1. 2 GB Intel Mac mini (2C, legacy i915, SATA HDD bfq)
        let mini = HardwareSnapshot {
            mem_total_mb: 1850,
            page_size_kb: 4,
            logical_cpus: 4,
            p_cores: None,
            ecore_uclamp_pct: None,
            sched_ext_ops: None,
            root_io_sched: "bfq".into(),
            root_rotational: true,
            btrfs_root: true,
            gpu_driver: "i915".into(),
            gpu_class: GpuClass::LegacyOrSw,
            zram_mb: 1850,
            zram_algo: "zstd".into(),
            has_swap: true,
            has_battery: false,
            has_cpu_ctrl: true,
            has_rlimit_nice: true,
        };
        let r = recommend(&mini, &all_caps());
        assert_eq!(find_rec(&r, "governorProfile").value.as_str(), Some("proactive"));
        assert_eq!(find_rec(&r, "watchMaxRam").value.as_u64(), Some(85));
        assert_eq!(find_rec(&r, "govIoQos").value.as_bool(), Some(true));
        assert_eq!(find_rec(&r, "govFrameGuard").value.as_bool(), Some(true));
        assert_eq!(find_rec(&r, "govFocusBoost").value.as_bool(), Some(false));
        assert_eq!(find_rec(&r, "smoothGraphs").value.as_bool(), Some(false));

        // 2. 8 GB MacBook Neo (A18 Pro 2P+4E fanless, aurora, mq-deadline)
        let neo = HardwareSnapshot {
            mem_total_mb: 7452,
            page_size_kb: 16,
            logical_cpus: 6,
            p_cores: Some(2),
            ecore_uclamp_pct: Some(40),
            sched_ext_ops: None,
            root_io_sched: "mq-deadline".into(),
            root_rotational: false,
            btrfs_root: true,
            gpu_driver: "aurora".into(),
            gpu_class: GpuClass::EntryIntegrated,
            zram_mb: 7452,
            zram_algo: "zstd".into(),
            has_swap: true,
            has_battery: true,
            has_cpu_ctrl: true,
            has_rlimit_nice: true,
        };
        let r = recommend(&neo, &all_caps());
        assert_eq!(find_rec(&r, "governorProfile").value.as_str(), Some("auto"));
        assert_eq!(find_rec(&r, "watchMaxRam").value.as_u64(), Some(91));
        assert_eq!(find_rec(&r, "govSessionBoost").value.as_str(), Some("off"));
        assert_eq!(find_rec(&r, "govFocusBoost").value.as_bool(), Some(false));
        assert_eq!(find_rec(&r, "govFrameGuard").value.as_bool(), Some(false));
        assert_eq!(find_rec(&r, "govIoQos").value.as_bool(), Some(true));

        // 3. 16 GB Apple M2 Pro (8P+4E, aurora, mq-deadline)
        let m2p = HardwareSnapshot {
            mem_total_mb: 15378,
            p_cores: Some(8),
            logical_cpus: 12,
            gpu_class: GpuClass::ProOrDiscrete,
            ..neo.clone()
        };
        let r = recommend(&m2p, &all_caps());
        assert_eq!(find_rec(&r, "watchMaxRam").value.as_u64(), Some(90));
        assert_eq!(find_rec(&r, "govSessionBoost").value.as_str(), Some("auto"));
        assert_eq!(find_rec(&r, "govFocusBoost").value.as_bool(), Some(true));
        assert_eq!(find_rec(&r, "govFrameGuard").value.as_bool(), Some(false));

        // 4. 32 GB Dual-RTX NODE (Ryzen 24T, nvidia, kyber)
        let node = HardwareSnapshot {
            mem_total_mb: 31978,
            page_size_kb: 4,
            logical_cpus: 24,
            p_cores: None,
            ecore_uclamp_pct: None,
            sched_ext_ops: None,
            root_io_sched: "kyber".into(),
            root_rotational: false,
            btrfs_root: true,
            gpu_driver: "nvidia".into(),
            gpu_class: GpuClass::ProOrDiscrete,
            zram_mb: 8192,
            zram_algo: "lzo-rle".into(),
            has_swap: true,
            has_battery: false,
            has_cpu_ctrl: true,
            has_rlimit_nice: false,
        };
        let r = recommend(&node, &all_caps());
        assert_eq!(find_rec(&r, "watchMaxRam").value.as_u64(), Some(92));
        assert_eq!(find_rec(&r, "govIoQos").value.as_bool(), Some(false));
        assert_eq!(find_rec(&r, "govIoQos").status, "unsupported");
        assert_eq!(find_rec(&r, "govFocusBoost").value.as_bool(), Some(true));
        assert_eq!(find_rec(&r, "govFrameGuard").value.as_bool(), Some(false));

        // 5. 48 GB M4 Pro (10P+4E, aurora-g16, mq-deadline)
        let m4p = HardwareSnapshot {
            mem_total_mb: 47845,
            p_cores: Some(10),
            logical_cpus: 14,
            gpu_driver: "aurora-g16".into(),
            ..m2p.clone()
        };
        let r = recommend(&m4p, &all_caps());
        assert_eq!(find_rec(&r, "watchMaxRam").value.as_u64(), Some(94));
        assert_eq!(find_rec(&r, "govFocusBoost").value.as_bool(), Some(true));

        // 6. sched_ext host (scx_lavd): never enables Focus Boost or Session Boost
        let scx = HardwareSnapshot {
            sched_ext_ops: Some("lavd".into()),
            ..m4p
        };
        let r = recommend(&scx, &all_caps());
        assert_eq!(find_rec(&r, "govSessionBoost").value.as_str(), Some("off"));
        assert_eq!(find_rec(&r, "govFocusBoost").value.as_bool(), Some(false));
        assert_eq!(find_rec(&r, "govFocusBoost").reason_code, "probeDeferScx");
    }

    #[test]
    fn gpu_classifier_ignores_display_only_and_virtual_drivers() {
        let (d, c) = classify_gpu(&["apple-drm".into(), "aurora-g16".into()], 15360);
        assert_eq!((d.as_str(), c), ("aurora-g16", GpuClass::ProOrDiscrete));
        let (d2, c2) = classify_gpu(&["simpledrm".into(), "i915".into()], 1850);
        assert_eq!((d2.as_str(), c2), ("i915", GpuClass::LegacyOrSw));
        let (d3, c3) = classify_gpu(&["vkms".into()], 16384);
        assert_eq!((d3.as_str(), c3), ("software", GpuClass::LegacyOrSw));
    }

    #[test]
    fn live_probe_runs_cleanly_on_this_host() {
        let v = probe_json();
        assert!(v["hardware"]["mem_total_mb"].as_u64().unwrap_or(0) > 0);
        assert_eq!(v["recommendations"].as_array().map(|a| a.len()), Some(10));
    }
}
