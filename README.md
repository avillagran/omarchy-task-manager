# Task Manager

## Quick install

```sh
omarchy plugin add https://github.com/avillagran/omarchy-task-manager --enable --yes && omarchy bar put io.github.avillagran.omarchy-task-manager --section right
```

Updating from an earlier version (v0.7 or older):

```sh
omarchy plugin update io.github.avillagran.omarchy-task-manager --yes
```

*(Starting with v0.8, future updates notify automatically and install in 1 click directly from inside the widget.)*

![Processes tab: unified RAM bar, live memory governor HUD, apps and background groups with smooth CPU sparklines, and CPU/RAM/core activity graph](preview.png)

| GPUs (`2`) | Compositor FPS (`3`) | Settings → Lab (`O`) |
| --- | --- | --- |
| ![GPUs tab: radial load gauge, segmented VRAM/UMA bar, KPI sparklines, liquid-scrolling GPU activity graph, hardware engines, and GPU process table](preview-gpus.png) | ![Compositor FPS tab: live Wayland FPS and frame-time graphs, p50/p95/1%-low stats, Hyprland runtime toggles, and active layer surfaces](preview-fps.png) | ![Settings Lab tab: 4-tab Settings bar, Performance Lab toggles, live Runtime Stack strip, and optional reversible System patches](preview-settings.png) |

## What's included

Rootless direct install for Omarchy. It places **Task Manager** on your bar and enables the **memory management fixes** out of the box:

