#!/bin/sh
# Omarchy Task Manager (dev v0.5) + OS memory patches preview one-liner.
#
# Installs/updates Task Manager from the `dev` branch, builds the Rust engine
# (if cargo is present), places it on the Omarchy bar, and installs reversible
# preview drop-ins for the upstream memory PRs:
#   - omacom/omarchy#22607 : +cpu controller on desktop app scopes (CPUWeight=100)
#   - omacom/omarchy#22833 : cgroup v2 io delegation (Delegate=io + IOAccounting=yes)
#   - omacom/omarchy#22832 : two-tier zram recompression (lzo-rle + zstd, 15m timer)
#   - MGLRU runtime guard  : ensures /sys/kernel/mm/lru_gen/enabled=y when supported
#
# All preview system files use *-omarchy-tm-* names (and /usr/local/bin) so they
# never conflict with pacman when the upstream PRs merge.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --rootless
#   curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --revert
set -eu

ID="io.github.avillagran.omarchy-task-manager"
REPO="https://github.com/avillagran/omarchy-task-manager"
PLUGINS_DIR="${HOME}/.config/omarchy/plugins"
PLUGIN_PATH="${PLUGINS_DIR}/${ID}"

USER_SCOPE_DIR="${HOME}/.config/systemd/user/app-.scope.d"
USER_CPU_CONF="${USER_SCOPE_DIR}/10-omarchy-cpu.conf"
USER_IO_CONF="${USER_SCOPE_DIR}/20-omarchy-io.conf"

SYS_IO_CONF="/etc/systemd/system/user@.service.d/26-omarchy-tm-io.conf"
SYS_ZRAM_CONF="/etc/systemd/zram-generator.conf.d/92-omarchy-tm-recomp.conf"
SYS_ZRAM_BIN="/usr/local/bin/omarchy-tm-zram-recompress"
SYS_ZRAM_SVC="/etc/systemd/system/omarchy-tm-zram-recompress.service"
SYS_ZRAM_TMR="/etc/systemd/system/omarchy-tm-zram-recompress.timer"
SYS_MGLRU_CONF="/etc/tmpfiles.d/99-omarchy-tm-mglru.conf"

MODE="install"
ROOTLESS=0

for arg in "$@"; do
  case "$arg" in
    --rootless) ROOTLESS=1 ;;
    --revert)   MODE="revert" ;;
    -h|--help)
      sed -n '2,22p' "$0" 2>/dev/null || printf 'Usage: dev.sh [--rootless | --revert]\n'
      exit 0
      ;;
    *)
      printf 'Unknown option: %s (expected --rootless or --revert)\n' "$arg" >&2
      exit 2
      ;;
  esac
done

write_user_file() {
  dest="$1"
  mkdir -p "$(dirname "$dest")"
  tmp="${dest}.tmp.$$"
  cat >"$tmp"
  chmod 0644 "$tmp"
  mv -f "$tmp" "$dest"
}

write_root_file() {
  dest="$1"
  mode="$2"
  tmp=$(mktemp "/tmp/omarchy-tm-install.XXXXXX")
  cat >"$tmp"
  if sudo install -d -m 0755 "$(dirname "$dest")" &&
    sudo install -m "$mode" -o root -g root "$tmp" "$dest"; then
    rm -f "$tmp"
    return 0
  fi
  rm -f "$tmp"
  return 1
}

acquire_sudo() {
  if ! command -v sudo >/dev/null 2>&1; then
    return 1
  fi
  if sudo -n true 2>/dev/null; then
    return 0
  fi
  if [ -r /dev/tty ]; then
    if [ "$MODE" = "revert" ]; then
      printf '\nRemoving OS preview patches requires sudo.\n'
    else
      printf '\nApplying OS preview patches (Delegate=io, zram lzo-rle+zstd, MGLRU) requires sudo.\n'
    fi
    sudo -v </dev/tty && return 0
  fi
  return 1
}

if [ "$MODE" = "revert" ]; then
  printf 'Reverting Task Manager dev OS preview patches...\n'
  rm -f "${USER_IO_CONF}"
  if acquire_sudo; then
    sudo systemctl disable --now omarchy-tm-zram-recompress.timer 2>/dev/null || true
    sudo rm -f \
      "${SYS_IO_CONF}" \
      "${SYS_ZRAM_CONF}" \
      "${SYS_ZRAM_BIN}" \
      "${SYS_ZRAM_SVC}" \
      "${SYS_ZRAM_TMR}" \
      "${SYS_MGLRU_CONF}"
    sudo systemctl daemon-reload 2>/dev/null || true
  else
    printf 'Warning: sudo unavailable; skipped removing /etc preview files.\n' >&2
  fi
  if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload 2>/dev/null || true
  fi
  printf 'Done: preview OS patches removed. (Task Manager plugin itself was left intact.)\n'
  exit 0
fi

