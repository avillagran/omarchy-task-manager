# Omarchy Task Manager v0.9 — Direct Install & OS Preview Scripts

## 1. Stable `main` One-Liner (v0.9.0, 100% Rootless)

```sh
curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/run.sh | sh
```

Script: [`run.sh`](run.sh). Installs or updates **Task Manager v0.9.0** from `main`, builds the Rust release engine (`~3.9 MiB` flat RSS, or falls back cleanly to the built-in Python engine with 100% parity), places it on the right section of the Omarchy bar, installs the persistent user-space `+cpu` App Nap drop-in (`~/.config/systemd/user/app-.scope.d/10-omarchy-cpu.conf`), and reloads the shell. Zero `sudo`.

Includes the v0.9.0 zero-fork NDJSON streaming architecture (**0 forks/min** from Quickshell, **2.5×–9.9×** lower daemon CPU), multi-browser `Calm+cpu_busy` governor containment (**2.1×–3.7×** faster heavy SPA open, **2.5×–8.9×** faster click-to-JS, **0.0%** jank across 7 Apple Silicon Lab Macs), FUSE/AppImage `SIGBUS` freeze protection, ZRAM-gated deep thaw (**21.6–39.7 ms**, `0` file refaults), and a 1-click **Lab** badge for optional OS patches.

---

## 2. Full Stack Preview + Reversible OS Performance Patches (`dev.sh`)

```sh
curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh
```

Script: [`dev.sh`](dev.sh). Installs **Task Manager v0.9** (`dev`) plus reversible previews of all companion upstream Omarchy OS patches:

1. **Persistent `+cpu` cgroup v2 controller** ([`omacom/omarchy#22607`](https://github.com/omacom/omarchy/pull/22607)) — `~/.config/systemd/user/app-.scope.d/10-omarchy-cpu.conf` (`CPUWeight=100`).
2. **cgroup v2 `io` delegation** ([`omacom/omarchy#22833`](https://github.com/omacom/omarchy/pull/22833)) — `Delegate=io` on `user@.service` + `IOAccounting=yes` on app scopes (unlocks adaptive `io.max` write throttling: **−50% to −72%** foreground NVMe `fdatasync` latency on Apple Silicon).
3. **Global `LimitNICE=20` on `user@.service`** ([`omacom/omarchy#23096`](https://github.com/omacom/omarchy/pull/23096)) — unblocks Chromium/Chrome/Brave/Electron background-tab deprioritization (`NI=+5 → NI=0`, **2.1×–30.2×** faster foreground wakeup p50 across 10 Lab Macs; `NI=-1` stays strictly `EPERM`).
4. **Two-tier `zram` recompression (`lzo-rle` + `zstd`)** ([`omacom/omarchy#22832`](https://github.com/omacom/omarchy/pull/22832)) — on `> 8 GiB` machines with `CONFIG_ZRAM_MULTI_COMP`, adds `compression-algorithm = lzo-rle zstd` and a 15-minute idle-priority recompress timer (auto-skipped on `<= 8 GiB` hosts already on pure `zstd`).
5. **RAM + PMD-size-aware THP/mTHP boot policy** ([`omacom/omarchy#22929`](https://github.com/omacom/omarchy/pull/22929)) — keeps 4 KiB kernels (`x86_64`) on `madvise`, keeps `< 20 GiB` 16 KiB Macs (`8 / 16 / 18 GB`) strictly `never`, and enables `2048kB + 64kB` mTHP (`madvise`, with 32 MiB PMD `never`) on `>= 20 GiB` 16 KiB Macs (**2.57×–5.99×** faster fault-in, **0** compaction stalls).
6. **MGLRU runtime guard** — ensures `/sys/kernel/mm/lru_gen/enabled=y` when supported by the running kernel (pairs with [`omacom/omarchy-pkgs#5281`](https://github.com/omacom/omarchy-pkgs/pull/5281)).

### Safety, Rootless Mode & 1-Line Revert

- All system preview files use `*-omarchy-tm-*` names (and `/usr/local/bin/`) and auto-skip if the upstream Omarchy unit is already installed — **zero `pacman` conflicts**.
- **Reboot once** after running so `zram0` picks up `lzo-rle zstd` and `user@.service` activates `Delegate=io` + `LimitNICE=20`.
- **Rootless mode (no `sudo`):**
  ```sh
  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --rootless
  ```
- **Revert all OS preview patches cleanly:**
  ```sh
  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --revert
  ```
