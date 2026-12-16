#!/bin/bash
# Inspect, apply, clean up, or revert Task Manager's optional system drop-ins
# from inside the plugin — zero curl|sh at runtime, zero silent writes, 100% reversible.
#
#   task-manager-os-setup.sh status   # read-only JSON status (no sudo)
#   task-manager-os-setup.sh apply    # installs only upstream-merged drop-ins (+cpu, +nice)
#   task-manager-os-setup.sh cleanup  # removes retired v0.9.x legacy patch files only
#   task-manager-os-setup.sh revert   # removes all Task Manager drop-ins + legacy files
#
# All files use *-omarchy-tm-* names so they never conflict with pacman when
# the upstream Omarchy releases shipping #22607 (+cpu) and #23096 (+nice) land.
set -euo pipefail

action="${1:-}"
case "$action" in
  status | apply | cleanup | revert) ;;
  *) echo "usage: $0 <status|apply|cleanup|revert>" >&2; exit 2 ;;
esac

LANG_ID="${LANGUAGE:-${LANG:-en}}"
LANG_ID="${LANG_ID%%[:._]*}"
# say <en> <es> <pt> <fr> <de>
say() {
  case "$LANG_ID" in
    es) printf '%s\n' "$2" ;;
    pt) printf '%s\n' "$3" ;;
    fr) printf '%s\n' "$4" ;;
    de) printf '%s\n' "$5" ;;
    *)  printf '%s\n' "$1" ;;
  esac
}

SYS_ROOT="${TM_OS_SYS_ROOT:-}"
PROC_LIMITS="${TM_OS_PROC_LIMITS:-/proc/self/limits}"

USER_SCOPE_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/app-.scope.d"
USER_CPU_CONF="${USER_SCOPE_DIR}/10-omarchy-tm-cpu.conf"
LEGACY_USER_CPU_CONF="${USER_SCOPE_DIR}/10-omarchy-cpu.conf"

# Upstream-merged drop-in paths (#22607 +cpu, #23096 +nice)
UPSTREAM_USER_CPU_ETC="${SYS_ROOT}/etc/systemd/user/app-.scope.d/10-omarchy.conf"
UPSTREAM_USER_CPU_LIB="${SYS_ROOT}/usr/lib/systemd/user/app-.scope.d/10-omarchy.conf"
UPSTREAM_USER_CPU_LEGACY="${SYS_ROOT}/usr/lib/systemd/user/app-.scope.d/10-omarchy-cpu.conf"
UPSTREAM_SYS_NICE_ETC="${SYS_ROOT}/etc/systemd/system/user@.service.d/28-omarchy-nice.conf"
UPSTREAM_SYS_NICE_LIB="${SYS_ROOT}/usr/lib/systemd/system/user@.service.d/28-omarchy-nice.conf"

# Active Task Manager backport drop-ins (only for installs predating #22607 / #23096)
SYS_NICE_CONF="${SYS_ROOT}/etc/systemd/system/user@.service.d/28-omarchy-tm-nice.conf"

# Retired v0.9.x legacy patch files — NEVER installed anymore; kept ONLY for
# detection (legacy_count) and clean removal via `cleanup` / `revert`.
LEGACY_USER_IO_CONF="${USER_SCOPE_DIR}/20-omarchy-tm-io.conf"
LEGACY_USER_IO_OLD="${USER_SCOPE_DIR}/20-omarchy-io.conf"
LEGACY_SYS_IO_CONF="${SYS_ROOT}/etc/systemd/system/user@.service.d/26-omarchy-tm-io.conf"
LEGACY_SYS_ZRAM_CONF="${SYS_ROOT}/etc/systemd/zram-generator.conf.d/92-omarchy-tm-recomp.conf"
LEGACY_SYS_ZRAM_BIN="${SYS_ROOT}/usr/local/bin/omarchy-tm-zram-recompress"
LEGACY_SYS_ZRAM_SVC="${SYS_ROOT}/etc/systemd/system/omarchy-tm-zram-recompress.service"
LEGACY_SYS_ZRAM_TMR="${SYS_ROOT}/etc/systemd/system/omarchy-tm-zram-recompress.timer"
LEGACY_SYS_ZRAM_WANT="${SYS_ROOT}/etc/systemd/system/timers.target.wants/omarchy-tm-zram-recompress.timer"
LEGACY_SYS_THP_BIN="${SYS_ROOT}/usr/local/bin/omarchy-tm-thp-apply"
LEGACY_SYS_THP_SVC="${SYS_ROOT}/etc/systemd/system/omarchy-tm-thp.service"
LEGACY_SYS_THP_DROPIN="${SYS_ROOT}/etc/systemd/system/sysinit.target.d/omarchy-tm-thp.conf"
LEGACY_SYS_MGLRU_CONF="${SYS_ROOT}/etc/tmpfiles.d/99-omarchy-tm-mglru.conf"