if [ -z "${OMARCHY_PATH:-}" ]; then
  if [ -d "/usr/share/omarchy/default" ]; then
    OMARCHY_PATH="/usr/share/omarchy"
  elif [ -d "${HOME}/.local/share/omarchy/default" ]; then
    OMARCHY_PATH="${HOME}/.local/share/omarchy"
  fi
  [ -n "${OMARCHY_PATH:-}" ] && export OMARCHY_PATH
fi

if ! command -v omarchy >/dev/null 2>&1; then
  printf 'omarchy-task-manager: "omarchy" command not found — this installer is for Omarchy.\n' >&2
  exit 1
fi

printf '==> 1/4 Installing / updating Task Manager (dev branch)...\n'
if [ -L "${PLUGIN_PATH}" ]; then
  if [ -d "${PLUGIN_PATH}/.git" ]; then
    if git -C "${PLUGIN_PATH}" diff --quiet && git -C "${PLUGIN_PATH}" diff --cached --quiet; then
      git -C "${PLUGIN_PATH}" fetch --depth=1 origin "+refs/heads/dev:refs/remotes/origin/dev"
      git -C "${PLUGIN_PATH}" checkout -B dev refs/remotes/origin/dev
    else
      printf 'Note: %s is a symlink with local edits; keeping current checkout.\n' "${PLUGIN_PATH}" >&2
    fi
  fi
  omarchy plugin enable "${ID}" >/dev/null 2>&1 || true
elif [ -d "${PLUGIN_PATH}/.git" ]; then
  git -C "${PLUGIN_PATH}" fetch --depth=1 origin "+refs/heads/dev:refs/remotes/origin/dev"
  git -C "${PLUGIN_PATH}" checkout -B dev refs/remotes/origin/dev
  omarchy plugin enable "${ID}" >/dev/null 2>&1 || true
else
  if [ -e "${PLUGIN_PATH}" ]; then
    omarchy plugin remove "${ID}" --yes
  fi
  omarchy plugin add "${REPO}" --enable --yes
  git -C "${PLUGIN_PATH}" fetch --depth=1 origin "+refs/heads/dev:refs/remotes/origin/dev"
  git -C "${PLUGIN_PATH}" checkout -B dev refs/remotes/origin/dev
fi

DEV_SHA=$(git -C "${PLUGIN_PATH}" rev-parse --short HEAD 2>/dev/null || printf 'unknown')
omarchy bar put "${ID}" --section right

ENGINE="python-light"
if command -v cargo >/dev/null 2>&1 && [ -x "${PLUGIN_PATH}/bin/task-manager-build.sh" ]; then
  printf '==> 2/4 Building Rust v0.5 engine (release)...\n'
  if "${PLUGIN_PATH}/bin/task-manager-build.sh"; then
    ENGINE="rust"
  else
    printf 'Warning: Rust build failed; falling back to Python light engine.\n' >&2
  fi
else
  printf '==> 2/4 cargo not found — using built-in Python v0.5 engine (100%% parity).\n'
fi

printf '==> 3/4 Installing user cgroup drop-ins (+cpu, +io)...\n'
write_user_file "${USER_CPU_CONF}" <<'EOF'
[Scope]
CPUWeight=100
EOF

write_user_file "${USER_IO_CONF}" <<'EOF'
[Scope]
IOAccounting=yes
EOF

if command -v systemctl >/dev/null 2>&1; then
  systemctl --user daemon-reload
fi

IO_STATUS="skipped (--rootless)"
ZRAM_STATUS="skipped (--rootless)"
MGLRU_STATUS="skipped (--rootless)"
REBOOT_NOTE=0

if [ "$ROOTLESS" -eq 0 ]; then
  if acquire_sudo; then
    printf '==> 4/4 Applying OS preview patches...\n'

    # Patch A: Delegate=io on user@.service (omacom/omarchy#22833)
    if [ -f /etc/systemd/system/user@.service.d/25-omarchy-io.conf ]; then
      IO_STATUS="upstream installed"
    else
      write_root_file "${SYS_IO_CONF}" 0644 <<'EOF'
# Preview drop-in for omacom/omarchy#22833 (reversible via dev.sh --revert).
[Service]
Delegate=io
EOF
      IO_STATUS="installed (takes full effect on next login/reboot)"
      REBOOT_NOTE=1
    fi

    # Patch B: Two-tier zram lzo-rle + zstd recompression (omacom/omarchy#22832)
    MEM_KIB=$(awk '$1 == "MemTotal:" { print $2; exit }' /proc/meminfo 2>/dev/null || printf '0')
    if [ -f /etc/systemd/system/omarchy-zram-recompress.timer ]; then
      ZRAM_STATUS="upstream installed"
    elif [ -f /etc/systemd/zram-generator.conf.d/95-omarchy-low-memory.conf ] || [ "${MEM_KIB:-0}" -le 9437184 ]; then
      ZRAM_STATUS="<=8 GiB host (already on pure zstd)"
    elif [ ! -e /sys/block/zram0/recompress ]; then
      ZRAM_STATUS="skipped (kernel lacks CONFIG_ZRAM_MULTI_COMP)"
    else
      write_root_file "${SYS_ZRAM_CONF}" 0644 <<'EOF'
