#!/bin/sh
# Omarchy Task Manager v0.9 (dev) + OS performance patches preview one-liner.
#
# Installs/updates Task Manager from the `dev` branch, builds the Rust v0.9
# engine (if cargo is present), places it on the Omarchy bar, and installs
# reversible preview drop-ins for the upstream Omarchy PRs:
#   - omacom/omarchy#22607 : +cpu controller on desktop app scopes (CPUWeight=100)
#   - omacom/omarchy#22833 : cgroup v2 io delegation (Delegate=io + IOAccounting=yes)
#   - omacom/omarchy#23096 : user session LimitNICE=20 (unblocks Chromium/Electron bg tab nice)
#   - omacom/omarchy#22832 : two-tier zram recompression (lzo-rle + zstd, 15m timer)
#   - omacom/omarchy#22929 : RAM + PMD-size-aware THP/mTHP boot policy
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
SYS_NICE_CONF="/etc/systemd/system/user@.service.d/28-omarchy-tm-nice.conf"
SYS_ZRAM_CONF="/etc/systemd/zram-generator.conf.d/92-omarchy-tm-recomp.conf"
SYS_ZRAM_BIN="/usr/local/bin/omarchy-tm-zram-recompress"
SYS_ZRAM_SVC="/etc/systemd/system/omarchy-tm-zram-recompress.service"
SYS_ZRAM_TMR="/etc/systemd/system/omarchy-tm-zram-recompress.timer"
SYS_THP_BIN="/usr/local/bin/omarchy-tm-thp-apply"
SYS_THP_SVC="/etc/systemd/system/omarchy-tm-thp.service"
SYS_THP_DROPIN="/etc/systemd/system/sysinit.target.d/omarchy-tm-thp.conf"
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
      printf '\nApplying OS preview patches (Delegate=io, LimitNICE=20, zram lzo-rle+zstd, THP/mTHP policy, MGLRU) requires sudo.\n'
    fi
    sudo -v </dev/tty && return 0
  fi
  return 1
}

if [ "$MODE" = "revert" ]; then
  printf 'Reverting Task Manager v0.9 OS preview patches...\n'
  rm -f "${USER_IO_CONF}"
  if acquire_sudo; then
    sudo systemctl disable --now omarchy-tm-zram-recompress.timer 2>/dev/null || true
    sudo systemctl disable omarchy-tm-thp.service 2>/dev/null || true
    sudo rm -f \
      "${SYS_IO_CONF}" \
      "${SYS_NICE_CONF}" \
      "${SYS_ZRAM_CONF}" \
      "${SYS_ZRAM_BIN}" \
      "${SYS_ZRAM_SVC}" \
      "${SYS_ZRAM_TMR}" \
      "${SYS_THP_BIN}" \
      "${SYS_THP_SVC}" \
      "${SYS_THP_DROPIN}" \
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

printf '==> 1/4 Installing / updating Task Manager v0.9 (dev branch)...\n'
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
  printf '==> 2/4 Building Rust v0.9 engine (release)...\n'
  if "${PLUGIN_PATH}/bin/task-manager-build.sh"; then
    ENGINE="rust"
  else
    printf 'Warning: Rust build failed; falling back to Python light engine.\n' >&2
  fi
else
  printf '==> 2/4 cargo not found — using built-in Python v0.9 engine (100%% parity).\n'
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
  systemctl --user daemon-reload 2>/dev/null || true
fi

IO_STATUS="skipped (--rootless)"
NICE_STATUS="skipped (--rootless)"
ZRAM_STATUS="skipped (--rootless)"
THP_STATUS="skipped (--rootless)"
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

    # Patch A2: LimitNICE=20 on user@.service (omacom/omarchy#23096)
    if [ -f /etc/systemd/system/user@.service.d/28-omarchy-nice.conf ]; then
      NICE_STATUS="upstream installed"
    else
      write_root_file "${SYS_NICE_CONF}" 0644 <<'EOF'
# Preview drop-in for omacom/omarchy#23096 (reversible via dev.sh --revert).
[Service]
LimitNICE=20
EOF
      NICE_STATUS="installed (takes full effect on next login/reboot)"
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

    # Patch C: RAM + PMD-size-aware THP/mTHP boot policy (omacom/omarchy#22929)
    if [ -f /etc/systemd/system/omarchy-thp.service ]; then
      THP_STATUS="upstream installed"
    else
      write_root_file "${SYS_THP_BIN}" 0755 <<'EOF'
#!/bin/bash
set -euo pipefail

sysfs=${OMARCHY_THP_SYSFS:-/sys/kernel/mm/transparent_hugepage}
meminfo=${OMARCHY_THP_MEMINFO:-/proc/meminfo}
cmdline=${OMARCHY_THP_CMDLINE:-/proc/cmdline}

[[ -e $sysfs/enabled ]] || exit 0

