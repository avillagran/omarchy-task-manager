# Omarchy Task Manager v0.9.6 — Direct Install One-Liners

## 1. Stable `main` One-Liner (v0.9.6, 100% Rootless)

```sh
curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/run.sh | sh
```

Script: [`run.sh`](run.sh). Installs or updates **Task Manager v0.9.6** from `main`, builds the Rust release engine (`~4.3–5.2 MB` flat RSS, or falls back cleanly to the built-in Python engine), places it on the right section of the Omarchy bar, ensures the rootless `+cpu` App Nap drop-in when not already shipped upstream (`omacom/omarchy#22607`), and reloads the shell. Zero `sudo`.

### What's New in v0.9.6 (Qualified Across 9 Bare-Metal Machines)

- **Compositor-Accurate Frozen-App Veil Z-Order (Hyprland 0.57+):** Preserves Hyprland's real `m_windows` stacking order instead of sorting by `focusHistoryID` across both Rust (`veil.rs`) and Python (`task_manager_light.py`), preventing buried paused windows focused via `follow_mouse` or `hl.dsp.focus` from raising their veil above the front window, with automatic self-healing on normal syncs and Z-order-gated fade-in.
- **In-App Localized Changelog Tab (`Settings → Changelog`):** Lazy-loaded, 5-language (EN/ES/PT/FR/DE) release history tab placed right after **Hyprland** (`1`–`5` / `Tab`) with zero startup cost.
- **Deterministic Hardware Check & Auto-Configure (`task-manager probe`):** Instant (`~3 ms` Rust / `~28 ms` Python) 100% rootless hardware & kernel syscall verifier inside **Settings → Lab** with transparent **Current → Recommended** preview, manual-override protection, atomic **Apply**, and exact **Undo** (`prefs-batch`).
- **Linux `timerslack_ns` Procfs Fix & `>=4P` Slice Guard:** Fixes `/proc/<tid>/timerslack_ns` coalescing on Chromium/Electron UserNS renderers and guards `2.0 ms` EEVDF slices on `<=2P` fanless chips.
- **Isolated On-Demand NVIDIA NVML `gpu-stream` Helper:** Replaces `600/min` `nvidia-smi` forks with **`0 forks/min`** steady-state, **14.2×** faster GPU polling (`174.6 → 12.3 ms` p50), and **100%** reclaim of the `31 MB` NVML mmap on close (`watch` stays **`~5.1 MB` RSS**).
- **Zero-Fork Hyprland `[[BATCH]]` FPS Streaming:** Replaces 16-fork `hyprctl` polling with a single JSON-only socket round-trip (**`0 forks/min`**, **`0.13–1.54 ms`** p95 across 7 live-Hyprland hosts, **263×** faster on NODE).
- **`≤16 GB` ANR Tolerance Cache:** Cuts calm Hyprland ANR IPCs from **`60 → 0.0 /min`** on 8–16 GB Macs and Intel Mac mini (converging to `21 IPC/min`).
- **Background Browser Tab Calm-Skip & Fast Promotion Restore:** Keeps `can_skip_calm` active with background browser tabs (**`1,058 → 131 ms/min`** = **8.05×** less CPU on NODE, `109 ms/min` 0-tab, `0.0` idle tmpfs writes/min) and restores promoted tabs in **`255 ms`** (M2 Pro) / **`502 ms`** (NODE).
- **Apple M4 `aurora-g16` Attribution Fix + Cross-Arch DRM:** Restores M4 GPU process attribution (`0 → 16` procs) alongside **`0.43–3.99 ms`** in-process `aurora` and **`3.58 ms`** Intel `i915` DRM streaming (`0` children, `fd_delta = 0`).
- **Unified `4.00 s` Harmonic Cadence, Multi-Monitor QML Sync & Localized D3cold UI:** Exact `5` closed-card frames / `20 s`, `Shared.js` multi-monitor tab/prefs/GPU history sync, and localized D3cold GPU status across EN/ES/PT/FR/DE.

---

## 2. `dev` Branch + Merged Upstream Drop-ins Backport (`dev.sh`)

```sh
curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh
```

Script: [`dev.sh`](dev.sh). Tracks `dev` (`v0.9.6`) and backports **only** the two **merged** upstream Omarchy drop-ins if missing on older Omarchy installs (auto-skipped when upstream files are present):

1. **Persistent `+cpu` cgroup v2 controller** ([`omacom/omarchy#22607`](https://github.com/omacom/omarchy/pull/22607) — **MERGED**) — user-space `10-omarchy-tm-cpu.conf` (`CPUWeight=100`).
2. **Global `LimitNICE=20` on `user@.service`** ([`omacom/omarchy#23096`](https://github.com/omacom/omarchy/pull/23096) — **MERGED**) — unblocks Chromium/Electron background-tab deprioritization (`28-omarchy-tm-nice.conf`).

*(Closed/rejected upstream PRs `#22833`, `#22832`, and `#22929` have been removed from both `dev.sh` and the plugin itself. `--revert` and Settings → Lab → **Remove retired** cleanly delete any legacy `*-omarchy-tm-*` files from v0.9.0–v0.9.3.)*

- **Rootless mode (no `sudo`):**
  ```sh
  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --rootless
  ```
- **Revert current & legacy OS drop-ins cleanly:**
  ```sh
  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --revert
  ```