- **v0.9.8 More Accurate Memory & Apple Silicon GPU Accounting** — fixes double-subtraction of `Unevictable` and UMA GPU memory from swappable anonymous headroom, subtracts `session.slice` anonymous memory when `memory.swap.max=0`, passes capped swappable headroom into the zram-aware watchdog gate (now active on both Rust and Python engines) with a scaled floor for 2 GB hosts, and requires `>= 256 MiB` of zram data before trusting live compression ratios; introduces cached global cross-PID `(driver, pdev, client-id)` DRM deduplication (climbing the process tree and breaking ties by earliest `starttime`, with client-keyed engine deltas), eliminating phantom double-billed GPU memory from inherited non-`O_CLOEXEC` render FDs on Apple Silicon; restores GPU memory cap reporting on M1/M2-class `aurora` GPUs (`limit=0`, `>= 99%` unreclaimable -> `unreclaimable_limit`); and adds a conservative PSI-scaled `GPUReclaim / 2` credit to effective availability without changing raw `MemAvailable` or OOM floors.
- **v0.9.7 Live App Parking, Detached Inspector, Frameless Fresh-Install Windows & Upstream Star Badges** — introduces zero-modification **Live App Parking** (cgroup freeze + ZRAM reclaim + isolated `special:tm-parked-*` workspaces with live `grim` thumbnails, clipboard re-hosting, MPRIS pause, implosion/expansion animation, adaptive top-bar chips, hover preview + `▾` mini-panel, single-instance relaunch interception, and shutdown unpark while preserving Pause + Omi veils); automatically strips Hyprland borders (`border_size=0`), decorations (`decorate=false`), and shadows (`no_shadow=true`) via live IPC on fresh installs for Task Manager, System Monitor widgets, and detached Process Inspectors without editing `hyprland.lua`; adds multi-term `+` deep process search and pop-out `ProcessDetailWindow` with follow-across-restarts; replaces Settings → Lab patch clutter with clickable **`★ Built into Omarchy`** upstream PR badges (`#22607`, `#23096`, `#23302` with stable backport + 1-click cleanup) and a reversible **Observer mode (Disable optimizations)** A/B toggle; and upgrades CPU/RAM/GPU graphs to 10 fps translation glides, 1:1 Wayland scrolling, and GEM VRAM / layer-shell / `SIGSTOP` `memory.high` livelock protection.
- **v0.9.6 compositor-accurate veil Z-order & in-app Changelog tab** — fixes frozen-app veil Z-order on Hyprland 0.57+ across both Rust (`veil.rs`) and Python (`task_manager_light.py`) engines by preserving Hyprland's real `m_windows` stacking order instead of sorting by `focusHistoryID` (preventing buried paused apps focused via `follow_mouse` or `hl.dsp.focus` from raising their veil above the front window), self-healing misplaced veils on normal syncs, and gating `placed_veils` fade-in on confirmed Z-order; adds a lazy-loaded, 5-language **Changelog** tab right after **Hyprland** in `Settings` (`1`–`5` / `Tab`).
- **v0.9.5 deterministic Hardware Check & Auto-Configure (`task-manager probe`), atomic `prefs-batch` Undo, `timerslack_ns` procfs fix & clean upstream-only drop-ins** — adds an instant (`~3 ms` Rust / `~28 ms` Python), 100% rootless **Hardware Check & Auto-Configure** card at the top of `Settings → Lab` that inspects hardware/kernel invariants (RAM tier, zram, CPU P/E topology, `sched_ext`, root disk scheduler, rotational HDD, Btrfs, D3cold-safe GPU class) and verifies live syscall capabilities (`timerslack_ns`, `uclamp`, `ioprio_set`, `EEVDF slice`, `RLIMIT_NICE >= 20`) on an ephemeral self-thread with zero synthetic load, showing a transparent **Current → Recommended + reason** preview (respecting manual overrides) with single-click atomic **Apply** and exact **Undo** (`prefs-batch` with `__unset__`); fixes a silent Linux procfs path bug where `timerslack_ns` read `/proc/<pid>/task/<tid>/timerslack_ns` (`ENOENT`) instead of `/proc/<tid>/timerslack_ns` (restoring real Chromium/Electron UserNS timer coalescing); enforces `>= 4 P-cores` on hybrid CPUs in `focus_slice_target` (protecting fanless `2P+4E` chips); and purges all retired upstream proposals (`+io`/`Delegate=io`/`io.max`, two-tier `zram`, `mTHP`, `MGLRU`) while keeping **Remove retired** (`cleanup`) and startup release-only shims for v0.9.0–v0.9.3 upgraders.
- **v0.9.4 isolated NVML streaming, zero-fork `[[BATCH]]` FPS, `≤16 GB` ANR cache, bg-tab calm-skip & M4 `aurora-g16` attribution** — isolates active NVIDIA NVML FFI (`v2` VRAM parity, `v3` procs, PCI D3cold guard) into an on-demand `gpu-stream` child (**`0 forks/min`** steady-state vs `600/min` `nvidia-smi` forks, **`14.2×`** faster GPU polling, **`100%`** of the `31 MB` NVML mmap reclaimed on close so `watch` stays at **`~4.3–5.2 MB` RSS** and never `dlopen`s NVML in-process); replaces 16-fork `hyprctl` FPS polling with pure-Rust JSON-only `[[BATCH]]` IPC (**`0 forks/min`**, **`0.13–1.54 ms`** p95 across 7 machines, **`263×`** faster); adds **`≤16 GB` ANR tolerance caching** (`60 → 0.0` ANR IPCs/min on Neo2, M2 Air, M3 Air, M4 Base & Intel Mac mini, converging to `21 IPC/min`); keeps **`can_skip_calm` active even with background browser tabs** (`NODE` 4-tab S0 CPU **`1,058 → 131 ms/min` = `8.05×`**, 0-tab **`109 ms/min`**, `0.0` idle tmpfs writes/min, **`255–502 ms`** tab-promotion E-core/nice restore); adds a hardened driver-family fallback fixing **Apple M4 `aurora-g16` GPU process attribution (`0 → 16` procs)** plus `0.43–3.99 ms` in-process `aurora` & Intel `i915` DRM streaming (`0` children, `fd_delta = 0`); aligns closed-card streaming to a unified **`4.00 s`** harmonic grid, syncs multi-monitor QML `Shared` tab/prefs/GPU history, and localizes D3cold GPU cards & detail views across all 5 languages. Verified across **9 bare-metal machines** (`x86_64` + `aarch64`, NVIDIA NVML + Apple `aurora`/`aurora-g16` + Intel `i915`).
- **v0.9 zero-fork NDJSON streaming, multi-browser saturation governor & `+nice` drop-in** — eliminates ~9 forks/2s from `quickshell` by streaming live state directly from `task-manager watch --lifeline --stream` (cutting daemon CPU to ~1.0–1.3%), adds **scope-level focus isolation** (fixing multi-instance Chrome/WebApp/Electron masking) and **weight-only `Calm + cpu_busy` background yielding** (exempting live media/call apps like Spotify, Discord, Zoom, OBS, mpv), upgrades the **Focus Latency Lane** to boost active browser `CrRendererMain` + `CrGpuMain` threads automatically under CPU contention (zero idle battery cost), adds **in-app `+nice` (`LimitNICE=20`, merged upstream in `#23096`)** in `Settings → Lab`, deepens Chromium background tab renderers (`+5 → +10` + E-core `uclamp_max`, gated strictly on reversible `RLIMIT_NICE >= 20`) with fast `250 ms` tab-switch unclamp, makes manual Pause drain **ZRAM-only** (`swappiness=max`, zero SSD swap spill) with **ownership-safe pre-thaw `timerslack_ns` restoration** (`21–39 ms` 32 MB deep thaw with `0` file refaults across 7 Apple Silicon models), and fixes FUSE/AppImage freeze safety + `SwapPss` accounting. Verified across 9 bare-metal machines in the Omarchy Mac Lab (`2.1–3.7×` faster heavy SPA loads and `3–8.9×` faster VSync-free `clickJS p95` under continuous multi-browser saturation, `0%` jank across all 7 Apple Silicon models).
- **v0.8 low-overhead engine, 4-tab Settings & 1-click updates** — cuts closed-card `watch` daemon CPU **2.1–2.8×** and voluntary wakeups **4.3–5.1×** via explicit `Instant` deadlines, speeds up `state` **3.2–13.9×** with lockless `statm` + CoW-safe `PssCache` (zero `mmap_read_lock` stalls), replaces per-poll Python spawning with a hardened POSIX launcher, fixes `uma_gpu_mb` in `--brief`, adds opt-in calibrated **EEVDF `2.0 ms`** + hybrid UI `uclamp_min` under Focus Boost (validated across 14 bare-metal Linux/Mac systems), introduces a compact **4-tab Settings UI** (`General · Memory · Lab · Hyprland`), and checks for new releases every 4 hours with at-most-once desktop notifications and 1-click non-interactive upgrades (`omarchy plugin update --yes`).
- **In-app Upstream Drop-ins (`Settings → Lab`)** — no external `curl | sh` scripts needed. Everything that can run rootless works immediately on install; from **Settings → Lab → System patches**, Task Manager detects, backports (only on installs predating the upstream release), and cleanly reverts **only the two merged upstream Omarchy drop-ins**: persistent `+cpu` (`#22607`, rootless) and `+nice` (`#23096`, `LimitNICE=20`), using `*-omarchy-tm-*` filenames that never conflict with `pacman`. If retired v0.9.x legacy patch files (`+io`, two-tier `zram`, `mTHP`, `MGLRU`) are still present from an earlier install, Settings offers a one-click **Remove retired** cleanup.
- **Closed-loop memory governor (v0.5)** — lockless cgroup v2 `memory.stat` accounting (`inactive_anon` bounds, two-speed per-scope AIMD refault backoff, zram compressibility filter), focused-browser cold-tab reclaim, hidden-Electron fast reclaim, Holt predictive spike escalation, `swappiness=0` cold file-cache fallback when zram fills, unified GPU (UMA) accounting, and automatic scaling from 8 GB / ≤ 2 P-core fanless chips to 64 GB+ workstations.
- **App Nap CPU QoS & `< 1 ms` focus wakeup** — activates `+cpu` weights in `app-graphical.slice` at runtime, puts deeply idle background scopes into `cpu.idle=1` (`SCHED_IDLE`), coalesces UserNS browser/Electron renderer timers via `/proc/<pid>/task/<tid>/timerslack_ns` (with `cubeb`/`alsoft`/PipeWire audio exemptions), defers automatically when `sched_ext` is active, and restores focused scopes in `< 1 ms` over Hyprland `socket2`.
- **Performance Lab toggles (v0.6–v0.8)** — live A/B toggles in Settings (and via `task-manager pref`) for **Disk I/O QoS** (`govIoQos`, opt-in rootless `ioprio_set` on `bfq`/`mq-deadline` disks with `< 1 ms` focus restore; inactive on stock `kyber` SSDs), **Timer coalescing** (`govTimerslack`), **Auto Frame-Guard** (`govFrameGuard`, runtime Hyprland `direct_scanout` + automatic blur/shadow relief under load), and **Focus Boost** (`govFocusBoost`, foreground `cpu.weight=500`, calibrated EEVDF `2.0 ms` slice on `>= 4 P-cores`, and hybrid UI `uclamp_min`), plus a live Runtime Stack status strip (`sched_ext`, `io: <sched>`, `I/O QoS`, `Frame-Guard`, `Boost`, `btrfs`).
- **Transparent memory UX & per-app rules** — live measured zram savings ledger (`+GB saved (3.0×)`), compressed-pool overlay in the RAM bar, per-app packed memory readout, 5-minute stall proof, live Explain event feed, 1-verb Smart Nudge, and per-app `HOT` (pin) / `EAGER` memory rules (`M` key or `task-manager rule <app> <pin|eager|smart>`).