LEGACY_USER_FILES=(
  "$LEGACY_USER_IO_CONF"
  "$LEGACY_USER_IO_OLD"
)

LEGACY_SYS_FILES=(
  "$LEGACY_SYS_IO_CONF"
  "$LEGACY_SYS_ZRAM_CONF"
  "$LEGACY_SYS_ZRAM_BIN"
  "$LEGACY_SYS_ZRAM_SVC"
  "$LEGACY_SYS_ZRAM_TMR"
  "$LEGACY_SYS_ZRAM_WANT"
  "$LEGACY_SYS_THP_BIN"
  "$LEGACY_SYS_THP_SVC"
  "$LEGACY_SYS_THP_DROPIN"
  "$LEGACY_SYS_MGLRU_CONF"
)

detect_status() {
  # 1. +cpu user drop-in (rootless; merged upstream in omacom/omarchy#22607)
  local upstream_cpu=0
  for cf in "$UPSTREAM_USER_CPU_ETC" "$UPSTREAM_USER_CPU_LIB" "$UPSTREAM_USER_CPU_LEGACY"; do
    if [[ -f $cf ]] && grep -Eq '^[[:space:]]*CPUWeight=' "$cf" 2>/dev/null; then
      upstream_cpu=1
      break
    fi
  done
  if (( upstream_cpu )) || [[ -f $USER_CPU_CONF || -f $LEGACY_USER_CPU_CONF ]]; then
    ST_CPU="active"
  else
    ST_CPU="missing"
  fi

  # 2. LimitNICE=20 on user@.service (merged upstream in omacom/omarchy#23096)
  local nice_live=0
  if [[ -r $PROC_LIMITS ]]; then
    local nice_hard
    nice_hard=$(awk '/^Max nice priority/ { print $(NF); exit }' "$PROC_LIMITS" 2>/dev/null || printf '0')
    if [[ $nice_hard =~ ^[0-9]+$ ]] && (( nice_hard >= 20 )); then
      nice_live=1
    fi
  fi
  if (( nice_live )); then
    ST_NICE="active"
  elif [[ -f $UPSTREAM_SYS_NICE_ETC || -f $UPSTREAM_SYS_NICE_LIB || -f $SYS_NICE_CONF ]]; then
    ST_NICE="installed"
  else
    ST_NICE="missing"
  fi

  MISSING_COUNT=0
  for s in "$ST_CPU" "$ST_NICE"; do
    [[ $s == "missing" ]] && MISSING_COUNT=$((MISSING_COUNT + 1))
  done

  LEGACY_COUNT=0
  for f in "${LEGACY_USER_FILES[@]}" "${LEGACY_SYS_FILES[@]}"; do
    [[ -f $f || -L $f ]] && LEGACY_COUNT=$((LEGACY_COUNT + 1))
  done

  TM_INSTALLED_COUNT=$LEGACY_COUNT
  for f in "$USER_CPU_CONF" "$LEGACY_USER_CPU_CONF" "$SYS_NICE_CONF"; do
    [[ -f $f ]] && TM_INSTALLED_COUNT=$((TM_INSTALLED_COUNT + 1))
  done

  NEEDS_REBOOT=false
  if [[ $ST_NICE == "installed" ]]; then
    NEEDS_REBOOT=true
  fi
}

