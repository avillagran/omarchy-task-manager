# Omarchy Task Manager — Direct Install & Dev Preview Scripts

## Full `dev` Preview + OS Memory Patches (One-Liner)

```sh
curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh
```

Script: [`dev.sh`](dev.sh). What it installs and configures:

1. **Task Manager v0.6 (`dev` branch)** — installs/updates the plugin to `origin/dev`, compiles the Rust release engine (`~4.1 MB` RSS) when `cargo` is present (or falls back automatically to the built-in Python engine with 100% parity), places it on the bar, and restarts/reloads `omarchy-shell`. Includes live **Performance Lab** A/B toggles in Settings (and via `task-manager pref`):
   - **Disk I/O QoS (`govIoQos`)**: rootless `ioprio_set` (`IOPRIO_CLASS_IDLE`) + cgroup `io.prio.class=idle` for background disk hogs, with `< 1 ms` restore on focus.
   - **Timer coalescing (`govTimerslack`)**: coalesces idle background renderer timers (`timerslack_ns` 50–100 ms).
   - **Auto Frame-Guard (`govFrameGuard`)**: runtime Hyprland `render:direct_scanout` + automatic blur/shadow relief under heavy load (zero config-file edits, restored after 10 s calm).
   - **Focus Boost (`govFocusBoost`)**: boosts focused scope `cpu.weight` to `500` + AC-only temporary `performance` power profile burst under heavy load (never touches battery).
2. **Persistent `+cpu` cgroup v2 controller for app scopes** (preview of [`omacom/omarchy#22607`](https://github.com/omacom/omarchy/pull/22607)) — `~/.config/systemd/user/app-.scope.d/10-omarchy-cpu.conf` (`CPUWeight=100`).
3. **cgroup v2 `io` delegation** (preview of [`omacom/omarchy#22833`](https://github.com/omacom/omarchy/pull/22833)) — `Delegate=io` on `user@.service` (`/etc/systemd/system/user@.service.d/26-omarchy-tm-io.conf`) + `IOAccounting=yes` on `~/.config/systemd/user/app-.scope.d/20-omarchy-io.conf`.
4. **Two-tier `zram` recompression (`lzo-rle` + `zstd`)** (preview of [`omacom/omarchy#22832`](https://github.com/omacom/omarchy/pull/22832)) — on `> 8 GiB` machines with `CONFIG_ZRAM_MULTI_COMP`, adds `/etc/systemd/zram-generator.conf.d/92-omarchy-tm-recomp.conf` (`compression-algorithm = lzo-rle zstd`), `/usr/local/bin/omarchy-tm-zram-recompress`, and a 15-minute idle-priority timer (skipped automatically on `<= 8 GiB` machines already running pure `zstd`).
5. **MGLRU runtime guard** — ensures `/sys/kernel/mm/lru_gen/enabled=y` via `/etc/tmpfiles.d/99-omarchy-tm-mglru.conf` when supported by the running kernel.

### Safety, Rootless Mode & 1-Line Revert

- All system preview files use `*-omarchy-tm-*` names (and `/usr/local/bin/`) so they **never conflict with `pacman`** when the upstream PRs merge.
- **Reboot once** after running so `zram0` picks up `lzo-rle zstd` and `user@.service` activates `Delegate=io`.
- **Rootless mode (no `sudo`):**
  ```sh
  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --rootless
  ```
- **Revert all OS preview patches cleanly:**
  ```sh
  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --revert
  ```

## Stable `main` Rootless Installer

```sh
curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/run.sh | sh
```