Your Omarchy bar gains a kill switch for RAM hogs, a live multi-GPU
monitor, and a Wayland compositor FPS lab. When memory runs out, apps
freeze in place — greyed out, under the watchful eye of a blinking Omi —
while the kernel squeezes their idle pages into compressed RAM. Click, and
they come back like nothing happened.

## The fun parts

- **Pause any app.** One click (or `Space`) freezes a whole app family. CPU
  drops to zero on the spot, and the row (or an optional grey veil over its
  window, with the app's name on a green badge) tells you it is paused.
- **It watches while you don't.** The engine reads memory pressure every
  two seconds and auto-pauses the greediest apps before the desktop seizes
  up. You get a notification, not a lockup. Gear → Watchdog turns it off.
- **Frozen apps hand their RAM back.** While frozen, a temporary
  `memory.high` cap lets the kernel reclaim the app's cold pages, into
  compressed RAM on Omarchy's zram swap. Paused apps stop costing you
  memory, not just CPU.
- **You set the limits.** Gear → max RAM% before the watchdog bites,
  optional CPU ceiling, bar display, sparklines. Sane defaults, your call.
- **Hunt single browser tabs.** Expand any app's process tree and pause or
  kill one renderer — that one tab eating 2 GB — while the rest of the
  browser never notices.
- **Kill what won't die.** The crosshair button (or `K`) is xkill for
  Wayland: the card steps aside and the next window you click is killed by
  Hyprland itself (`Esc` cancels). Row kills escalate too: SIGTERM, then
  SIGKILL 2.5 s later for anything still alive.
- **Unstick the shell.** The reset button runs `omarchy-restart-shell`.
  Hold `SUPER` (or press it just before clicking) and it turns into a red
  bolt: the forced reset, for a shell too wedged to answer its own restart.
- **No fake "not responding" dialogs.** The engine turns Hyprland's ANR
  popup off at runtime *before* it pauses anything (never in your config
  files), keeps it off while memory is under pressure or anything is
  paused, and restores your original setting 30 s after things calm down.
  Any `hyprland-dialog` that still appears meanwhile is dismissed.
- **Free RAM on demand.** The card's **Free RAM** chip runs one bounded
  sweep (`task-manager reclaim`) that pushes idle memory of background and
  unfocused apps to zram/swap, never touching the focused one, and shows
  how much it freed. Thresholds, budgets and the default auto-pause level
  scale with the machine's RAM (8, 16, 32, 64 GB and up).
- **Real numbers, live.** Bar pill (icon / numbers / numbers + graphs),
  per-row CPU sparklines on a fixed 0–100% scale whose bars take the CPU
  column's colours (so a past spike still shows), full CPU/RAM history with
  per-core detail, and a System section showing what the daemons are up to.
  Per-app CPU is % of one core, like `top`.
- **Multi-GPU telemetry tab (`2`).** Live monitoring for NVIDIA (multi-GPU
  discrete), Apple Silicon (`aurora`/`asahi` UMA), AMD (`amdgpu`), Intel
  (`i915`/`xe`), and generic DRM/GEM: animated 270° radial load gauge,
  segmented VRAM/UMA bar with controller badge, sculpted KPI cards (Power,
  Temp, Fan, Jobs/s, Clock) with inline sparklines, smooth liquid-scrolling
  multi-series activity graph with toggleable overlays, hardware engines
  breakdown, and a sortable GPU process list.
- **Compositor FPS & Frame-Time Lab (`3`).** Live Wayland `FrameAnimation`
  FPS and frame-time graphs (avg, p50, p95, max, 1% low, drop %) plus
  runtime Hyprland diagnostic toggles (blur, xray, shadows, direct scanout,
  animations) with zero idle cost when closed.
- **Hybrid-CPU P-core boost.** Keeps `session.slice` (Hyprland, Quickshell,
  PipeWire) responsive under heavy load via per-thread `uclamp_min` scheduling
  hints without leaving E-core contention to stall the compositor.
- **Keyboard first.** `1`/`2`/`3` or `Tab` switch views, `↑↓` select, `Enter`
  focus, `Space` pause, `M` cycle memory rule (`Smart` / `HOT` / `EAGER`),
  `X` kill, `→` tree, `K` click-kill, `G` graphs,
  `D` cores, `B` bar mode, `R` refresh, `Esc` close. A legend line at the
  bottom of the card lists them all.
- **A list you can scan.** App icons, a RAM bar coloured by how full memory
  is, CPU and RAM in aligned columns that warm up with load, click a column
  title to sort, `/` to filter by name or PID, and quick filters (paused,
  CPU ≥ 5%, RAM ≥ 500 MB).
- **Speaks your language.** EN, ES, PT, FR, DE, following your Omarchy
  locale.

## Requirements

- Omarchy (Hyprland + the Omarchy shell) on cgroup v2.
- Nothing to install for the **light engine**: it runs on the system's
  `/usr/bin/python3` (stock on Omarchy), standard library only.
- Optional, for the **full engine**: Rust (`cargo`). On Omarchy: menu →
  Install → Development → Rust. The engine has no third-party crates.

## Install

```sh
omarchy plugin add https://github.com/avillagran/omarchy-task-manager --enable --yes && omarchy bar put io.github.avillagran.omarchy-task-manager --section right
```

You can move or adjust the widget later from Omarchy shell bar settings.
Everything runs rootless out of the box — the memory governor scales to your
machine's RAM and CPU topology (including 8 GB / ≤ 2 P-core fanless chips) and
enables `+cpu` weights in `app-graphical.slice` at runtime. *(Upstream Omarchy
defaults shipped in [`omacom/omarchy#22607`](https://github.com/omacom/omarchy/pull/22607)
and [`omacom/omarchy#23096`](https://github.com/omacom/omarchy/pull/23096).)*

The plugin ships **source only**, no prebuilt binary, and two engines that
speak the same commands and JSON:

| | Light (Python) | Full (Rust) |
|---|---|---|
| Needs | nothing (stock `python3`) | `cargo`, builds locally |
| List, pause/resume, kill, tree, veils | yes | yes |
| Pressure safety net (auto-pause) | yes | yes |
| Memory governor + `session.slice` uclamp | yes | yes |
| Multi-GPU telemetry & Compositor FPS lab | yes | yes |
| Per-app CPU % | while the card is open | always |
| Watch, resident | ~17 MB; ~0.05% CPU while memory is calm, ~0.3% while the governor works | ~4.3–5.2 MB, ~0.03–0.2% CPU calm |

The card starts on the light engine at once. Unless you chose Light in the
gear panel, it also runs `bin/task-manager-build.sh`
(`cargo build --release --locked --offline` on `bin/task-manager-rs`; the
first time about a minute, later an incremental check) and switches to the full engine
when it builds. Without `cargo`, or if the build fails, it stays on the
light engine and the gear panel says why. Nothing is downloaded.

### Optional System Patches & Built-in Updates (all inside the widget)

- **100% rootless out of the box:** the closed-loop memory governor, App Nap CPU QoS, rootless Disk I/O QoS (`ioprio_set`), per-TID timerslack coalescing, Auto Frame-Guard, opt-in Focus Boost (EEVDF `2.0 ms` + hybrid UI `uclamp_min`), multi-GPU telemetry, and Compositor FPS lab all run with **zero `sudo`**.
- **In-app Upstream Drop-ins (`Settings → Lab → System patches`):** shows live status badges (`✓` active, `↻` installed pending re-login, `○` missing) strictly for the two **merged upstream Omarchy drop-ins** (auto-skipped on up-to-date Omarchy installs; reversible anytime via local auditable `bin/task-manager-os-setup.sh`, zero `curl | sh`):
  - **`+cpu`** ([`omacom/omarchy#22607`](https://github.com/omacom/omarchy/pull/22607), rootless) — enables the cgroup v2 CPU controller on `app-.scope` so Focus Boost can weight the active app.
  - **`+nice`** ([`omacom/omarchy#23096`](https://github.com/omacom/omarchy/pull/23096), `LimitNICE=20` on `user@.service`) — allows Chromium/Electron browsers to deprioritize background renderers and restore them on focus.
  - Retired upstream proposals (`+io`, two-tier `zram`, `mTHP`, `MGLRU`) are **not** installed; if legacy `*-omarchy-tm-*` files remain from an earlier v0.9.x version, **Remove retired** (`cleanup`) or **Revert** deletes them cleanly.
- **Automatic release notifications & 1-click updates:** `bin/task-manager-update-check.py` checks `main/manifest.json` once every 4 hours with `ETag`/`304` (configurable in `Settings → General`), sends **at most one** desktop notification per new release, and shows a persistent **Update** button inside the card that runs `omarchy-plugin-update io.github.avillagran.omarchy-task-manager --yes` directly in-app without opening a diff pager.

## Remove

```sh
omarchy plugin remove io.github.avillagran.omarchy-task-manager --yes
```

Removing or disabling the plugin stops the engine with the shell's widget:
it resumes every app it paused and drops every memory limit it set before
exiting. What stays behind, all yours to delete:

- `~/.local/state/omarchy-task-manager/` (preferences and card size)
- `~/.cache/omarchy-task-manager/` (Python bytecode and Rust build outputs)
- any extra you applied from the gear panel: press **Remove** there first, or
  remove their standalone `require("hypr.task-manager-…")` (or legacy
  `require("task-manager-…")`) lines from `hyprland.lua` and save successfully
  **before** deleting the corresponding unmodified generated module

## What it touches

- **Reads:** `/proc`, `/sys/fs/cgroup` (your own user slice), memory
  pressure (PSI), and Hyprland's IPC socket.
- **Writes:** `cgroup.freeze`, `memory.high` and `memory.reclaim` inside
  your own user slice; its preferences in
  `~/.local/state/omarchy-task-manager/`; history, locks and runtime state
  in `$XDG_RUNTIME_DIR/omarchy-task-manager/` (gone at logout). Both are
  private (mode 0700), written atomically, and no symlink is followed.
- **Never:** your Hyprland or Omarchy config, your browser profiles, files
  outside those two directories, or the network. No root, no elevated
  helper, no background service: the engine is a child of the shell and
  dies with it.
- **Signals** go only to your own processes, through pidfds checked against
  the process start time, so a recycled PID can never be hit.

## Configurable memory profile, ANR guard & visual monitors

- **Memory governor profile** (gear panel: `Auto` / `Proactive` / `Conservative` / `Off`):
  scales thresholds and `memory.reclaim` budgets to the machine's RAM without
  root or editing `/etc/sysctl.d/`. In `Auto` on ≤16 GB machines where
  `vm.swappiness <= 10` and zram/swap is free, gentle background reclaim starts
  slightly earlier; `Proactive` compresses cold background scopes into zram
  early; `Conservative` steps in only under real scarcity (ideal for local AI).
- **ANR dialog guard** (gear panel: `Auto` / `On pause` / `Always off`):
  controls Hyprland's "Application Not Responding" dialog live via IPC without
  touching `~/.config/hypr/`, always restoring the original values on exit.
  In `Auto`, ≤16 GB machines use a gentler idle tolerance (6 pings) in calm
  state and suppress the dialog completely during pauses or memory pressure.
- **Visual system monitor windows** (header monitor icon, or
  `qs ipc call omarchy.task-manager monitor <rings|pulse|cores|horizon|dial|matrix|orbit|strata>`):
  opens independent, resizable, 100% graphical Wayland windows (**Orbital
  Rings**, **Pulse Wave**, **Core Matrix**, **Liquid Tank**, **Chrono Dial**,
  **Thermal Grid**, **Core Orbits**, and **Memory Bank**) with auto-hiding
  hover grab-to-move, corner resize, and `Glass` / `Solid` / `Clear` surfaces —
  ready to use standalone or pin as desktop widgets with apps like Vitro.

## How the pause works

Omarchy apps run in user scopes on cgroup v2. Freezing sets
`cgroup.freeze=1` (a SIGSTOP fallback covers strays), so a paused app burns
exactly 0 CPU. RAM reclaim is the kernel's own machinery (`memory.high`
plus compressed swap), and thaw restores everything in place. Kill always
thaws first: frozen processes can't handle SIGTERM.

Apps paused automatically by the watchdog resume automatically, one at a
time, after **10 continuous seconds** of healthy resources. Available RAM
must exceed both the recovery margin (12% by default) and 1.5 times the
critical margin, with memory PSI `some < 10` and `full < 1`. If the CPU
watchdog is enabled, CPU use must also fall 10 percentage points below its
limit. Any relapse restarts the wait; each resumed app gets another
10 seconds of observation before the next app resumes.

Only stops recorded by the current watchdog are eligible; existing manual
pauses remain paused. A manual resume or an exited process is removed from
the recovery queue. After automatic resume, the app can be paused again if
critical pressure returns for the usual 5 seconds (its old 10-minute
freeze cooldown is cleared). Both engines use the same policy. You can
still resume an app immediately from the card.

## Optional extras (in the gear panel, always asked first)

Nothing is written to your Hyprland config behind your back. **Apply** in
the gear panel opens a terminal (`bin/task-manager-configure.sh`) that
explains the change, shows the exact lines and asks; only a "yes" writes
anything. For each extra it creates one file of its own,
`~/.config/hypr/task-manager-<extra>.lua`, and adds one
`require("hypr.task-manager-<extra>")` line to `hyprland.lua`, after saving
a private backup next to it (`.task-manager-backup-<random>`). It
refuses symlinked files (dotfiles managers) and runs nothing as root.
**Remove** undoes both the same way. Hyprland reloads on its own; the panel
reads the binds back from Hyprland. You can also add the lines yourself:

- **Show window shortcut**, `SUPER+SHIFT+T`:

  ```lua
  hl.unbind("SUPER + SHIFT + T")
  o.bind("SUPER + SHIFT + T", "Task Manager", "omarchy-shell shell toggle io.github.avillagran.omarchy-task-manager")
  ```

- **Force shell reset shortcut**, `SUPER+CTRL+SHIFT+Delete`, the closest
  thing to CTRL+ALT+DEL that Omarchy leaves free. Hyprland runs it, so it
  works even when the shell is too frozen to click anything. It runs the
  light engine, so it works with or without Rust:

  ```lua
  o.bind("SUPER + CTRL + SHIFT + Delete", "Force reset shell", "<plugin dir>/bin/task-manager-light.sh shell-reset force")
  ```

- **Veils over paused windows.** The grey veil is a real floating window
  stacked over the frozen one, and it needs this window rule to open
  floating and undecorated. Apply it, then turn **Veils** on in the panel:

  ```lua
  hl.window_rule({
    name = "tm-veil-base",
    match = { class = "^org.quickshell$" },
    float = true,
    no_initial_focus = true,
    no_anim = true,
    border_size = 0,
    no_shadow = true,
    no_follow_mouse = true,
    decorate = false,
  })
  ```

## Memory governor

The watchdog's freeze is the last resort. Before that point, the governor
(part of the same engine, every 2 s) keeps the desktop fluid the way macOS
does, using cgroup v2 knobs on the user's own delegated subtree (no root):

| Level | When | What |
|---|---|---|
| calm | above the profile's elevated threshold | limits loosen gradually, then are removed |
| elevated | below the profile's elevated threshold (or stalling) | windowless scopes (agents, builds, test runners) get a `memory.high` a few % below their size each tick, so they reclaim their own pages and slow down instead of evicting your apps; windowed apps left unfocused past the profile's idle time hand cold pages to zram in small `memory.reclaim` chunks |
| critical | below the profile's critical threshold | the same, harder; windowless services are limited too |

The thresholds scale with installed RAM. A small machine needs more headroom
than a large one, so each size gets its own profile (the RAM percentages are
*available* memory):

| RAM | Default max RAM (watchdog) | Elevated below | Critical below | Idle before reclaim (elevated / critical) | Reclaim budget per tick (elevated / critical) | Freeze floor | Emergency sweep budget |
|---|---|---|---|---|---|---|---|
| ≤ 8 GB | 88% | 28% | 16% | 45 s / 15 s | 256 / 512 MB | 32 MB | ¼ of RAM, at least 512 MB |
| 9–20 GB | 90% | 25% | 14% | 60 s / 20 s | 384 / 768 MB | 48 MB | ¼ of RAM, at least 1 GB |
| 21–40 GB | 92% | 20% | 11% | 90 s / 30 s | 512 / 1024 MB | 64 MB | ¼ of RAM, at least 2 GB |
| > 40 GB | 94% | 15% | 8% | 120 s / 45 s | 768 / 1536 MB | 96 MB | ¼ of RAM, at most 12 GB |

The watchdog freezes an app on real scarcity (both Rust and Python engines):
when available memory drops below the raw emergency floor (`4–6%`, capped at
the configured threshold), when memory stalls severely (`psi_full >= 30`) near
the threshold, or when available memory drops below 100% minus the max RAM
setting *and* capped swappable zram headroom / effective availability cannot
cover it (the gear panel overrides the default; the `TM_CRIT_AVAIL_PCT`
environment variable overrides both). The freeze floor
is the `memory.high` a frozen app is held at after its pages are pushed to
zram; the app's own original `memory.high` is recorded and put back when it
resumes. Run `task-manager governor-explain` to see the active profile and
why each memory group is (or is not) being held back right now.

Never touched: the session (Hyprland, the shell), audio, the focused app,
anything frozen. A limited group that stalls on its own memory gets its
limit loosened, never squeezed into a livelock. Every limit is restored when
pressure clears, when the engine stops, and at the next start if it was
killed. The card lists what is being held back.

Additional macOS-inspired rootless protections built into the governor:

- **Anonymous-only reclaim:** proactive `memory.reclaim` requests ask for
  `swappiness=max` (Linux 6.16+, falling back to `200`), so they compress cold
  heaps and leave file cache alone. With the multi-gen LRU enabled on Omarchy's
  x86_64 and 4K ARM64 kernels, any lower number takes an idle app's file pages first: on kernel
  7.3.6, `swappiness=180` took 289 MiB of mapped file and 0 MiB of anonymous
  memory from an idle process. Nothing is requested when zram/swap has no
  room left or the kernel cannot aim at anonymous pages, and the "↓ zram/swap"
  figure in the card counts only what really entered swap
  (`memory.swap.current`), not dropped cache.
- **Refault guard:** in `calm` state, with `vm.swappiness <= 10` and ≥1 GB of
  zram/swap free, the governor watches how much file cache the kernel reads
  back right after evicting it (`workingset_refault_file`). Above 4 MiB/s
  (2 MiB/s in `proactive`) it gently compresses cold anonymous pages of idle
  background scopes, and stops below 1 MiB/s (0.5). A small cache alone is not
  a trigger: macOS on the same 16 GB machine settles at 13-14% of RAM in file
  cache without trouble.
- **CPU priority and App Nap (`cpu.weight` + `cpu.uclamp.max`):** when
  memory is under pressure *or the CPUs are contended* (CPU pressure ≥20%,
  ≥10% in `proactive`), the focused app gets a `cpu.weight` boost (`300`)
  and windowless batch work (builds, agents) yields (`25`, `10` when memory
  is critical). Under CPU contention alone that is a weight and nothing
  else, so a build still takes every core nobody is asking for.
  Under memory pressure (or, in `proactive`, after a long idle) apps with no
  window on screen are napped (`20`) once idle for the profile's delay; a
  visible window next to the one you are typing in is left alone, and so are
  terminals and audio. Services are never demoted: an input method or a
  desktop portal is a `.service` too.
  On Apple Silicon and Intel P+E machines, napped apps and batch work under
  memory pressure also get a `cpu.uclamp.max` cap: a utilization clamp that
  lowers the frequency they ask for and lets the scheduler place them on
  efficiency cores. It is not an affinity and does not confine them there.
  A weight only ranks a cgroup among its siblings, so each one is written
  where the app's group meets the other apps: on the slice itself when all
  of its leaves agree (T3 Code's agents, three slices deep), and for launcher
  apps inside `app-graphical.slice`, where Omarchy leaves the cpu controller
  off, the governor switches it on (`cgroup.subtree_control`, rootless,
  inside `app.slice` only) and off again 30 s after the last weight is gone.
  Every weight, clamp and controller is recorded before it is written and
  restored like the memory limits. `task-manager governor-explain` prints
  where each weight would go without writing anything.
- **Unified GPU memory (`DRM/GEM`):** reads `/proc/<pid>/fdinfo/*` for
  `/dev/dri/*` descriptors (`drm-resident-*`, globally deduplicated across all
  same-user processes by `(driver, pdev, client-id)` and attributed to the
  topmost process-tree owner, breaking ties by earliest `starttime`) so app
  memory totals reflect real unified GPU + RAM footprint without double-billing
  inherited render FDs.

### Measured on 16 GB Apple M2 Pro (Omarchy / Asahi, 7.5 h session)

Under a continuous heavy workload (Chrome 6.2 GB RSS + 377 MB GPU, T3 Code
1.1 GB + 180 MB GPU, Hyprland/Quickshell 3.7 GB, background agents and
services on 15.0 GB usable RAM) with `vm.swappiness=1`:

- **RAM used:** 61.7%–65.0% (5.6 GB available) with **5.3 GB** of clean
  file/`.text` cache kept hot (`0.1 MiB/s` refaults).
- **Compressed RAM (`zram0`):** 1,206 MiB of cold background heaps packed into
  415 MiB physical (**2.91×** effective ratio, ~791 MiB saved), with **0 B**
  written to `/swap/swapfile`.
- **Stalls & kills:** `pgsteal_direct = 0`, memory PSI `0.00` live (`1.45 s`
  total over 7.5 h), **0** apps frozen, **0** OOM kills.
- **Overhead:** Rust watch daemon at **3.6 MiB** RSS after ~5 h continuous run.

## When the shell itself is stuck

The reset button (`task-manager-launch.sh shell-reset`) is the normal
restart (`omarchy-restart-shell`). The forced reset (`shell-reset force`)
SIGKILLs, in order: the shell's supervisor (`omarchy-launch-shell`, which
would otherwise relaunch a second shell), every quickshell process of the
Omarchy shell config (the instance and any hung `qs ipc` clients), any
stuck `omarchy-restart-shell`, and the helpers the shell spawned, then
starts a fresh shell. Apps opened from the launcher (their own scopes)
survive, and so do quickshell instances of other configs.
`shell-reset list` prints what `force` would kill, killing nothing.

The reset first moves into its own session, since the button lives in the
shell being restarted. If the shell is so frozen that its buttons don't
respond, use the `SUPER+CTRL+SHIFT+Delete` extra above.

## zswap vs zram

Omarchy swaps to zram (compressed RAM), so the card stays quiet about zswap.
Only on a machine whose swap is a plain disk does the card suggest turning
zswap on (see the Arch Wiki page "Zswap"); it never changes it for you.

## Development note: `import QtQuick 6.11`

Every QML file imports `QtQuick 6.11` (and `QtQuick.Window 6.11`), never the
unversioned module. Qt 6.12 added a `QtQuick` `Color` singleton that shadows
`Color` from Omarchy's `qs.Commons`, leaving theme colors `undefined`
(white surfaces, black text, `Cannot read property 'background' of
undefined`). An unversioned `import QtQuick.Window` re-imports the latest
QtQuick and brings the problem back. New files must use the pinned import.

## Layout

    manifest.json
    BarWidget.qml                  bar pill + native movable window + veils
    Shared.js                      in-memory state shared by widget instances
    ActivityGraph.qml, OmiFace.qml graph and mascot
    i18n.json                      EN/ES/PT/FR/DE
    bin/task_manager_light.py      light engine (Python standard library)
    bin/task-manager-light.sh      runs it: python3 -I -S, bytecode cached in ~/.cache
    bin/task-manager-configure.sh  gear panel Apply/Remove: explains, asks, then edits ~/.config/hypr
    bin/task-manager-build.sh      offline, locked cargo build of the full engine
    bin/task-manager-launch.sh     runs the built full engine
    bin/task-manager-rs/           Rust engine source (no dependencies)
    tests/test_light_engine.py     python3 -I tests/test_light_engine.py

## License

MIT, see [LICENSE](LICENSE).

## Credits

- **Omi**, the mascot blinking over your paused apps, was an idea by
  [@tahayvr](https://github.com/tahayvr). The vector path comes from the
  official Omarchy brand assets.

### Pause notices and moving the panel

Automatic pause notices show the application's desktop icon with a pause badge.
The notice closes when all stops owned by that pause clear, including automatic
recovery and manual resume. A partial or failed resume keeps it visible. Closing
the watchdog also releases its notices; no notification-ID files are stored.
Both engines share `bin/pause-notification.py` (stock Python, `notify-send` and
`gdbus`). ImageMagick (`magick`) renders the badge in a private temporary directory;
if rendering or icon lookup is unavailable, the notice uses a fixed generic pause icon
and its explicit paused summary. Temporary images are removed after closure.

The panel is a native window: drag its header, use the compositor's move shortcut,
or resize it across monitors. Its size is saved after resizing. It follows normal
window stacking and workspace behavior. It no longer captures a monitor-wide
layer surface. CPU/RAM icons, percentages and bar graphs share the panel's usage
colors: green below 50%, yellow from 50%, orange from 75%, red from 90%.

The local Omarchy notification service can preserve the temporary icon across
reloads via the optional `x-omarchy-app-icon-path` hint. The service must remove
the visible card on the sender's `CloseNotification`, as well as drop its actions;
otherwise a completed pause leaves a stale toast despite a successful close.

### Rust builds and live reload

Rust still builds automatically on first use and after source updates, offline
and locked. Cargo output lives exclusively in
`${XDG_CACHE_HOME:-$HOME/.cache}/omarchy-task-manager/rust/<installation-id>/`.
Both the build and launch scripts share the same cache resolver; separate source
installations have separate output directories. Cache subdirectories are private
(0700), and symlinks are refused. A cache configured inside a plugin falls back
to the normal user cache to avoid triggering live reload.

No build artifacts, lock files or Python bytecode are written under the installed
plugin. Existing `bin/task-manager-rs/target` artifacts are ignored and need not
be deleted or rebuilt by hand. Removing the Rust cache frees the build outputs;
the plugin automatically rebuilds on its next load. The Python fallback remains
available when Cargo is missing or a build fails.

On each open the native panel is centered inside the cursor monitor's usable
work area, leaving 24 logical pixels on every side in addition to the space
reserved for the Omarchy bar. Saved sizes are clamped to that area, including
sizes inherited from older versions that recorded a tiled/full-screen window.
Initial compositor negotiation is never saved as a user resize. Native dragging
and resizing remain available after placement; no Hyprland config is changed.
Concurrent preference updates (including window width and height) share a bounded
private lock in both engines, so one saved setting cannot overwrite another.

Search accepts at most 256 characters. Native clipboard import is disabled;
Ctrl+V and Shift+Insert explicitly read a capped, two-second `wl-paste` stream
(stock `wl-clipboard` on Omarchy). Selection editing and typed text stay local.
App icons resolve only validated theme names; missing/invalid entries use the
letter fallback. Notification badge rendering has independent address-space,
CPU, file-size and pixel-cache limits and strips metadata.

Optional Hyprland changes remain opt-in and confirmation-gated. The config
helper reads the full owned regular file up to 256 KiB, preserves unrelated
bytes and its mode, and makes private recovery backups. It migrates legacy
standalone references and removes both forms before deleting a generated module.
Unknown/edited modules, unsafe files and read/replace failures are refused;
the module remains in place when an update fails. No desktop config is changed
by normal plugin loading or Rust compilation.