if [[ -r $cmdline ]] && grep -Eq '(^|[[:space:]])(transparent_hugepage|thp_anon)=' "$cmdline"; then
  exit 0
fi

write_sysfs() {
  local path=$1 value=$2
  [[ -w $path ]] || return 0
  printf '%s\n' "$value" >"$path" 2>/dev/null || true
}

pmd_bytes=0
if [[ -r $sysfs/hpage_pmd_size ]]; then
  read -r pmd_bytes <"$sysfs/hpage_pmd_size" || pmd_bytes=0
fi
[[ $pmd_bytes =~ ^[0-9]+$ ]] || pmd_bytes=0

mem_kib=0
if [[ -r $meminfo ]]; then
  mem_kib=$(awk '$1 == "MemTotal:" { print $2; exit }' "$meminfo" 2>/dev/null || printf '0')
fi
[[ $mem_kib =~ ^[0-9]+$ ]] || mem_kib=0

write_sysfs "$sysfs/khugepaged/defrag" 0

if (( pmd_bytes > 0 && pmd_bytes <= 2097152 )); then
  write_sysfs "$sysfs/enabled" madvise
  exit 0
fi

write_sysfs "$sysfs/enabled" never

if (( pmd_bytes > 2097152 && mem_kib >= 20971520 )); then
  for f in "$sysfs"/hugepages-*kB/enabled; do
    [[ -e $f ]] || continue
    case ${f%/enabled} in
      */hugepages-2048kB|*/hugepages-64kB) write_sysfs "$f" madvise ;;
      */hugepages-32768kB)                 write_sysfs "$f" inherit ;;
      *)                                   write_sysfs "$f" never ;;
    esac
  done
else
  for f in "$sysfs"/hugepages-*kB/enabled; do
    [[ -e $f ]] || continue
    write_sysfs "$f" never
  done
fi
EOF

      write_root_file "${SYS_THP_SVC}" 0644 <<'EOF'
[Unit]
Description=Preview: select THP/mTHP policy from PMD size and system RAM
DefaultDependencies=no
After=local-fs.target systemd-tmpfiles-setup.service
Before=sysinit.target shutdown.target
ConditionPathExists=/sys/kernel/mm/transparent_hugepage/enabled

[Service]
Type=oneshot
ExecStart=/usr/local/bin/omarchy-tm-thp-apply
EOF

      write_root_file "${SYS_THP_DROPIN}" 0644 <<'EOF'
[Unit]
Wants=omarchy-tm-thp.service
EOF

      sudo systemctl daemon-reload
      if [ -e /sys/kernel/mm/transparent_hugepage/enabled ]; then
        sudo "${SYS_THP_BIN}" 2>/dev/null || true
        THP_VAL=$(cat /sys/kernel/mm/transparent_hugepage/enabled 2>/dev/null || printf 'unknown')
        THP_STATUS="active (${THP_VAL})"
      else
        THP_STATUS="installed (kernel lacks THP sysfs; ready for omarchy-pkgs#1396)"
      fi
    fi

    # Patch D: Ensure MGLRU is enabled when kernel supports CONFIG_LRU_GEN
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
    printf 'Note: sudo skipped/unavailable — installed rootless Task Manager v0.9 + user drop-ins only.\n' >&2
    IO_STATUS="skipped (no sudo)"
    NICE_STATUS="skipped (no sudo)"
    ZRAM_STATUS="skipped (no sudo)"
    THP_STATUS="skipped (no sudo)"
    MGLRU_STATUS="skipped (no sudo)"
  fi
fi

# Restart or reload Omarchy shell so the v0.9 plugin + governor start live.
if command -v omarchy-restart-shell >/dev/null 2>&1; then
  omarchy-restart-shell >/dev/null 2>&1 || true
elif command -v omarchy-shell >/dev/null 2>&1; then
  omarchy-shell shell reloadPlugins >/dev/null 2>&1 || true
fi

printf '\n=== Omarchy Task Manager v0.9 (dev) ready ===\n'
printf '  Plugin : %s (dev @ %s)\n' "${ID}" "${DEV_SHA}"
printf '  Engine : %s\n' "${ENGINE}"
printf '  +cpu   : active (%s)\n' "${USER_CPU_CONF}"
printf '  +io    : %s\n' "${IO_STATUS}"
printf '  +nice  : %s\n' "${NICE_STATUS}"
printf '  zram   : %s\n' "${ZRAM_STATUS}"
printf '  THP    : %s\n' "${THP_STATUS}"
printf '  MGLRU  : %s\n' "${MGLRU_STATUS}"
if [ "$REBOOT_NOTE" -eq 1 ]; then
  printf '\nTip: reboot once so zram0 picks up lzo-rle+zstd and user@.service activates Delegate=io + LimitNICE=20.\n'
fi
printf 'Revert OS patches anytime:\n'
printf '  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --revert\n'