detect_status

if [[ $action == "status" ]]; then
  printf '{"cpu":"%s","nice":"%s","missing_count":%d,"tm_installed_count":%d,"legacy_count":%d,"needs_reboot":%s}\n' \
    "$ST_CPU" "$ST_NICE" "$MISSING_COUNT" "$TM_INSTALLED_COUNT" "$LEGACY_COUNT" "$NEEDS_REBOOT"
  exit 0
fi

confirm() {
  local prompt="$1"
  echo
  if command -v gum >/dev/null 2>&1; then
    gum confirm --default=true "$prompt"
  else
    local reply=""
    read -r -p "$prompt [Y/n] " reply
    [[ -z $reply || $reply =~ ^[YySsOoJj]$ ]]
  fi
}

write_user_file() {
  local dest="$1"
  mkdir -p "$(dirname "$dest")"
  local tmp="${dest}.tmp.$$"
  cat >"$tmp"
  chmod 0644 "$tmp"
  mv -f "$tmp" "$dest"
}

install_nice_dropin() {
  local dest="$1"
  sudo sh -eu -c '
    dest="$1"
    dir="$(dirname -- "$dest")"
    install -d -m 0755 -o root -g root "$dir"
    tmp="$(mktemp "$dir/.omarchy-tm-nice.XXXXXX")"
    trap '\''rm -f "$tmp"'\'' EXIT
    cat <<'\''EOF'\'' >"$tmp"
# Optional backport of upstream omacom/omarchy#23096: allow user session apps
# (Chromium/Electron) to lower background tabs to nice +5 and restore to nice 0.
[Service]
LimitNICE=20
EOF
    chmod 0644 "$tmp"
    chown root:root "$tmp"
    mv -f "$tmp" "$dest"
    trap - EXIT
  ' _ "$dest"
}

remove_legacy_files() {
  local had_sys=0
  rm -f "${LEGACY_USER_FILES[@]}"
  for f in "${LEGACY_SYS_FILES[@]}"; do
    [[ -f $f || -L $f ]] && had_sys=1
  done
  if (( had_sys )); then
    sudo systemctl disable --now omarchy-tm-zram-recompress.timer 2>/dev/null || true
    sudo systemctl stop omarchy-tm-zram-recompress.service 2>/dev/null || true
    sudo systemctl disable omarchy-tm-thp.service 2>/dev/null || true
    sudo rm -f "${LEGACY_SYS_FILES[@]}"
    sudo rm -rf "${SYS_ROOT}/run/omarchy-tm-zram-recompress" 2>/dev/null || true
    sudo systemctl daemon-reload 2>/dev/null || true
  fi
  if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload 2>/dev/null || true
  fi
  return 0
}

if [[ $action == "cleanup" ]]; then
  if (( LEGACY_COUNT == 0 )); then
    say "No retired v0.9.x patch files are installed." \
        "No hay archivos de parches retirados de v0.9.x instalados." \
        "Nenhum arquivo de patch aposentado da v0.9.x está instalado." \
        "Aucun fichier de correctif retiré de la v0.9.x n'est installé." \
        "Keine ausgemusterten v0.9.x-Patch-Dateien installiert."
    exit 0
  fi

  say "Task Manager — Remove retired v0.9.x patch files" \
      "Task Manager — Quitar archivos de parches retirados (v0.9.x)" \
      "Task Manager — Remover arquivos de patches aposentados (v0.9.x)" \
      "Task Manager — Supprimer les anciens correctifs retirés (v0.9.x)" \
      "Task Manager — Ausgemusterte v0.9.x-Patch-Dateien entfernen"
  echo
  for f in "${LEGACY_USER_FILES[@]}" "${LEGACY_SYS_FILES[@]}"; do
    [[ -f $f || -L $f ]] && printf '  - %s\n' "$f"
  done

  if ! confirm "$(say "Remove these retired files? (+cpu / +nice and the plugin stay installed)" \
                      "¿Quitar estos archivos retirados? (+cpu / +nice y el plugin siguen instalados)" \
                      "Remover estes arquivos aposentados? (+cpu / +nice e o plugin continuam instalados)" \
                      "Supprimer ces fichiers retirés ? (+cpu / +nice et le plugin restent installés)" \
                      "Diese ausgemusterten Dateien entfernen? (+cpu / +nice und das Plugin bleiben installiert)")"; then
    exit 0
  fi

  remove_legacy_files
  echo
  say "Done! Retired patch files were removed cleanly. Reboot once to return kernel/zram/io state fully to stock." \
      "¡Listo! Los parches retirados se eliminaron limpiamente. Reinicia una vez para volver completamente al estado stock." \
      "Pronto! Os patches aposentados foram removidos. Reinicie uma vez para retornar totalmente ao estado padrão." \
      "Terminé ! Les correctifs retirés ont été supprimés. Redémarrez une fois pour revenir entièrement à l'état d'origine." \
      "Fertig! Die ausgemusterten Patches wurden entfernt. Einmal neu starten, um den Standardzustand vollständig wiederherzustellen."
  exit 0
