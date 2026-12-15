#!/bin/sh
# Omarchy Task Manager v0.9.4 (dev) + merged upstream Omarchy drop-ins one-liner.
#
# Installs/updates Task Manager v0.9.4 from the `dev` branch, builds the Rust
# release engine (when cargo is present), places it on the Omarchy bar, and
# backports ONLY the merged upstream Omarchy drop-ins if missing on older
# Omarchy installs:
#   - omacom/omarchy#22607 (MERGED): +cpu controller on desktop app scopes
#   - omacom/omarchy#23096 (MERGED): user@.service LimitNICE=20 (bg tab nice)
#
# Rejected/closed upstream PRs (#22833, #22832, #22929) are NOT installed here.
# Optional reversible Lab patches remain opt-in inside Settings -> Lab.
# `--revert` cleanly removes both current and any legacy *-omarchy-tm-* files.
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
USER_CPU_CONF="${USER_SCOPE_DIR}/10-omarchy-tm-cpu.conf"
LEGACY_CPU_CONF="${USER_SCOPE_DIR}/10-omarchy-cpu.conf"
LEGACY_IO_CONF="${USER_SCOPE_DIR}/20-omarchy-io.conf"
USER_IO_TM_CONF="${USER_SCOPE_DIR}/20-omarchy-tm-io.conf"

UPSTREAM_CPU_CONF="/etc/systemd/user/app-.scope.d/10-omarchy.conf"
UPSTREAM_NICE_CONF="/etc/systemd/system/user@.service.d/28-omarchy-nice.conf"
SYS_NICE_CONF="/etc/systemd/system/user@.service.d/28-omarchy-tm-nice.conf"

# Legacy system files from earlier dev.sh versions (removed cleanly on --revert)
LEGACY_SYS_IO="/etc/systemd/system/user@.service.d/26-omarchy-tm-io.conf"
LEGACY_SYS_ZRAM="/etc/systemd/zram-generator.conf.d/92-omarchy-tm-recomp.conf"
LEGACY_SYS_ZRAM_BIN="/usr/local/bin/omarchy-tm-zram-recompress"
LEGACY_SYS_ZRAM_SVC="/etc/systemd/system/omarchy-tm-zram-recompress.service"
LEGACY_SYS_ZRAM_TMR="/etc/systemd/system/omarchy-tm-zram-recompress.timer"
LEGACY_SYS_THP_BIN="/usr/local/bin/omarchy-tm-thp-apply"
LEGACY_SYS_THP_SVC="/etc/systemd/system/omarchy-tm-thp.service"
LEGACY_SYS_THP_DROPIN="/etc/systemd/system/sysinit.target.d/omarchy-tm-thp.conf"
LEGACY_SYS_MGLRU="/etc/tmpfiles.d/99-omarchy-tm-mglru.conf"

MODE="install"
ROOTLESS=0

for arg in "$@"; do
  case "$arg" in
    --rootless) ROOTLESS=1 ;;
    --revert)   MODE="revert" ;;
    -h|--help)
      sed -n '2,18p' "$0" 2>/dev/null || printf 'Usage: dev.sh [--rootless | --revert]\n'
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
      printf '\nRemoving Task Manager OS drop-ins requires sudo.\n'
    else
      printf '\nBackporting upstream LimitNICE=20 (#23096) requires sudo.\n'
    fi
    sudo -v </dev/tty && return 0
  fi
  return 1
}

