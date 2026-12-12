# Omarchy Task Manager v0.8 — Direct Install & OS Preview Scripts

## 1. Stable `main` One-Liner (v0.8.0, 100% Rootless)

```sh
curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/run.sh | sh
```

Script: [`run.sh`](run.sh). Installs or updates **Task Manager v0.8.0** from `main`, builds the Rust release engine (`~3.8 MB` RSS, or falls back cleanly to the built-in Python engine with 100% parity), places it on the right section of the Omarchy bar, installs the persistent user-space `+cpu` App Nap drop-in (`~/.config/systemd/user/app-.scope.d/10-omarchy-cpu.conf`), and reloads the shell. Zero `sudo`. Includes the v0.8.0 low-overhead engine (**2.1–2.8×** less daemon CPU, **3.2–13.9×** faster `state`, POSIX launcher, opt-in EEVDF `2.0 ms` + `uclamp_min` Focus Boost), 4-tab Settings UI, and 4-hour release checks with 1-click non-interactive updates.

---

## 2. Full Stack Preview + Reversible OS Memory Patches (`dev.sh`)

```sh
curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh
```

Script: [`dev.sh`](dev.sh). Installs **Task Manager v0.8** (with adaptive `io.max` write caps, Performance Lab toggles, root disk scheduler + `btrfs` + `sched_ext` + Frame-Guard badges) plus reversible previews of all 4 companion upstream Omarchy OS patches (all Greptile 5/5):

1. **Persistent `+cpu` cgroup v2 controller** ([`omacom/omarchy#22607`](https://github.com/omacom/omarchy/pull/22607)) — `~/.config/systemd/user/app-.scope.d/10-omarchy-cpu.conf` (`CPUWeight=100`).
2. **cgroup v2 `io` delegation** ([`omacom/omarchy#22833`](https://github.com/omacom/omarchy/pull/22833)) — `Delegate=io` on `user@.service` + `IOAccounting=yes` on app scopes (unlocks rootless adaptive `io.max` write throttling: **−71% to −75%** foreground NVMe `fdatasync` latency on Apple Silicon M4 Pro).
3. **Two-tier `zram` recompression (`lzo-rle` + `zstd`)** ([`omacom/omarchy#22832`](https://github.com/omacom/omarchy/pull/22832)) — on `> 8 GiB` machines with `CONFIG_ZRAM_MULTI_COMP`, adds `compression-algorithm = lzo-rle zstd` and a 15-minute idle-priority recompress timer (auto-skipped on `<= 8 GiB` hosts already on pure `zstd`).
4. **RAM + PMD-size-aware THP/mTHP boot policy** ([`omacom/omarchy#22929`](https://github.com/omacom/omarchy/pull/22929)) — keeps 4 KiB kernels (`x86_64`) on `madvise`, keeps `< 20 GiB` 16 KiB Macs (`8 / 16 / 18 GB`) strictly `never`, and enables `2048kB + 64kB` mTHP (`madvise`, with 32 MiB PMD `never`) on `>= 20 GiB` 16 KiB Macs (**2.57×–5.99×** faster fault-in, **0** compaction stalls).
5. **MGLRU runtime guard** — ensures `/sys/kernel/mm/lru_gen/enabled=y` when supported by the running kernel (pairs with [`omacom/omarchy-pkgs#5281`](https://github.com/omacom/omarchy-pkgs/pull/5281)).

### Safety, Rootless Mode & 1-Line Revert

- All system preview files use `*-omarchy-tm-*` names (and `/usr/local/bin/`) and auto-skip if the upstream Omarchy unit is already installed — **zero `pacman` conflicts**.
- **Reboot once** after running so `zram0` picks up `lzo-rle zstd` and `user@.service` activates `Delegate=io`.
- **Rootless mode (no `sudo`):**
  ```sh
  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --rootless
  ```
- **Revert all OS preview patches cleanly:**
  ```sh
  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --revert
  ```
