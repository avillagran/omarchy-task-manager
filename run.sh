#!/bin/sh
# Omarchy Task Manager — direct rootless one-liner installer/updater.
# Installs (or updates) Task Manager from main, places it on the Omarchy bar,
# and adds the user-space cgroup drop-in for persistent +cpu App Nap weights.
set -eu

ID="io.github.avillagran.omarchy-task-manager"
REPO="https://github.com/avillagran/omarchy-task-manager"
PLUGINS_DIR="${HOME}/.config/omarchy/plugins"
PLUGIN_PATH="${PLUGINS_DIR}/${ID}"
DROPIN_DIR="${HOME}/.config/systemd/user/app-.scope.d"
DROPIN_FILE="${DROPIN_DIR}/10-omarchy-cpu.conf"

if ! command -v omarchy >/dev/null 2>&1; then
  printf 'omarchy-task-manager: "omarchy" command not found — this installer is for Omarchy.\n' >&2
  exit 1
fi

if [ -d "${PLUGIN_PATH}/.git" ]; then
  omarchy plugin update "${ID}" --yes
  omarchy plugin enable "${ID}" >/dev/null 2>&1 || true
elif [ -e "${PLUGIN_PATH}" ] || [ -L "${PLUGIN_PATH}" ]; then
  omarchy plugin remove "${ID}" --yes
  omarchy plugin add "${REPO}" --enable --yes
else
  omarchy plugin add "${REPO}" --enable --yes
fi

omarchy bar put "${ID}" --section right

mkdir -p "${DROPIN_DIR}"
TMP_DROPIN="${DROPIN_FILE}.tmp.$$"
trap 'rm -f "${TMP_DROPIN}"' EXIT
printf '[Scope]\nCPUWeight=100\n' > "${TMP_DROPIN}"
mv -f "${TMP_DROPIN}" "${DROPIN_FILE}"
trap - EXIT

if command -v systemctl >/dev/null 2>&1; then
  systemctl --user daemon-reload
fi

printf 'Done: Omarchy Task Manager is installed, on the bar, and +cpu App Nap drop-in is active.\n'