if [ "$MODE" = "revert" ]; then
  printf 'Reverting Task Manager OS drop-ins (current + legacy)...\n'
  rm -f "${USER_CPU_CONF}" "${LEGACY_CPU_CONF}" "${LEGACY_IO_CONF}" "${USER_IO_TM_CONF}"
  if acquire_sudo; then
    sudo systemctl disable --now omarchy-tm-zram-recompress.timer 2>/dev/null || true
    sudo systemctl disable omarchy-tm-thp.service 2>/dev/null || true
    sudo rm -f \
      "${SYS_NICE_CONF}" \
      "${LEGACY_SYS_IO}" \
      "${LEGACY_SYS_ZRAM}" \
      "${LEGACY_SYS_ZRAM_BIN}" \
      "${LEGACY_SYS_ZRAM_SVC}" \
      "${LEGACY_SYS_ZRAM_TMR}" \
      "${LEGACY_SYS_THP_BIN}" \
      "${LEGACY_SYS_THP_SVC}" \
      "${LEGACY_SYS_THP_DROPIN}" \
      "${LEGACY_SYS_MGLRU}"
    sudo systemctl daemon-reload 2>/dev/null || true
  else
    printf 'Warning: sudo unavailable; skipped removing /etc files.\n' >&2
  fi
  if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload 2>/dev/null || true
  fi
  printf 'Done: OS drop-ins removed. (Task Manager plugin itself was left intact.)\n'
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

printf '==> 1/4 Installing / updating Task Manager v0.9.4 (dev branch)...\n'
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
  printf '==> 2/4 Building Rust v0.9.4 engine (release)...\n'
  if "${PLUGIN_PATH}/bin/task-manager-build.sh"; then
    ENGINE="rust"
  else
    printf 'Warning: Rust build failed; falling back to Python light engine.\n' >&2
  fi
else
  printf '==> 2/4 cargo not found — using built-in Python v0.9.4 engine (100%% parity).\n'
fi

printf '==> 3/4 Checking merged +cpu drop-in (#22607)...\n'
if [ -f "${UPSTREAM_CPU_CONF}" ] && grep -Eq '^[[:space:]]*CPUWeight=' "${UPSTREAM_CPU_CONF}" 2>/dev/null; then
  rm -f "${LEGACY_CPU_CONF}" "${USER_CPU_CONF}"
  CPU_STATUS="upstream active (${UPSTREAM_CPU_CONF})"
else
  write_user_file "${USER_CPU_CONF}" <<'EOF'
[Scope]
CPUWeight=100
EOF
  rm -f "${LEGACY_CPU_CONF}"
  CPU_STATUS="active (${USER_CPU_CONF})"
fi

if command -v systemctl >/dev/null 2>&1; then
  systemctl --user daemon-reload 2>/dev/null || true
fi

NICE_STATUS="skipped (--rootless)"
REBOOT_NOTE=0

if [ "$ROOTLESS" -eq 0 ]; then
  printf '==> 4/4 Checking merged LimitNICE=20 drop-in (#23096)...\n'
  if [ -f "${UPSTREAM_NICE_CONF}" ]; then
    NICE_STATUS="upstream active (${UPSTREAM_NICE_CONF})"
  elif acquire_sudo; then
    write_root_file "${SYS_NICE_CONF}" 0644 <<'EOF'
# Backport of merged omacom/omarchy#23096 (reversible via dev.sh --revert).
[Service]
LimitNICE=20
EOF
    sudo systemctl daemon-reload 2>/dev/null || true
    NICE_STATUS="installed (activates on next login/reboot)"
    REBOOT_NOTE=1
  else
    printf 'Note: sudo skipped/unavailable — installed rootless Task Manager v0.9.4 only.\n' >&2
    NICE_STATUS="skipped (no sudo)"
  fi
fi

if command -v omarchy-restart-shell >/dev/null 2>&1; then
  omarchy-restart-shell >/dev/null 2>&1 || true
elif command -v omarchy-shell >/dev/null 2>&1; then
  omarchy-shell shell reloadPlugins >/dev/null 2>&1 || true
fi

printf '\n=== Omarchy Task Manager v0.9.4 (dev) ready ===\n'
printf '  Plugin : %s (dev @ %s)\n' "${ID}" "${DEV_SHA}"
printf '  Engine : %s\n' "${ENGINE}"
printf '  +cpu   : %s\n' "${CPU_STATUS}"
printf '  +nice  : %s\n' "${NICE_STATUS}"
if [ "$REBOOT_NOTE" -eq 1 ]; then
  printf '\nTip: reboot or re-login once so user@.service activates LimitNICE=20.\n'
fi
printf 'Revert drop-ins anytime:\n'
printf '  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh -s -- --revert\n'
