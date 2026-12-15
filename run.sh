#!/bin/sh
# Omarchy Task Manager v0.9.5 — direct rootless one-liner installer/updater.
# Installs (or updates) Task Manager v0.9.5 from main, compiles the Rust release
# engine when cargo is available, places it on the Omarchy bar, ensures the
# rootless +cpu App Nap drop-in (when not already shipped upstream), and reloads
# the Omarchy shell.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/run.sh | sh
set -eu

ID="io.github.avillagran.omarchy-task-manager"
REPO="https://github.com/avillagran/omarchy-task-manager"
PLUGINS_DIR="${HOME}/.config/omarchy/plugins"
PLUGIN_PATH="${PLUGINS_DIR}/${ID}"
DROPIN_DIR="${HOME}/.config/systemd/user/app-.scope.d"
DROPIN_FILE="${DROPIN_DIR}/10-omarchy-tm-cpu.conf"
LEGACY_DROPIN="${DROPIN_DIR}/10-omarchy-cpu.conf"
UPSTREAM_CPU_CONF="/etc/systemd/user/app-.scope.d/10-omarchy.conf"

for arg in "$@"; do
  case "$arg" in
    -h|--help)
      sed -n '2,9p' "$0" 2>/dev/null || printf 'Usage: run.sh\n'
      exit 0
      ;;
    *)
      printf 'Unknown option: %s\n' "$arg" >&2
      exit 2
      ;;
  esac
done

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

printf '==> 1/3 Installing / updating Task Manager v0.9.5 (main)...\n'
if [ -L "${PLUGIN_PATH}" ]; then
  if [ -d "${PLUGIN_PATH}/.git" ]; then
    if git -C "${PLUGIN_PATH}" diff --quiet && git -C "${PLUGIN_PATH}" diff --cached --quiet; then
      git -C "${PLUGIN_PATH}" pull --ff-only || true
    else
      printf 'Note: %s is a symlink with local edits; skipping git pull.\n' "${PLUGIN_PATH}" >&2
    fi
  fi
  omarchy plugin enable "${ID}" >/dev/null 2>&1 || true
elif [ -d "${PLUGIN_PATH}/.git" ]; then
  omarchy plugin update "${ID}" --yes
  omarchy plugin enable "${ID}" >/dev/null 2>&1 || true
elif [ -e "${PLUGIN_PATH}" ]; then
  omarchy plugin remove "${ID}" --yes
  omarchy plugin add "${REPO}" --enable --yes
else
  omarchy plugin add "${REPO}" --enable --yes
fi

SHA=$(git -C "${PLUGIN_PATH}" rev-parse --short HEAD 2>/dev/null || printf 'unknown')
omarchy bar put "${ID}" --section right

ENGINE="python-light"
if command -v cargo >/dev/null 2>&1 && [ -x "${PLUGIN_PATH}/bin/task-manager-build.sh" ]; then
  printf '==> 2/3 Building Rust v0.9.5 engine (release)...\n'
  if "${PLUGIN_PATH}/bin/task-manager-build.sh"; then
    ENGINE="rust"
  else
    printf 'Warning: Rust build failed; falling back to Python light engine.\n' >&2
  fi
else
  printf '==> 2/3 cargo not found — using built-in Python v0.9.5 engine (100%% parity).\n'
fi

printf '==> 3/3 Checking +cpu App Nap drop-in and reloading shell...\n'
if [ -f "${UPSTREAM_CPU_CONF}" ] && grep -Eq '^[[:space:]]*CPUWeight=' "${UPSTREAM_CPU_CONF}" 2>/dev/null; then
  rm -f "${LEGACY_DROPIN}" "${DROPIN_FILE}"
  CPU_STATUS="upstream active (${UPSTREAM_CPU_CONF})"
else
  mkdir -p "${DROPIN_DIR}"
  TMP_DROPIN="${DROPIN_FILE}.tmp.$$"
  trap 'rm -f "${TMP_DROPIN}"' EXIT
  printf '[Scope]\nCPUWeight=100\n' > "${TMP_DROPIN}"
  mv -f "${TMP_DROPIN}" "${DROPIN_FILE}"
  trap - EXIT
  rm -f "${LEGACY_DROPIN}"
  CPU_STATUS="active (${DROPIN_FILE})"
fi

if command -v systemctl >/dev/null 2>&1; then
  systemctl --user daemon-reload 2>/dev/null || true
fi

if command -v omarchy-restart-shell >/dev/null 2>&1; then
  omarchy-restart-shell >/dev/null 2>&1 || true
elif command -v omarchy-shell >/dev/null 2>&1; then
  omarchy-shell shell reloadPlugins >/dev/null 2>&1 || true
fi

printf '\n=== Omarchy Task Manager v0.9.5 ready (rootless) ===\n'
printf '  Plugin : %s (main @ %s)\n' "${ID}" "${SHA}"
printf '  Engine : %s\n' "${ENGINE}"
printf '  +cpu   : %s\n' "${CPU_STATUS}"
printf '\nOn older Omarchy installs missing upstream LimitNICE=20 (#23096), run:\n'
printf '  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh\n'
