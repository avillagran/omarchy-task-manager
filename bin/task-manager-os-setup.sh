#!/bin/bash
# Inspect, apply, clean up, or revert Task Manager's optional system drop-ins
# from inside the plugin — zero curl|sh at runtime, zero silent writes, 100% reversible.
#
#   task-manager-os-setup.sh status   # read-only JSON status (no sudo)
#   task-manager-os-setup.sh apply    # installs only upstream-merged drop-ins (+cpu, +nice)
#   task-manager-os-setup.sh cleanup  # removes retired v0.9.x legacy patch files only
#   task-manager-os-setup.sh revert   # removes all Task Manager drop-ins + legacy files
#   task-manager-os-setup.sh zram-apply   # opt-in: two-tier zram (closed upstream #22832)
#   task-manager-os-setup.sh zram-remove  # removes the two-tier zram opt-in only
#   task-manager-os-setup.sh suspend      # stashes all active Task Manager patches (100% reversible)
#   task-manager-os-setup.sh restore      # restores all previously suspended patches verbatim
#
# `status` also reports the opt-ins whose upstream PRs were closed (Blur X-Ray
# #22644, two-tier zram #22832) and whether this machine would benefit.
#
# All files use *-omarchy-tm-* names so they never conflict with pacman when
# the upstream Omarchy releases shipping #22607 (+cpu) and #23096 (+nice) land.
set -euo pipefail

action="${1:-}"
case "$action" in
  status | apply | cleanup | revert | zram-apply | zram-remove | suspend | restore) ;;
  *) echo "usage: $0 <status|apply|cleanup|revert|zram-apply|zram-remove|suspend|restore>" >&2; exit 2 ;;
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

# Upstream-merged drop-in paths (#22607 +cpu, #23096 +nice, #23302 I/O scheduler)
UPSTREAM_USER_CPU_ETC="${SYS_ROOT}/etc/systemd/user/app-.scope.d/10-omarchy.conf"
UPSTREAM_USER_CPU_LIB="${SYS_ROOT}/usr/lib/systemd/user/app-.scope.d/10-omarchy.conf"
UPSTREAM_USER_CPU_LEGACY="${SYS_ROOT}/usr/lib/systemd/user/app-.scope.d/10-omarchy-cpu.conf"
UPSTREAM_SYS_NICE_ETC="${SYS_ROOT}/etc/systemd/system/user@.service.d/28-omarchy-nice.conf"
UPSTREAM_SYS_NICE_LIB="${SYS_ROOT}/usr/lib/systemd/system/user@.service.d/28-omarchy-nice.conf"
UPSTREAM_IO_SCHED_ETC="${SYS_ROOT}/etc/udev/rules.d/60-omarchy-io-scheduler.rules"
UPSTREAM_IO_SCHED_LIB="${SYS_ROOT}/usr/lib/udev/rules.d/60-omarchy-io-scheduler.rules"

# Active Task Manager backport drop-ins (only for installs predating #22607 / #23096 / #23302)
SYS_NICE_CONF="${SYS_ROOT}/etc/systemd/system/user@.service.d/28-omarchy-tm-nice.conf"
SYS_IO_SCHED_CONF="${SYS_ROOT}/etc/udev/rules.d/60-omarchy-tm-io-scheduler.rules"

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