# Preview drop-in for omacom/omarchy#22832 (reversible via dev.sh --revert).
[zram0]
compression-algorithm = lzo-rle zstd
EOF

      write_root_file "${SYS_ZRAM_BIN}" 0755 <<'EOF'
#!/bin/bash
set -euo pipefail

sysfs=${OMARCHY_ZRAM_SYSFS:-/sys/block/zram0}
state_dir=${OMARCHY_ZRAM_STATE_DIR:-/run/omarchy-tm-zram-recompress}
idle_stamp="$state_dir/idle-armed"

if [[ ! -f $sysfs/recomp_algorithm || ! -e $sysfs/recompress ]]; then
  exit 0
fi
if ! grep -Eq '^#[0-9]+:' "$sysfs/recomp_algorithm" 2>/dev/null; then
  exit 0
fi
if [[ -f $sysfs/mm_stat ]]; then
  read -r orig_data_size _ <"$sysfs/mm_stat" 2>/dev/null || orig_data_size=0
  if [[ ! $orig_data_size =~ ^[0-9]+$ ]] || (( orig_data_size == 0 )); then
    exit 0
  fi
fi

printf 'type=huge\n' >"$sysfs/recompress"
if [[ -e $sysfs/idle ]]; then
  if [[ -f $idle_stamp ]]; then
    printf 'type=idle\n' >"$sysfs/recompress"
  fi
  printf 'all\n' >"$sysfs/idle"
  mkdir -p "$state_dir"
  : >"$idle_stamp"
fi
EOF

      write_root_file "${SYS_ZRAM_SVC}" 0644 <<'EOF'
[Unit]
Description=Preview: recompress huge and cold idle zram0 pages with zstd
ConditionPathExists=/sys/block/zram0/recompress

[Service]
Type=oneshot
Nice=19
IOSchedulingClass=idle
CPUSchedulingPolicy=idle
RuntimeDirectory=omarchy-tm-zram-recompress
RuntimeDirectoryPreserve=yes
ExecStart=/usr/local/bin/omarchy-tm-zram-recompress
EOF

      write_root_file "${SYS_ZRAM_TMR}" 0644 <<'EOF'
[Unit]
Description=Preview: periodically recompress huge and cold idle zram0 pages
ConditionPathExists=/sys/block/zram0/recompress

[Timer]
OnStartupSec=15min
OnUnitActiveSec=15min
RandomizedDelaySec=2min
Persistent=false

[Install]
WantedBy=timers.target
EOF

      sudo systemctl daemon-reload
      sudo systemctl enable --now omarchy-tm-zram-recompress.timer
      ZRAM_STATUS="installed (lzo-rle + zstd activates on next reboot)"
      REBOOT_NOTE=1
    fi

    # Patch C: Ensure MGLRU is enabled when kernel supports CONFIG_LRU_GEN
    if [ -e /sys/kernel/mm/lru_gen/enabled ]; then
      write_root_file "${SYS_MGLRU_CONF}" 0644 <<'EOF'
w- /sys/kernel/mm/lru_gen/enabled - - - - y
EOF
      sudo systemd-tmpfiles --create "${SYS_MGLRU_CONF}" 2>/dev/null || true
      MGLRU_VAL=$(cat /sys/kernel/mm/lru_gen/enabled 2>/dev/null || printf 'unknown')
      MGLRU_STATUS="active (${MGLRU_VAL})"
    else
      MGLRU_STATUS="not in kernel (needs omarchy-pkgs#5281 on linux-aurora)"
    fi

    sudo systemctl daemon-reload 2>/dev/null || true
  else
    printf 'Note: sudo skipped/unavailable — installed rootless Task Manager v0.5 + user drop-ins only.\n' >&2
    IO_STATUS="skipped (no sudo)"
    ZRAM_STATUS="skipped (no sudo)"
    MGLRU_STATUS="skipped (no sudo)"
  fi
fi

# Restart or reload Omarchy shell so the new v0.5 plugin + governor start live.
if command -v omarchy-restart-shell >/dev/null 2>&1; then
  omarchy-restart-shell >/dev/null 2>&1 || true
elif command -v omarchy-shell >/dev/null 2>&1; then
  omarchy-shell shell reloadPlugins >/dev/null 2>&1 || true
fi

printf '\n=== Omarchy Task Manager (dev) ready ===\n'
printf '  Plugin : %s (dev @ %s)\n' "${ID}" "${DEV_SHA}"
printf '  Engine : %s\n' "${ENGINE}"
printf '  +cpu   : active (%s)\n' "${USER_CPU_CONF}"
printf '  +io    : %s\n' "${IO_STATUS}"
printf '  zram   : %s\n' "${ZRAM_STATUS}"
printf '  MGLRU  : %s\n' "${MGLRU_STATUS}"
if [ "$REBOOT_NOTE" -eq 1 ]; then
  printf '\nTip: reboot once so zram0 picks up lzo-rle+zstd and user@.service activates Delegate=io.\n'
fi
printf 'Revert OS patches anytime:\n'
printf '  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --revert\n'
