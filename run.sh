#!/bin/sh
# Omarchy Task Manager v0.9 — direct rootless one-liner installer/updater.
# Installs (or updates) Task Manager from main, compiles the Rust engine when
# cargo is available, places it on the Omarchy bar, adds the user-space +cpu
# App Nap drop-in, and reloads the Omarchy shell.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/run.sh | sh
set -eu

ID="io.github.avillagran.omarchy-task-manager"
REPO="https://github.com/avillagran/omarchy-task-manager"
PLUGINS_DIR="${HOME}/.config/omarchy/plugins"
PLUGIN_PATH="${PLUGINS_DIR}/${ID}"
DROPIN_DIR="${HOME}/.config/systemd/user/app-.scope.d"
DROPIN_FILE="${DROPIN_DIR}/10-omarchy-cpu.conf"

for arg in "$@"; do
  case "$arg" in
    -h|--help)
      sed -n '2,8p' "$0" 2>/dev/null || printf 'Usage: run.sh\n'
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

printf '==> 1/3 Installing / updating Task Manager v0.9 (main)...\n'
if [ -L "${PLUGIN_PATH}" ]; then
  # Developer symlink checkout: fast-forward if clean without breaking the link.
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
  printf '==> 2/3 Building Rust v0.9 engine (release)...\n'
  if "${PLUGIN_PATH}/bin/task-manager-build.sh"; then
    ENGINE="rust"
  else
    printf 'Warning: Rust build failed; falling back to Python light engine.\n' >&2
  fi
else
  printf '==> 2/3 cargo not found — using built-in Python v0.9 engine (100%% parity).\n'
fi

printf '==> 3/3 Enabling persistent +cpu App Nap drop-in and reloading shell...\n'
mkdir -p "${DROPIN_DIR}"
TMP_DROPIN="${DROPIN_FILE}.tmp.$$"
trap 'rm -f "${TMP_DROPIN}"' EXIT
printf '[Scope]\nCPUWeight=100\n' > "${TMP_DROPIN}"
mv -f "${TMP_DROPIN}" "${DROPIN_FILE}"
trap - EXIT

if command -v systemctl >/dev/null 2>&1; then
  systemctl --user daemon-reload 2>/dev/null || true
fi

if command -v omarchy-restart-shell >/dev/null 2>&1; then
  omarchy-restart-shell >/dev/null 2>&1 || true
elif command -v omarchy-shell >/dev/null 2>&1; then
  omarchy-shell shell reloadPlugins >/dev/null 2>&1 || true
fi

printf '\n=== Omarchy Task Manager v0.9 ready (rootless) ===\n'
printf '  Plugin : %s (main @ %s)\n' "${ID}" "${SHA}"
printf '  Engine : %s\n' "${ENGINE}"
printf '  +cpu   : active (%s)\n' "${DROPIN_FILE}"
printf '\nWant the reversible OS preview patches too (Delegate=io, LimitNICE=20, two-tier zram, RAM-gated THP/mTHP)?\n'
printf '  curl -fsSL https://raw.githubusercontent.com/avillagran/omarchy-task-manager/install/dev.sh | sh\n'