fi

if [[ $action == "revert" ]]; then
  if (( TM_INSTALLED_COUNT == 0 )); then
    say "No Task Manager system drop-in files are installed." \
        "No hay archivos de drop-ins del sistema de Task Manager instalados." \
        "Nenhum arquivo de drop-in do sistema do Task Manager está instalado." \
        "Aucun fichier drop-in système de Task Manager n'est installé." \
        "Keine System-Drop-in-Dateien von Task Manager installiert."
    exit 0
  fi

  say "Task Manager — Revert all Task Manager drop-ins" \
      "Task Manager — Revertir todos los drop-ins de Task Manager" \
      "Task Manager — Reverter todos os drop-ins do Task Manager" \
      "Task Manager — Annuler tous les drop-ins de Task Manager" \
      "Task Manager — Alle System-Drop-ins von Task Manager entfernen"
  echo
  for f in "$USER_CPU_CONF" "$LEGACY_USER_CPU_CONF" "$SYS_NICE_CONF" "${LEGACY_USER_FILES[@]}" "${LEGACY_SYS_FILES[@]}"; do
    [[ -f $f || -L $f ]] && printf '  - %s\n' "$f"
  done

  if ! confirm "$(say "Remove these files? (Task Manager plugin stays installed)" \
                      "¿Quitar estos archivos? (El plugin Task Manager sigue instalado)" \
                      "Remover estes arquivos? (O plugin Task Manager continua instalado)" \
                      "Supprimer ces fichiers ? (Le plugin Task Manager reste installé)" \
                      "Diese Dateien entfernen? (Das Task-Manager-Plugin bleibt installiert)")"; then
    exit 0
  fi

  rm -f "$USER_CPU_CONF" "$LEGACY_USER_CPU_CONF"
  remove_legacy_files
  if [[ -f $SYS_NICE_CONF ]]; then
    sudo rm -f "$SYS_NICE_CONF"
    sudo systemctl daemon-reload 2>/dev/null || true
  fi
  if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload 2>/dev/null || true
  fi
  echo
  if (( LEGACY_COUNT > 0 )); then
    say "Done: all Task Manager drop-ins and retired patch files were removed. Reboot once to return fully to stock." \
        "Listo: todos los drop-ins y archivos retirados de Task Manager se eliminaron. Reinicia una vez para volver al estado stock." \
        "Pronto: todos os drop-ins e arquivos aposentados foram removidos. Reinicie uma vez para voltar ao estado padrão." \
        "Terminé : tous les drop-ins et fichiers retirés ont été supprimés. Redémarrez une fois pour revenir à l'état d'origine." \
        "Fertig: alle Drop-ins und ausgemusterten Dateien wurden entfernt. Einmal neu starten für den Standardzustand."
  else
    say "Done: all Task Manager drop-ins were removed cleanly." \
        "Listo: todos los drop-ins de Task Manager se eliminaron limpiamente." \
        "Pronto: todos os drop-ins do Task Manager foram removidos." \
        "Terminé : tous les drop-ins de Task Manager ont été supprimés." \
        "Fertig: alle System-Drop-ins von Task Manager wurden sauber entfernt."
  fi
  exit 0