# Opt-ins from upstream PRs that were closed (kept as user choices here).
# Two-tier zram (#22832): lzo-rle stays the hot path, zstd recompresses
# incompressible (huge) and cold (idle) pages in the background on AC power.
ZRAM_SYSFS="${TM_OS_ZRAM_SYSFS:-${SYS_ROOT}/sys/block/zram0}"
ZRAM_TIER_CONF="${SYS_ROOT}/etc/systemd/zram-generator.conf.d/93-omarchy-tm-zram-tier.conf"
ZRAM_TIER_BIN="${SYS_ROOT}/usr/local/bin/omarchy-tm-zram-tier"
ZRAM_TIER_SVC="${SYS_ROOT}/etc/systemd/system/omarchy-tm-zram-tier.service"
ZRAM_TIER_TMR="${SYS_ROOT}/etc/systemd/system/omarchy-tm-zram-tier.timer"
ZRAM_TIER_FILES=("$ZRAM_TIER_CONF" "$ZRAM_TIER_BIN" "$ZRAM_TIER_SVC" "$ZRAM_TIER_TMR")
# Blur X-Ray (#22644): a Hyprland module written by task-manager-configure.sh.
HYPR_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/hypr"
XRAY_MODULE="$HYPR_DIR/task-manager-blur-xray.lua"
USER_STASH_DIR="${TM_OS_USER_STASH:-${XDG_STATE_HOME:-$HOME/.local/state}/omarchy-task-manager/suspended-patches}"
SYS_STASH_DIR="${SYS_ROOT}/var/lib/omarchy-task-manager/suspended-patches"
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
CONFIGURE_SH="$SCRIPT_DIR/task-manager-configure.sh"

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
  UPSTREAM_CPU_IN_OMARCHY=$( (( upstream_cpu )) && echo true || echo false )
  if (( upstream_cpu )) || [[ -f $USER_CPU_CONF || -f $LEGACY_USER_CPU_CONF ]]; then
    ST_CPU="active"
  else
    ST_CPU="missing"
  fi

  # 2. LimitNICE=20 on user@.service (merged upstream in omacom/omarchy#23096)
  local upstream_nice=0
  if [[ -f $UPSTREAM_SYS_NICE_ETC || -f $UPSTREAM_SYS_NICE_LIB ]]; then
    upstream_nice=1
  fi
  UPSTREAM_NICE_IN_OMARCHY=$( (( upstream_nice )) && echo true || echo false )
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
  elif (( upstream_nice )) || [[ -f $SYS_NICE_CONF ]]; then
    ST_NICE="installed"
  else
    ST_NICE="missing"
  fi

  # 3. Scoped Kyber I/O scheduler udev rule (merged upstream in omacom/omarchy#23302)
  local upstream_io_sched=0
  for rf in "$UPSTREAM_IO_SCHED_ETC" "$UPSTREAM_IO_SCHED_LIB"; do
    if [[ -f $rf ]] && grep -q 'kyber' "$rf" 2>/dev/null && grep -q 'rotational' "$rf" 2>/dev/null; then
      upstream_io_sched=1
      break
    fi
  done
  UPSTREAM_IO_SCHED_IN_OMARCHY=$( (( upstream_io_sched )) && echo true || echo false )
  if (( upstream_io_sched )) || [[ -f $SYS_IO_SCHED_CONF ]]; then
    ST_IO_SCHED="active"
  else
    ST_IO_SCHED="missing"
  fi

  MISSING_COUNT=0
  for s in "$ST_CPU" "$ST_NICE" "$ST_IO_SCHED"; do
    [[ $s == "missing" ]] && MISSING_COUNT=$((MISSING_COUNT + 1))
  done

  LEGACY_COUNT=0
  for f in "${LEGACY_USER_FILES[@]}" "${LEGACY_SYS_FILES[@]}"; do
    [[ -f $f || -L $f ]] && LEGACY_COUNT=$((LEGACY_COUNT + 1))
  done

  # Local Task Manager backports that are now redundant because Omarchy ships
  # the official upstream drop-in natively.
  REDUNDANT_USER_FILES=()
  REDUNDANT_SYS_FILES=()
  if (( upstream_cpu )); then
    [[ -f $USER_CPU_CONF ]] && REDUNDANT_USER_FILES+=("$USER_CPU_CONF")
    [[ -f $LEGACY_USER_CPU_CONF ]] && REDUNDANT_USER_FILES+=("$LEGACY_USER_CPU_CONF")
  fi
  if (( upstream_nice )); then
    [[ -f $SYS_NICE_CONF ]] && REDUNDANT_SYS_FILES+=("$SYS_NICE_CONF")
  fi
  if (( upstream_io_sched )); then
    [[ -f $SYS_IO_SCHED_CONF ]] && REDUNDANT_SYS_FILES+=("$SYS_IO_SCHED_CONF")
  fi
  REDUNDANT_COUNT=$(( ${#REDUNDANT_USER_FILES[@]} + ${#REDUNDANT_SYS_FILES[@]} ))

  TM_INSTALLED_COUNT=$LEGACY_COUNT
  for f in "$USER_CPU_CONF" "$LEGACY_USER_CPU_CONF" "$SYS_NICE_CONF" "$SYS_IO_SCHED_CONF"; do
    [[ -f $f ]] && TM_INSTALLED_COUNT=$((TM_INSTALLED_COUNT + 1))
  done

  # 3. Two-tier zram (#22832, closed upstream)
  ZRAM_PRIMARY=""
  ZRAM_HAS_ZSTD=false
  if [[ -r $ZRAM_SYSFS/comp_algorithm ]]; then
    local algos
    algos=$(head -c 512 "$ZRAM_SYSFS/comp_algorithm" 2>/dev/null || true)
    if [[ $algos =~ \[([a-z0-9-]+)\] ]]; then
      ZRAM_PRIMARY="${BASH_REMATCH[1]}"
    fi
    [[ " ${algos//[\[\]]/} " == *" zstd "* ]] && ZRAM_HAS_ZSTD=true
  fi
  local zram_files=0
  for f in "${ZRAM_TIER_FILES[@]}"; do
    [[ -f $f ]] && zram_files=$((zram_files + 1))
  done
  if (( zram_files > 0 )); then
    if [[ -r $ZRAM_SYSFS/recomp_algorithm ]] && grep -Eq '^#[0-9]+:.*\[zstd\]' "$ZRAM_SYSFS/recomp_algorithm" 2>/dev/null; then
      ST_ZRAM="active"
    else
      ST_ZRAM="installed"
    fi
  elif [[ -f $LEGACY_SYS_ZRAM_CONF || -f $LEGACY_SYS_ZRAM_TMR ]]; then
    ST_ZRAM="legacy"  # the retired v0.9.x preview of this same tier
  elif [[ -z $ZRAM_PRIMARY || ! -e $ZRAM_SYSFS/recompress || ! -e $ZRAM_SYSFS/recomp_algorithm ]]; then
    ST_ZRAM="na"      # no zram0, or a kernel without CONFIG_ZRAM_MULTI_COMP
  else
    ST_ZRAM="missing"
  fi
  # Worth it only where the hot path is not zstd already (Omarchy uses zstd
  # at 8 GiB and below) and the kernel can recompress with zstd.
  ZRAM_SUGGEST=false
  if [[ $ST_ZRAM == "missing" && $ZRAM_PRIMARY != "zstd" && $ZRAM_HAS_ZSTD == true ]]; then
    ZRAM_SUGGEST=true
  fi

  # 4. Blur X-Ray (#22644, closed upstream)
  if [[ -f $XRAY_MODULE ]] && [[ -f $HYPR_DIR/hyprland.lua ]] &&
     grep -qxF -e 'require("hypr.task-manager-blur-xray")' -e 'require("task-manager-blur-xray")' "$HYPR_DIR/hyprland.lua" 2>/dev/null; then
    ST_XRAY="on"
  else
    ST_XRAY="off"
  fi
  # Suggested while blur is on (Glassy, or the user's own looknfeel) and
  # X-Ray is off: every translucent window re-blurs what is behind it.
  XRAY_SUGGEST=false
  if [[ $ST_XRAY == "off" ]] && command -v hyprctl >/dev/null 2>&1; then
    local blur xray
    blur=$(timeout 2 hyprctl getoption decoration:blur:enabled -j 2>/dev/null | grep -o '"int": *[0-9]*' | grep -o '[0-9]*$' || true)
    xray=$(timeout 2 hyprctl getoption decoration:blur:xray -j 2>/dev/null | grep -o '"int": *[0-9]*' | grep -o '[0-9]*$' || true)
    [[ $blur == 1 && $xray != 1 ]] && XRAY_SUGGEST=true
  fi

  for f in "${ZRAM_TIER_FILES[@]}"; do
    [[ -f $f ]] && TM_INSTALLED_COUNT=$((TM_INSTALLED_COUNT + 1))
  done

  SUSPENDED_COUNT=0
  if [[ -f $USER_STASH_DIR/manifest.user ]]; then
    local n_u
    n_u=$(grep -c '.' "$USER_STASH_DIR/manifest.user" 2>/dev/null || echo 0)
    SUSPENDED_COUNT=$((SUSPENDED_COUNT + n_u))
  fi
  if [[ -f $USER_STASH_DIR/xray.was_on ]]; then
    SUSPENDED_COUNT=$((SUSPENDED_COUNT + 1))
  fi
  if [[ -f $SYS_STASH_DIR/manifest.sys ]]; then
    local n_s
    n_s=$(grep -c '.' "$SYS_STASH_DIR/manifest.sys" 2>/dev/null || echo 0)
    SUSPENDED_COUNT=$((SUSPENDED_COUNT + n_s))
  fi

  NEEDS_REBOOT=false
  if [[ $ST_NICE == "installed" || $ST_ZRAM == "installed" ]]; then
    NEEDS_REBOOT=true
  fi
}

detect_status

if [[ $action == "status" ]]; then
  printf '{"cpu":"%s","nice":"%s","io_sched":"%s","missing_count":%d,"tm_installed_count":%d,"legacy_count":%d,"redundant_count":%d,"suspended_count":%d,"needs_reboot":%s,' \
    "$ST_CPU" "$ST_NICE" "$ST_IO_SCHED" "$MISSING_COUNT" "$TM_INSTALLED_COUNT" "$LEGACY_COUNT" "$REDUNDANT_COUNT" "$SUSPENDED_COUNT" "$NEEDS_REBOOT"
  printf '"upstream":{"cpu":{"pr":22607,"in_omarchy":%s},"nice":{"pr":23096,"in_omarchy":%s},"io_sched":{"pr":23302,"in_omarchy":%s}},' \
    "$UPSTREAM_CPU_IN_OMARCHY" "$UPSTREAM_NICE_IN_OMARCHY" "$UPSTREAM_IO_SCHED_IN_OMARCHY"
  printf '"closed":{"xray":{"pr":22644,"state":"%s","suggest":%s},"zram_tier":{"pr":22832,"state":"%s","suggest":%s,"primary":"%s"}}}\n' \
    "$ST_XRAY" "$XRAY_SUGGEST" "$ST_ZRAM" "$ZRAM_SUGGEST" "$ZRAM_PRIMARY"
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

write_root_file() {
  local dest="$1"
  local mode="$2"
  sudo sh -eu -c '
    dest="$1"
    mode="$2"
    dir="$(dirname -- "$dest")"
    install -d -m 0755 -o root -g root "$dir"
    tmp="$(mktemp "$dir/.omarchy-tm-os.XXXXXX")"
    trap '\''rm -f "$tmp"'\'' EXIT
    cat >"$tmp"
    chmod "$mode" "$tmp"
    chown root:root "$tmp"
    mv -f "$tmp" "$dest"
    trap - EXIT
  ' _ "$dest" "$mode"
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

# Only the zram part of the retired v0.9.x preview: the same tier under its
# old names. Migrated by zram-apply, removed by zram-remove.
LEGACY_ZRAM_FILES=("$LEGACY_SYS_ZRAM_CONF" "$LEGACY_SYS_ZRAM_BIN" "$LEGACY_SYS_ZRAM_SVC" "$LEGACY_SYS_ZRAM_TMR" "$LEGACY_SYS_ZRAM_WANT")
remove_legacy_zram() {
  local had=0
  for f in "${LEGACY_ZRAM_FILES[@]}"; do
    [[ -f $f || -L $f ]] && had=1
  done
  (( had )) || return 0
  sudo systemctl disable --now omarchy-tm-zram-recompress.timer 2>/dev/null || true
  sudo systemctl stop omarchy-tm-zram-recompress.service 2>/dev/null || true
  sudo rm -f "${LEGACY_ZRAM_FILES[@]}"
  sudo rm -rf "${SYS_ROOT}/run/omarchy-tm-zram-recompress" 2>/dev/null || true
  sudo systemctl daemon-reload 2>/dev/null || true
}

remove_zram_tier() {
  local had=0
  for f in "${ZRAM_TIER_FILES[@]}"; do
    [[ -f $f || -L $f ]] && had=1
  done
  (( had )) || return 0
  sudo systemctl disable --now omarchy-tm-zram-tier.timer 2>/dev/null || true
  sudo systemctl stop omarchy-tm-zram-tier.service 2>/dev/null || true
  sudo rm -f "${ZRAM_TIER_FILES[@]}"
  sudo rm -rf "${SYS_ROOT}/run/omarchy-tm-zram-tier" 2>/dev/null || true
  sudo systemctl daemon-reload 2>/dev/null || true
}

if [[ $action == "zram-remove" ]]; then
  if [[ $ST_ZRAM != "active" && $ST_ZRAM != "installed" && $ST_ZRAM != "legacy" ]]; then
    say "Two-tier zram is not installed. Nothing to do." \
        "zram de dos niveles no está instalado. No hay nada que hacer." \
        "zram de dois níveis não está instalado. Nada a fazer." \
        "Le zram à deux niveaux n'est pas installé. Rien à faire." \
        "Zweistufiges zram ist nicht installiert. Nichts zu tun."
    exit 0
  fi
  say "Task Manager — Remove two-tier zram (#22832)" \
      "Task Manager — Quitar zram de dos niveles (#22832)" \
      "Task Manager — Remover zram de dois níveis (#22832)" \
      "Task Manager — Retirer le zram à deux niveaux (#22832)" \
      "Task Manager — Zweistufiges zram entfernen (#22832)"
  echo
  for f in "${ZRAM_TIER_FILES[@]}" "${LEGACY_ZRAM_FILES[@]}"; do
    [[ -f $f || -L $f ]] && printf '  - %s\n' "$f"
  done
  if ! confirm "$(say "Remove these files?" "¿Quitar estos archivos?" "Remover estes arquivos?" \
                      "Supprimer ces fichiers ?" "Diese Dateien entfernen?")"; then
    exit 0
  fi
  sudo -v
  remove_zram_tier
  remove_legacy_zram
  echo
  say "Done. zram goes back to Omarchy's single algorithm at the next reboot." \
      "Listo. zram vuelve al algoritmo único de Omarchy en el próximo reinicio." \
      "Pronto. O zram volta ao algoritmo único do Omarchy no próximo reinício." \
      "Terminé. Le zram revient à l'algorithme unique d'Omarchy au prochain redémarrage." \
      "Fertig. zram nutzt nach dem nächsten Neustart wieder Omarchys einzelnen Algorithmus."
  exit 0
fi

if [[ $action == "zram-apply" ]]; then
  if [[ $ST_ZRAM == "active" || $ST_ZRAM == "installed" ]]; then
    say "Two-tier zram is already installed." "zram de dos niveles ya está instalado." \
        "zram de dois níveis já está instalado." "Le zram à deux niveaux est déjà installé." \
        "Zweistufiges zram ist bereits installiert."
    exit 0
  fi
  if [[ $ST_ZRAM == "na" ]]; then
    say "This kernel cannot recompress zram pages (no CONFIG_ZRAM_MULTI_COMP or no zram0). Nothing was changed." \
        "Este kernel no puede recomprimir páginas de zram (sin CONFIG_ZRAM_MULTI_COMP o sin zram0). No se cambió nada." \
        "Este kernel não consegue recomprimir páginas do zram (sem CONFIG_ZRAM_MULTI_COMP ou sem zram0). Nada foi alterado." \
        "Ce noyau ne peut pas recompresser les pages zram (pas de CONFIG_ZRAM_MULTI_COMP ou pas de zram0). Rien n'a été modifié." \
        "Dieser Kernel kann zram-Seiten nicht neu komprimieren (kein CONFIG_ZRAM_MULTI_COMP oder kein zram0). Nichts geändert."
    exit 1
  fi
  if [[ $ZRAM_PRIMARY == "zstd" || $ZRAM_HAS_ZSTD != true ]]; then
    say "zram already compresses with zstd here (or zstd is unavailable): there is nothing to gain. Nothing was changed." \
        "Aquí zram ya comprime con zstd (o zstd no está disponible): no hay nada que ganar. No se cambió nada." \
        "Aqui o zram já comprime com zstd (ou zstd não está disponível): não há nada a ganhar. Nada foi alterado." \
        "Ici le zram compresse déjà en zstd (ou zstd est indisponible) : rien à gagner. Rien n'a été modifié." \
        "zram komprimiert hier bereits mit zstd (oder zstd fehlt): nichts zu gewinnen. Nichts geändert."
    exit 0
  fi
  say "Task Manager — Two-tier zram (omacom/omarchy#22832, closed upstream)" \
      "Task Manager — zram de dos niveles (omacom/omarchy#22832, cerrado en upstream)" \
      "Task Manager — zram de dois níveis (omacom/omarchy#22832, fechado no upstream)" \
      "Task Manager — zram à deux niveaux (omacom/omarchy#22832, fermé en amont)" \
      "Task Manager — Zweistufiges zram (omacom/omarchy#22832, upstream geschlossen)"
  echo
  say "Swapping out stays on $ZRAM_PRIMARY (fast). Every 15 minutes, on AC power and at idle priority, pages $ZRAM_PRIMARY could not compress and pages untouched since the last run are recompressed with zstd, which packs them tighter. Omarchy's maintainers preferred a single algorithm, so this stays your choice." \
      "El swap sigue saliendo con $ZRAM_PRIMARY (rápido). Cada 15 minutos, con cargador y a prioridad ociosa, las páginas que $ZRAM_PRIMARY no pudo comprimir y las que nadie tocó desde la vez anterior se recomprimen con zstd, que las deja más chicas. Los mantenedores de Omarchy prefirieron un solo algoritmo, así que queda a tu elección." \
      "O swap continua saindo com $ZRAM_PRIMARY (rápido). A cada 15 minutos, na tomada e com prioridade ociosa, as páginas que $ZRAM_PRIMARY não comprimiu e as não tocadas desde a última vez são recomprimidas com zstd, que as deixa menores. Os mantenedores do Omarchy preferiram um único algoritmo, então fica a seu critério." \
      "Le swap sort toujours en $ZRAM_PRIMARY (rapide). Toutes les 15 minutes, sur secteur et en priorité inactive, les pages que $ZRAM_PRIMARY n'a pas pu compresser et celles inutilisées depuis le dernier passage sont recompressées en zstd, plus compact. Les mainteneurs d'Omarchy ont préféré un seul algorithme : c'est votre choix." \
      "Auslagern bleibt bei $ZRAM_PRIMARY (schnell). Alle 15 Minuten, am Netzteil und mit Leerlaufpriorität, werden Seiten, die $ZRAM_PRIMARY nicht komprimieren konnte, und seit dem letzten Lauf unberührte Seiten mit zstd dichter neu komprimiert. Omarchys Maintainer bevorzugen einen einzigen Algorithmus, daher bleibt es deine Wahl."
  echo
  for f in "${ZRAM_TIER_FILES[@]}"; do
    printf '  [sudo] %s\n' "$f"
  done
  if [[ $ST_ZRAM == "legacy" ]]; then
    say "  Replaces the older Task Manager preview of this tier:" \
        "  Reemplaza la versión preliminar anterior de este nivel del Task Manager:" \
        "  Substitui a prévia anterior deste nível do Task Manager:" \
        "  Remplace l'ancienne préversion de ce niveau du Task Manager :" \
        "  Ersetzt die ältere Task-Manager-Vorschau dieser Stufe:"
    for f in "${LEGACY_ZRAM_FILES[@]}"; do
      [[ -f $f || -L $f ]] && printf '  [sudo] - %s\n' "$f"
    done
  fi
  say "  Takes effect after a reboot. Remove it from the Lab tab at any time." \
      "  Se activa tras reiniciar. Se quita desde la pestaña Lab cuando quieras." \
      "  Vale após reiniciar. Remova pela aba Lab quando quiser." \
      "  Prend effet après un redémarrage. Retirable à tout moment depuis l'onglet Lab." \
      "  Wirkt nach einem Neustart. Jederzeit im Lab-Tab entfernbar."
  if ! confirm "$(say "Install it now?" "¿Instalarlo ahora?" "Instalar agora?" "L'installer maintenant ?" "Jetzt installieren?")"; then
    exit 0
  fi
  sudo -v
  remove_legacy_zram
  write_root_file "$ZRAM_TIER_CONF" 0644 <<'CONF'
# Task Manager opt-in (omacom/omarchy#22832, closed upstream): keep lzo-rle as
# the hot swap-out path and register zstd as zram's recompression algorithm.
# Remove it from the Task Manager Lab tab, or delete this file and reboot.
[zram0]
compression-algorithm = lzo-rle zstd
CONF
  write_root_file "$ZRAM_TIER_BIN" 0755 <<'HELPER'
#!/bin/bash
# Task Manager opt-in (omacom/omarchy#22832): recompress huge (incompressible
# for the primary algorithm) and cold idle zram pages with the registered
# secondary algorithm. The first run after boot only marks pages idle.
set -euo pipefail
sysfs=/sys/block/zram0
idle_stamp=/run/omarchy-tm-zram-tier/idle-armed
[[ -f $sysfs/recomp_algorithm && -e $sysfs/recompress ]] || exit 0
grep -Eq '^#[0-9]+:' "$sysfs/recomp_algorithm" 2>/dev/null || exit 0
read -r orig_data_size _ <"$sysfs/mm_stat" 2>/dev/null || orig_data_size=0
[[ $orig_data_size =~ ^[0-9]+$ ]] && (( orig_data_size > 0 )) || exit 0
write_sysfs() { printf '%s
' "$1" 2>/dev/null >"$2"; }
write_sysfs 'type=huge' "$sysfs/recompress" || exit 0
if [[ -e $sysfs/idle ]]; then
  if [[ -f $idle_stamp ]]; then
    write_sysfs 'type=idle' "$sysfs/recompress" || exit 0
  fi
  write_sysfs 'all' "$sysfs/idle" || exit 0
  : >"$idle_stamp"
fi
HELPER
  write_root_file "$ZRAM_TIER_SVC" 0644 <<'UNIT'
# Task Manager opt-in (omacom/omarchy#22832, closed upstream).
[Unit]
Description=Recompress huge and cold idle zram0 pages with zstd (Task Manager)
ConditionPathExists=/sys/block/zram0/recompress
ConditionACPower=true

[Service]
Type=oneshot
Nice=19
IOSchedulingClass=idle
CPUSchedulingPolicy=idle
RuntimeDirectory=omarchy-tm-zram-tier
RuntimeDirectoryPreserve=yes
ExecStart=/usr/local/bin/omarchy-tm-zram-tier
UNIT
  write_root_file "$ZRAM_TIER_TMR" 0644 <<'UNIT'
# Task Manager opt-in (omacom/omarchy#22832, closed upstream).
[Unit]
Description=Recompress cold zram0 pages with zstd every 15 minutes (Task Manager)
ConditionPathExists=/sys/block/zram0/recompress

[Timer]
OnStartupSec=15min
OnUnitActiveSec=15min
RandomizedDelaySec=2min
Persistent=false

[Install]
WantedBy=timers.target
UNIT
  sudo systemctl daemon-reload 2>/dev/null || true
  sudo systemctl enable omarchy-tm-zram-tier.timer 2>/dev/null || true
  echo
  say "Done! Reboot once: zram then registers zstd and the timer starts recompressing." \
      "¡Listo! Reinicia una vez: zram registra zstd y el temporizador empieza a recomprimir." \
      "Pronto! Reinicie uma vez: o zram registra o zstd e o timer começa a recomprimir." \
      "Terminé ! Redémarrez une fois : zram enregistre zstd et le minuteur commence à recompresser." \
      "Fertig! Einmal neu starten: zram registriert zstd und der Timer beginnt mit dem Neukomprimieren."
  exit 0
fi

if [[ $action == "cleanup" ]]; then
  local_cleanup_total=$(( LEGACY_COUNT + REDUNDANT_COUNT ))
  if (( local_cleanup_total == 0 )); then
    say "No retired or redundant Task Manager patch files are installed." \
        "No hay archivos de parches retirados ni redundantes de Task Manager instalados." \
        "Nenhum arquivo de patch aposentado ou redundante do Task Manager está instalado." \
        "Aucun fichier de correctif retiré ou redondant de Task Manager n'est installé." \
        "Keine ausgemusterten oder redundanten Task-Manager-Patch-Dateien installiert."
    exit 0
  fi

  say "Task Manager — Clean up retired & redundant patch files" \
      "Task Manager — Limpiar archivos de parches retirados y redundantes" \
      "Task Manager — Limpar arquivos de patches aposentados e redundantes" \
      "Task Manager — Nettoyer les correctifs retirés et redondants" \
      "Task Manager — Ausgemusterte & redundante Patch-Dateien bereinigen"
  echo
  for f in "${LEGACY_USER_FILES[@]}" "${LEGACY_SYS_FILES[@]}"; do
    [[ -f $f || -L $f ]] && printf '  - %s (retired)\n' "$f"
  done
  for f in "${REDUNDANT_USER_FILES[@]}" "${REDUNDANT_SYS_FILES[@]}"; do
    [[ -f $f || -L $f ]] && printf '  - %s (now built into Omarchy)\n' "$f"
  done

  if [[ ${TM_OS_NONINTERACTIVE:-0} != 1 ]]; then
    if ! confirm "$(say "Remove these Task Manager files? (Omarchy's built-in drop-ins and the plugin stay intact)" \
                        "¿Quitar estos archivos de Task Manager? (Los drop-ins oficiales de Omarchy y el plugin quedan intactos)" \
                        "Remover estes arquivos do Task Manager? (Os drop-ins oficiais do Omarchy e o plugin ficam intactos)" \
                        "Supprimer ces fichiers de Task Manager ? (Les drop-ins officiels d'Omarchy et le plugin restent intacts)" \
                        "Diese Task-Manager-Dateien entfernen? (Omarchys eigene Drop-ins und das Plugin bleiben intakt)")"; then
      exit 0
    fi
  fi

  if (( LEGACY_COUNT > 0 )); then
    remove_legacy_files
  fi
  if (( ${#REDUNDANT_USER_FILES[@]} > 0 )); then
    rm -f "${REDUNDANT_USER_FILES[@]}"
    if command -v systemctl >/dev/null 2>&1 && [[ -z $SYS_ROOT ]]; then
      systemctl --user daemon-reload 2>/dev/null || true
    fi
  fi
  if (( ${#REDUNDANT_SYS_FILES[@]} > 0 )); then
    if [[ -z $SYS_ROOT ]]; then
      sudo rm -f "${REDUNDANT_SYS_FILES[@]}"
      sudo systemctl daemon-reload 2>/dev/null || true
      sudo udevadm control --reload-rules 2>/dev/null || true
    else
      rm -f "${REDUNDANT_SYS_FILES[@]}"
    fi
  fi
  echo
  if (( LEGACY_COUNT > 0 )); then
    say "Done! Retired and redundant patch files were removed cleanly. Reboot once to return kernel/zram/io state fully to stock." \
        "¡Listo! Los parches retirados y redundantes se eliminaron limpiamente. Reinicia una vez para volver completamente al estado stock." \
        "Pronto! Os patches aposentados e redundantes foram removidos. Reinicie uma vez para retornar totalmente ao estado padrão." \
        "Terminé ! Les correctifs retirés et redondants ont été supprimés. Redémarrez une fois pour revenir entièrement à l'état d'origine." \
        "Fertig! Die ausgemusterten und redundanten Patches wurden entfernt. Einmal neu starten, um den Standardzustand vollständig wiederherzustellen."
  else
    say "Done! Redundant backport files were removed cleanly — Omarchy's built-in drop-ins remain active." \
        "¡Listo! Los archivos redundantes se eliminaron limpiamente — los drop-ins incluidos en Omarchy siguen activos." \
        "Pronto! Os arquivos redundantes foram removidos — os drop-ins incluídos no Omarchy continuam ativos." \
        "Terminé ! Les fichiers redondants ont été supprimés — les drop-ins inclus dans Omarchy restent actifs." \
        "Fertig! Redundante Backport-Dateien entfernt — Omarchys integrierte Drop-ins bleiben aktiv."
  fi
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
  for f in "$USER_CPU_CONF" "$LEGACY_USER_CPU_CONF" "$SYS_NICE_CONF" "$SYS_IO_SCHED_CONF" "${ZRAM_TIER_FILES[@]}" "${LEGACY_USER_FILES[@]}" "${LEGACY_SYS_FILES[@]}"; do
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
  remove_zram_tier
  remove_legacy_files
  if [[ -f $SYS_NICE_CONF || -f $SYS_IO_SCHED_CONF ]]; then
    sudo rm -f "$SYS_NICE_CONF" "$SYS_IO_SCHED_CONF"
    sudo systemctl daemon-reload 2>/dev/null || true
    sudo udevadm control --reload-rules 2>/dev/null || true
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

# === action == "suspend" (reversible stash of ALL Task Manager patches) =====
if [[ $action == "suspend" ]]; then
  ALL_USER_CANDS=("$USER_CPU_CONF" "$LEGACY_USER_CPU_CONF" "${LEGACY_USER_FILES[@]}")
  ALL_SYS_CANDS=("$SYS_NICE_CONF" "$SYS_IO_SCHED_CONF" "${ZRAM_TIER_FILES[@]}" "${LEGACY_SYS_FILES[@]}")
  FOUND_USER=()
  FOUND_SYS=()
  for f in "${ALL_USER_CANDS[@]}"; do
    [[ -f $f || -L $f ]] && FOUND_USER+=("$f")
  done
  for f in "${ALL_SYS_CANDS[@]}"; do
    [[ -f $f || -L $f ]] && FOUND_SYS+=("$f")
  done
  HAS_XRAY=0
  [[ $ST_XRAY == "on" ]] && HAS_XRAY=1

  TOTAL_FOUND=$(( ${#FOUND_USER[@]} + ${#FOUND_SYS[@]} + HAS_XRAY ))
  if (( TOTAL_FOUND == 0 )); then
    say "No active Task Manager OS/Hyprland patches to suspend." \
        "No hay parches activos de Task Manager en el sistema/Hyprland para suspender." \
        "Nenhum patch ativo do Task Manager no sistema/Hyprland para suspender." \
        "Aucun patch actif de Task Manager dans le système/Hyprland à suspendre." \
        "Keine aktiven System-/Hyprland-Patches von Task Manager zum Aussetzen."
    exit 0
  fi

  say "Task Manager — Suspend all active patches (100% reversible for A/B testing)" \
      "Task Manager — Suspender todos los parches activos (100 % reversible para pruebas A/B)" \
      "Task Manager — Suspender todos os patches ativos (100% reversível para testes A/B)" \
      "Task Manager — Suspendre tous les patchs actifs (100 % réversible pour tests A/B)" \
      "Task Manager — Alle aktiven Patches aussetzen (100 % reversibel für A/B-Tests)"
  echo
  for f in "${FOUND_USER[@]}"; do printf '  [user]  %s\n' "$f"; done
  if (( HAS_XRAY )); then printf '  [hypr]  Blur X-Ray (%s)\n' "$XRAY_MODULE"; fi
  for f in "${FOUND_SYS[@]}"; do printf '  [sudo]  %s\n' "$f"; done

  if [[ ${TM_OS_NONINTERACTIVE:-0} != 1 ]]; then
    if ! confirm "$(say "Move these patches to a reversible backup stash now?" \
                        "¿Mover estos parches a un respaldo reversible ahora?" \
                        "Mover estes patches para um backup reversível agora?" \
                        "Déplacer ces patchs vers une sauvegarde réversible maintenant ?" \
                        "Diese Patches jetzt reversibel zwischenspeichern?")"; then
      exit 0
    fi
  fi

  if (( ${#FOUND_USER[@]} > 0 || HAS_XRAY > 0 )); then
    mkdir -p "$USER_STASH_DIR/files"
    chmod 700 "$USER_STASH_DIR" 2>/dev/null || true
    for f in "${FOUND_USER[@]}"; do
      rel="${f#/}"
      mkdir -p "$USER_STASH_DIR/files/$(dirname "$rel")"
      mv -f "$f" "$USER_STASH_DIR/files/$rel"
      grep -qxF "$f" "$USER_STASH_DIR/manifest.user" 2>/dev/null || printf '%s\n' "$f" >> "$USER_STASH_DIR/manifest.user"
    done
    if (( HAS_XRAY )); then
      touch "$USER_STASH_DIR/xray.was_on"
      if [[ -x $CONFIGURE_SH ]]; then
        TM_CONFIGURE_YES=1 "$CONFIGURE_SH" xray remove </dev/null >/dev/null 2>&1 || rm -f "$XRAY_MODULE"
      else
        rm -f "$XRAY_MODULE"
      fi
    fi
    if command -v systemctl >/dev/null 2>&1 && [[ -z $SYS_ROOT ]]; then
      systemctl --user daemon-reload 2>/dev/null || true
    fi
  fi

  if (( ${#FOUND_SYS[@]} > 0 )); then
    if [[ -z $SYS_ROOT ]]; then
      sudo -v
      SUDO_CMD=(sudo)
    else
      SUDO_CMD=()
    fi
    "${SUDO_CMD[@]}" mkdir -p "$SYS_STASH_DIR/files"
    "${SUDO_CMD[@]}" chmod 755 "$(dirname "$SYS_STASH_DIR")" "$SYS_STASH_DIR" 2>/dev/null || true
    if [[ -z $SYS_ROOT ]] && command -v systemctl >/dev/null 2>&1; then
      for unit in omarchy-tm-zram-tier.timer omarchy-tm-zram-recompress.timer omarchy-tm-thp.service; do
        if systemctl is-enabled "$unit" >/dev/null 2>&1; then
          "${SUDO_CMD[@]}" sh -c 'grep -qxF "$1" "$2" 2>/dev/null || printf "%s\n" "$1" >> "$2"' _ "$unit" "$SYS_STASH_DIR/units.sys"
        fi
        "${SUDO_CMD[@]}" systemctl disable --now "$unit" 2>/dev/null || true
      done
      "${SUDO_CMD[@]}" systemctl stop omarchy-tm-zram-tier.service omarchy-tm-zram-recompress.service 2>/dev/null || true
    fi
    for f in "${FOUND_SYS[@]}"; do
      # `systemctl disable` above removes `timers.target.wants/*.timer` symlinks
      # (and records the unit in units.sys for `restore` to re-enable cleanly).
      "${SUDO_CMD[@]}" test -e "$f" -o -L "$f" || continue
      rel="${f#/}"
      "${SUDO_CMD[@]}" mkdir -p "$SYS_STASH_DIR/files/$(dirname "$rel")"
      "${SUDO_CMD[@]}" mv -f "$f" "$SYS_STASH_DIR/files/$rel"
      "${SUDO_CMD[@]}" sh -c 'grep -qxF "$1" "$2" 2>/dev/null || printf "%s\n" "$1" >> "$2"' _ "$f" "$SYS_STASH_DIR/manifest.sys"
    done
    if "${SUDO_CMD[@]}" test -f "$SYS_STASH_DIR/manifest.sys"; then
      "${SUDO_CMD[@]}" chmod 644 "$SYS_STASH_DIR/manifest.sys" 2>/dev/null || true
    fi
    if [[ -z $SYS_ROOT ]] && command -v systemctl >/dev/null 2>&1; then
      "${SUDO_CMD[@]}" systemctl daemon-reload 2>/dev/null || true
      "${SUDO_CMD[@]}" udevadm control --reload-rules 2>/dev/null || true
    fi
  fi

  echo
  say "Done: $TOTAL_FOUND patch(es) suspended into reversible backup. Reboot once to test 100% pure stock Omarchy; turn 'Disable optimizations' off later to restore everything." \
      "Listo: $TOTAL_FOUND parche(s) suspendidos en respaldo reversible. Reinicia una vez para probar Omarchy 100 % stock; al desactivar 'Desactivar optimizaciones' volverá todo exactamente igual." \
      "Pronto: $TOTAL_FOUND patch(es) suspensos em backup reversível. Reinicie uma vez para testar o Omarchy 100% padrão; desative 'Desativar otimizações' depois para restaurar tudo." \
      "Terminé : $TOTAL_FOUND patch(s) suspendus en sauvegarde réversible. Redémarrez une fois pour tester Omarchy 100 % stock ; désactivez ensuite 'Désactiver les optimisations' pour tout restaurer." \
      "Fertig: $TOTAL_FOUND Patch(es) reversibel gesichert. Einmal neu starten für reines Stock-Omarchy; danach 'Optimierungen deaktivieren' ausschalten, um alles wiederherzustellen."
  exit 0
fi

# === action == "restore" (put back every stashed Task Manager patch) ========
if [[ $action == "restore" ]]; then
  if (( SUSPENDED_COUNT == 0 )); then
    say "No suspended Task Manager patches found to restore." \
        "No hay parches suspendidos de Task Manager para restaurar." \
        "Nenhum patch suspenso do Task Manager para restaurar." \
        "Aucun patch suspendu de Task Manager à restaurer." \
        "Keine ausgesetzten Task-Manager-Patches zum Wiederherstellen."
    exit 0
  fi

  say "Task Manager — Restore all suspended patches ($SUSPENDED_COUNT item(s))" \
      "Task Manager — Restaurar todos los parches suspendidos ($SUSPENDED_COUNT elemento(s))" \
      "Task Manager — Restaurar todos os patches suspensos ($SUSPENDED_COUNT item(ns))" \
      "Task Manager — Restaurer tous les patchs suspendus ($SUSPENDED_COUNT élément(s))" \
      "Task Manager — Alle ausgesetzten Patches wiederherstellen ($SUSPENDED_COUNT Eintrag/Einträge)"
  echo
  if [[ -f $USER_STASH_DIR/manifest.user ]]; then
    while IFS= read -r f; do [[ -n $f ]] && printf '  [user]  %s\n' "$f"; done < "$USER_STASH_DIR/manifest.user"
  fi
  if [[ -f $USER_STASH_DIR/xray.was_on ]]; then
    printf '  [hypr]  Blur X-Ray (%s)\n' "$XRAY_MODULE"
  fi
  if [[ -f $SYS_STASH_DIR/manifest.sys ]]; then
    while IFS= read -r f; do [[ -n $f ]] && printf '  [sudo]  %s\n' "$f"; done < "$SYS_STASH_DIR/manifest.sys"
  fi

  if [[ ${TM_OS_NONINTERACTIVE:-0} != 1 ]]; then
    if ! confirm "$(say "Restore all these patches back to their original locations?" \
                        "¿Restaurar todos estos parches a sus ubicaciones originales?" \
                        "Restaurar todos estes patches para seus locais originais?" \
                        "Restaurer tous ces patchs à leur emplacement d'origine ?" \
                        "Alle diese Patches an ihren ursprünglichen Ort wiederherstellen?")"; then
      exit 0
    fi
  fi

  if [[ -f $USER_STASH_DIR/manifest.user ]]; then
    while IFS= read -r f; do
      [[ -n $f ]] || continue
      rel="${f#/}"
      if [[ -f "$USER_STASH_DIR/files/$rel" || -L "$USER_STASH_DIR/files/$rel" ]]; then
        mkdir -p "$(dirname "$f")"
        mv -f "$USER_STASH_DIR/files/$rel" "$f"
      fi
    done < "$USER_STASH_DIR/manifest.user"
    rm -f "$USER_STASH_DIR/manifest.user"
  fi
  if [[ -f $USER_STASH_DIR/xray.was_on ]]; then
    if [[ -x $CONFIGURE_SH ]]; then
      TM_CONFIGURE_YES=1 "$CONFIGURE_SH" xray apply </dev/null >/dev/null 2>&1 || true
    fi
    rm -f "$USER_STASH_DIR/xray.was_on"
  fi
  rm -rf "$USER_STASH_DIR" 2>/dev/null || true
  if command -v systemctl >/dev/null 2>&1 && [[ -z $SYS_ROOT ]]; then
    systemctl --user daemon-reload 2>/dev/null || true
  fi

  NEED_REBOOT_RESTORE=0
  if [[ -f $SYS_STASH_DIR/manifest.sys ]]; then
    if [[ -z $SYS_ROOT ]]; then
      sudo -v
      SUDO_CMD=(sudo)
    else
      SUDO_CMD=()
    fi
    while IFS= read -r f; do
      [[ -n $f ]] || continue
      rel="${f#/}"
      if [[ -f "$SYS_STASH_DIR/files/$rel" || -L "$SYS_STASH_DIR/files/$rel" ]]; then
        "${SUDO_CMD[@]}" mkdir -p "$(dirname "$f")"
        "${SUDO_CMD[@]}" mv -f "$SYS_STASH_DIR/files/$rel" "$f"
        NEED_REBOOT_RESTORE=1
      fi
    done < "$SYS_STASH_DIR/manifest.sys"
    if [[ -z $SYS_ROOT ]] && command -v systemctl >/dev/null 2>&1; then
      "${SUDO_CMD[@]}" systemctl daemon-reload 2>/dev/null || true
      "${SUDO_CMD[@]}" udevadm control --reload-rules 2>/dev/null || true
      if [[ -f $SYS_STASH_DIR/units.sys ]]; then
        while IFS= read -r unit; do
          [[ -n $unit ]] || continue
          "${SUDO_CMD[@]}" systemctl enable --now "$unit" 2>/dev/null || true
        done < "$SYS_STASH_DIR/units.sys"
      fi
    fi
    "${SUDO_CMD[@]}" rm -rf "$SYS_STASH_DIR" 2>/dev/null || true
  fi

  echo
  if (( NEED_REBOOT_RESTORE )); then
    say "Done: all patches restored cleanly. Reboot once so boot-time drop-ins and zram become active again." \
        "Listo: todos los parches fueron restaurados. Reinicia una vez para que los drop-ins de arranque y zram vuelvan a estar activos." \
        "Pronto: todos os patches foram restaurados. Reinicie uma vez para reativar drop-ins de boot e zram." \
        "Terminé : tous les patchs sont restaurés. Redémarrez une fois pour réactiver les drop-ins de démarrage et zram." \
        "Fertig: alle Patches wiederhergestellt. Einmal neu starten, um Boot-Drop-ins und zram wieder zu aktivieren."
  else
    say "Done: all patches restored and active immediately." \
        "Listo: todos los parches fueron restaurados y ya están activos." \
        "Pronto: todos os patches foram restaurados e já estão ativos." \
        "Terminé : tous les patchs sont restaurés et immédiatement actifs." \
        "Fertig: alle Patches wiederhergestellt und sofort aktiv."
  fi
  exit 0
fi

# === action == "apply" ======================================================
if (( MISSING_COUNT == 0 )); then
  say "All upstream-merged drop-ins (+cpu, +nice, I/O scheduler) are already active." \
      "Todos los drop-ins ya fusionados upstream (+cpu, +nice, I/O scheduler) ya están activos." \
      "Todos os drop-ins já mesclados upstream (+cpu, +nice, I/O scheduler) já estão ativos." \
      "Tous les drop-ins fusionnés en amont (+cpu, +nice, ordonnanceur I/O) sont déjà actifs." \
      "Alle Upstream-Drop-ins (+cpu, +nice, I/O-Scheduler) sind bereits aktiv."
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
  printf '  [user]  +cpu     : %s (CPUWeight=100, rootless — upstream #22607)\n' "$USER_CPU_CONF"
fi
if [[ $ST_NICE == "missing" ]]; then
  printf '  [sudo]  +nice    : %s (LimitNICE=20, browser bg tab renicing — upstream #23096)\n' "$SYS_NICE_CONF"
  NEED_SUDO=1
fi
if [[ $ST_IO_SCHED == "missing" ]]; then
  printf '  [sudo]  +io-sched: %s (Kyber for SSD/virtio, leaves NVMe/HDD default — upstream #23302)\n' "$SYS_IO_SCHED_CONF"
  NEED_SUDO=1
fi

if [[ ${TM_OS_NONINTERACTIVE:-0} != 1 ]]; then
  if ! confirm "$(say "Install these drop-ins now?" \
                      "¿Instalar estos drop-ins ahora?" \
                      "Instalar estes drop-ins agora?" \
                      "Installer ces drop-ins maintenant ?" \
                      "Diese Drop-ins jetzt installieren?")"; then
    exit 0
  fi
fi

REBOOT_NOTE=0

if [[ $ST_CPU == "missing" ]]; then
  write_user_file "$USER_CPU_CONF" <<'EOF'
# Optional backport of upstream omacom/omarchy#22607: enables the cgroup v2 CPU
# controller on desktop app scopes so Focus Boost can weight the active app.
[Scope]
CPUWeight=100
EOF
  printf '  +cpu     : installed\n'
fi

if command -v systemctl >/dev/null 2>&1 && [[ -z $SYS_ROOT ]]; then
  systemctl --user daemon-reload 2>/dev/null || true
fi

if (( NEED_SUDO )); then
  echo
  if [[ -z $SYS_ROOT ]]; then
    sudo -v
  fi

  if [[ $ST_NICE == "missing" ]]; then
    if [[ -z $SYS_ROOT ]]; then
      install_nice_dropin "$SYS_NICE_CONF"
      sudo systemctl daemon-reload 2>/dev/null || true
    else
      write_user_file "$SYS_NICE_CONF" <<'EOF'
# Optional backport of upstream omacom/omarchy#23096: allow user session apps
# (Chromium/Electron) to lower background tabs to nice +5 and restore to nice 0.
[Service]
LimitNICE=20
EOF
    fi
    printf '  +nice    : installed (activates on next login)\n'
    REBOOT_NOTE=1
  fi

  if [[ $ST_IO_SCHED == "missing" ]]; then
    if [[ -z $SYS_ROOT ]]; then
      write_root_file "$SYS_IO_SCHED_CONF" 0644 <<'EOF'
# Optional backport of upstream omacom/omarchy#23302: scope Kyber I/O scheduler
# to non-rotational SATA SSD, MMC, and virtual disks (leaves NVMe and HDD on
# the kernel default).
ACTION=="add|change", SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", KERNEL=="mmcblk*|vd*", ATTR{queue/scheduler}="kyber"
ACTION=="add|change", SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", KERNEL=="sd*", ATTR{queue/rotational}=="0", ATTR{queue/scheduler}="kyber"
EOF
      sudo udevadm control --reload-rules 2>/dev/null || true
      sudo udevadm trigger --subsystem-match=block --property-match=DEVTYPE=disk 2>/dev/null || true
    else
      write_user_file "$SYS_IO_SCHED_CONF" <<'EOF'
# Optional backport of upstream omacom/omarchy#23302: scope Kyber I/O scheduler
# to non-rotational SATA SSD, MMC, and virtual disks (leaves NVMe and HDD on
# the kernel default).
ACTION=="add|change", SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", KERNEL=="mmcblk*|vd*", ATTR{queue/scheduler}="kyber"
ACTION=="add|change", SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", KERNEL=="sd*", ATTR{queue/rotational}=="0", ATTR{queue/scheduler}="kyber"
EOF
    fi
    printf '  +io-sched: installed (active now)\n'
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