fi

# === action == "apply" ======================================================
if (( MISSING_COUNT == 0 )); then
  say "All upstream-merged drop-ins (+cpu, +nice) are already active." \
      "Todos los drop-ins ya fusionados upstream (+cpu, +nice) ya están activos." \
      "Todos os drop-ins já mesclados upstream (+cpu, +nice) já estão ativos." \
      "Tous les drop-ins fusionnés en amont (+cpu, +nice) sont déjà actifs." \
      "Alle Upstream-Drop-ins (+cpu, +nice) sind bereits aktiv."
  exit 0
fi

say "Task Manager — Install upstream-merged drop-ins (100% reversible)" \
    "Task Manager — Instalar drop-ins fusionados upstream (100% reversibles)" \
    "Task Manager — Instalar drop-ins mesclados upstream (100% reversíveis)" \
    "Task Manager — Installer les drop-ins fusionnés en amont (100 % réversibles)" \
    "Task Manager — Upstream-Drop-ins installieren (100 % reversibel)"
echo

NEED_SUDO=0
if [[ $ST_CPU == "missing" ]]; then
  printf '  [user]  +cpu  : %s (CPUWeight=100, rootless — upstream #22607)\n' "$USER_CPU_CONF"
fi
if [[ $ST_NICE == "missing" ]]; then
  printf '  [sudo]  +nice : %s (LimitNICE=20, browser bg tab renicing — upstream #23096)\n' "$SYS_NICE_CONF"
  NEED_SUDO=1
fi

if ! confirm "$(say "Install these drop-ins now?" \
                    "¿Instalar estos drop-ins ahora?" \
                    "Instalar estes drop-ins agora?" \
                    "Installer ces drop-ins maintenant ?" \
                    "Diese Drop-ins jetzt installieren?")"; then
  exit 0
fi

REBOOT_NOTE=0

if [[ $ST_CPU == "missing" ]]; then
  write_user_file "$USER_CPU_CONF" <<'EOF'
# Optional backport of upstream omacom/omarchy#22607: enables the cgroup v2 CPU
# controller on desktop app scopes so Focus Boost can weight the active app.
[Scope]
CPUWeight=100
EOF
  printf '  +cpu  : installed\n'
fi

if command -v systemctl >/dev/null 2>&1; then
  systemctl --user daemon-reload 2>/dev/null || true
fi

if (( NEED_SUDO )); then
  echo
  sudo -v

  if [[ $ST_NICE == "missing" ]]; then
    install_nice_dropin "$SYS_NICE_CONF"
    sudo systemctl daemon-reload 2>/dev/null || true
    printf '  +nice : installed (activates on next login)\n'
    REBOOT_NOTE=1
  fi
fi

echo
if (( REBOOT_NOTE )); then
  say "Done! Log out and back in (or reboot) once so +nice (LimitNICE=20) activates." \
      "¡Listo! Cierra sesión y vuelve a entrar (o reinicia) una vez para activar +nice (LimitNICE=20)." \
      "Pronto! Encerre a sessão e entre novamente (ou reinicie) uma vez para ativar +nice (LimitNICE=20)." \
      "Terminé ! Déconnectez-vous puis reconnectez-vous (ou redémarrez) une fois pour activer +nice (LimitNICE=20)." \
      "Fertig! Einmal ab- und wieder anmelden (oder neu starten), damit +nice (LimitNICE=20) aktiv wird."
else
  say "Done! All selected drop-ins are active." \
      "¡Listo! Todos los drop-ins seleccionados ya están activos." \
      "Pronto! Todos os drop-ins selecionados já estão ativos." \
      "Terminé ! Tous les drop-ins sélectionnés sont actifs." \
      "Fertig! Alle ausgewählten Drop-ins sind aktiv."
fi
