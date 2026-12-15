#!/bin/bash
# Inspect, apply, or revert Task Manager's optional system patches from inside
# the plugin — zero curl|sh at runtime, zero silent writes, 100% reversible.
#
#   task-manager-os-setup.sh status   # read-only JSON status (no sudo)
#   task-manager-os-setup.sh apply    # explains changes, asks first, applies
#   task-manager-os-setup.sh revert   # explains removals, asks first, reverts
#
# All /etc files use *-omarchy-tm-* names (and /usr/local/bin/omarchy-tm-*) so
# they never conflict with pacman when the upstream Omarchy PRs land.
set -euo pipefail

action="${1:-}"
case "$action" in
  status | apply | revert) ;;
  *) echo "usage: $0 <status|apply|revert>" >&2; exit 2 ;;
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

UID_NUM=$(id -u)
SYS_ROOT="${TM_OS_SYS_ROOT:-}"
PROC_MEMINFO="${TM_OS_PROC_MEMINFO:-/proc/meminfo}"
CGROUP_CTRL="${TM_OS_CGROUP_CTRL:-/sys/fs/cgroup/user.slice/user-${UID_NUM}.slice/user@${UID_NUM}.service/cgroup.controllers}"
ZRAM_SYSFS="${TM_OS_ZRAM_SYSFS:-/sys/block/zram0}"
THP_SYSFS="${TM_OS_THP_SYSFS:-/sys/kernel/mm/transparent_hugepage}"
MGLRU_FILE="${TM_OS_MGLRU_FILE:-/sys/kernel/mm/lru_gen/enabled}"
PROC_LIMITS="${TM_OS_PROC_LIMITS:-/proc/self/limits}"

USER_SCOPE_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/app-.scope.d"
USER_CPU_CONF="${USER_SCOPE_DIR}/10-omarchy-tm-cpu.conf"
USER_IO_CONF="${USER_SCOPE_DIR}/20-omarchy-tm-io.conf"
LEGACY_USER_CPU_CONF="${USER_SCOPE_DIR}/10-omarchy-cpu.conf"
LEGACY_USER_IO_CONF="${USER_SCOPE_DIR}/20-omarchy-io.conf"

UPSTREAM_USER_CPU_ETC="${SYS_ROOT}/etc/systemd/user/app-.scope.d/10-omarchy.conf"
UPSTREAM_USER_CPU_LIB="${SYS_ROOT}/usr/lib/systemd/user/app-.scope.d/10-omarchy.conf"
UPSTREAM_USER_CPU_LEGACY="${SYS_ROOT}/usr/lib/systemd/user/app-.scope.d/10-omarchy-cpu.conf"
UPSTREAM_SYS_IO="${SYS_ROOT}/etc/systemd/system/user@.service.d/25-omarchy-io.conf"
UPSTREAM_SYS_NICE="${SYS_ROOT}/etc/systemd/system/user@.service.d/28-omarchy-nice.conf"
UPSTREAM_ZRAM_TMR="${SYS_ROOT}/etc/systemd/system/omarchy-zram-recompress.timer"
UPSTREAM_ZRAM_LOW="${SYS_ROOT}/etc/systemd/zram-generator.conf.d/95-omarchy-low-memory.conf"
UPSTREAM_THP_SVC="${SYS_ROOT}/etc/systemd/system/omarchy-thp.service"
UPSTREAM_THP_TMPFILES="${SYS_ROOT}/etc/tmpfiles.d/omarchy-thp.conf"

SYS_IO_CONF="${SYS_ROOT}/etc/systemd/system/user@.service.d/26-omarchy-tm-io.conf"
SYS_NICE_CONF="${SYS_ROOT}/etc/systemd/system/user@.service.d/28-omarchy-tm-nice.conf"
SYS_ZRAM_CONF="${SYS_ROOT}/etc/systemd/zram-generator.conf.d/92-omarchy-tm-recomp.conf"
SYS_ZRAM_BIN="${SYS_ROOT}/usr/local/bin/omarchy-tm-zram-recompress"
SYS_ZRAM_SVC="${SYS_ROOT}/etc/systemd/system/omarchy-tm-zram-recompress.service"
SYS_ZRAM_TMR="${SYS_ROOT}/etc/systemd/system/omarchy-tm-zram-recompress.timer"
SYS_THP_BIN="${SYS_ROOT}/usr/local/bin/omarchy-tm-thp-apply"
SYS_THP_SVC="${SYS_ROOT}/etc/systemd/system/omarchy-tm-thp.service"
SYS_THP_DROPIN="${SYS_ROOT}/etc/systemd/system/sysinit.target.d/omarchy-tm-thp.conf"
SYS_MGLRU_CONF="${SYS_ROOT}/etc/tmpfiles.d/99-omarchy-tm-mglru.conf"

detect_status() {
  MEM_KIB=0
  if [[ -r $PROC_MEMINFO ]]; then
    MEM_KIB=$(awk '$1 == "MemTotal:" { print $2; exit }' "$PROC_MEMINFO" 2>/dev/null || printf '0')
  fi
  [[ $MEM_KIB =~ ^[0-9]+$ ]] || MEM_KIB=0

  # 1. +cpu user drop-in (rootless; shipped upstream in /etc/systemd/user/app-.scope.d/10-omarchy.conf via #22607)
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

  # 2. +io delegation (Delegate=io + IOAccounting=yes)
  local io_live=0
  if [[ -r $CGROUP_CTRL ]] && grep -qw io "$CGROUP_CTRL" 2>/dev/null; then
    io_live=1
  fi
  if (( io_live )) && [[ -f $UPSTREAM_SYS_IO || ( -f $SYS_IO_CONF && ( -f $USER_IO_CONF || -f $LEGACY_USER_IO_CONF ) ) ]]; then
    ST_IO="active"
  elif [[ -f $UPSTREAM_SYS_IO ]]; then
    ST_IO="active"
  elif [[ -f $SYS_IO_CONF ]]; then
    ST_IO="installed"
  elif (( io_live )); then
    ST_IO="active"
  else
    ST_IO="missing"
  fi

  # 3. Two-tier zram (lzo-rle + zstd) on > 8 GiB hosts with CONFIG_ZRAM_MULTI_COMP
  if [[ -f $UPSTREAM_ZRAM_LOW ]] || (( MEM_KIB <= 9437184 )) || [[ ! -e $ZRAM_SYSFS/recompress ]]; then
    ST_ZRAM="na"
  elif [[ -f $UPSTREAM_ZRAM_TMR ]]; then
    ST_ZRAM="active"
  elif [[ -f $SYS_ZRAM_CONF ]]; then
    if [[ -r $ZRAM_SYSFS/recomp_algorithm ]] && grep -Eq '^#[0-9]+:' "$ZRAM_SYSFS/recomp_algorithm" 2>/dev/null; then
      ST_ZRAM="active"
    else
      ST_ZRAM="installed"
    fi
  else
    ST_ZRAM="missing"
  fi

  # 4. RAM + PMD-size-aware THP/mTHP policy
  # Upstream Omarchy ships /etc/tmpfiles.d/omarchy-thp.conf (enabled=madvise,
  # defrag=defer, khugepaged/defrag=0). On standard 2 MiB PMD kernels that
  # matches our policy, so only offer the override on >2 MiB PMD (16K page) kernels
  # or hosts missing upstream THP config.
  if [[ ! -e $THP_SYSFS/enabled ]]; then
    ST_THP="na"
  elif [[ -f $UPSTREAM_THP_SVC || -f $SYS_THP_SVC ]]; then
    ST_THP="active"
  elif [[ -f $UPSTREAM_THP_TMPFILES ]]; then
    local pmd_b=0
    if [[ -r $THP_SYSFS/hpage_pmd_size ]]; then
      read -r pmd_b <"$THP_SYSFS/hpage_pmd_size" 2>/dev/null || true
    fi
    [[ $pmd_b =~ ^[0-9]+$ ]] || pmd_b=0
    if (( pmd_b > 0 && pmd_b <= 2097152 )) && grep -q '\[madvise\]' "$THP_SYSFS/enabled" 2>/dev/null; then
      ST_THP="active"
    else
      ST_THP="missing"
    fi
  else
    ST_THP="missing"
  fi

  # 5. MGLRU runtime guard
  if [[ ! -e $MGLRU_FILE ]]; then
    ST_MGLRU="na"
  else
    local mval=""
    read -r mval <"$MGLRU_FILE" 2>/dev/null || mval=""
    if [[ -f $SYS_MGLRU_CONF ]] || { [[ -n $mval ]] && [[ $mval != "0" && $mval != "0x0000" && $mval != "n" ]]; }; then
      ST_MGLRU="active"
    else
      ST_MGLRU="missing"
    fi
  fi

  # 6. LimitNICE=20 on user@.service (lets Chromium/Electron renice bg tabs NI=+5 -> NI=0)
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
  elif [[ -f $UPSTREAM_SYS_NICE || -f $SYS_NICE_CONF ]]; then
    ST_NICE="installed"
  else
    ST_NICE="missing"
  fi

  MISSING_COUNT=0
  for s in "$ST_CPU" "$ST_IO" "$ST_NICE" "$ST_ZRAM" "$ST_THP" "$ST_MGLRU"; do
    [[ $s == "missing" ]] && MISSING_COUNT=$((MISSING_COUNT + 1))
  done

  TM_INSTALLED_COUNT=0
  for f in "$USER_CPU_CONF" "$LEGACY_USER_CPU_CONF" "$USER_IO_CONF" "$LEGACY_USER_IO_CONF" "$SYS_IO_CONF" "$SYS_NICE_CONF" "$SYS_ZRAM_CONF" "$SYS_ZRAM_BIN" "$SYS_ZRAM_SVC" "$SYS_ZRAM_TMR" "$SYS_THP_BIN" "$SYS_THP_SVC" "$SYS_THP_DROPIN" "$SYS_MGLRU_CONF"; do
    [[ -f $f ]] && TM_INSTALLED_COUNT=$((TM_INSTALLED_COUNT + 1))
  done

  NEEDS_REBOOT=false
  if [[ $ST_IO == "installed" || $ST_NICE == "installed" || $ST_ZRAM == "installed" ]]; then
    NEEDS_REBOOT=true
  fi
}

detect_status

if [[ $action == "status" ]]; then
  printf '{"cpu":"%s","io":"%s","nice":"%s","zram":"%s","thp":"%s","mglru":"%s","missing_count":%d,"tm_installed_count":%d,"needs_reboot":%s}\n' \
    "$ST_CPU" "$ST_IO" "$ST_NICE" "$ST_ZRAM" "$ST_THP" "$ST_MGLRU" \
    "$MISSING_COUNT" "$TM_INSTALLED_COUNT" "$NEEDS_REBOOT"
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

write_root_file() {
  local dest="$1"
  local mode="$2"
  local tmp
  tmp=$(mktemp "/tmp/omarchy-tm-os.XXXXXX")
  cat >"$tmp"
  if sudo install -d -m 0755 "$(dirname "$dest")" &&
     sudo install -m "$mode" -o root -g root "$tmp" "$dest"; then
    rm -f "$tmp"
    return 0
  fi
  rm -f "$tmp"
  return 1
}

if [[ $action == "revert" ]]; then
  if (( TM_INSTALLED_COUNT == 0 )); then
    say "No Task Manager system patch files are installed." \
        "No hay archivos de parches del sistema de Task Manager instalados." \
        "Nenhum arquivo de patch do sistema do Task Manager está instalado." \
        "Aucun fichier de correctif système de Task Manager n'est installé." \
        "Keine System-Patch-Dateien von Task Manager installiert."
    exit 0
  fi

  say "Task Manager — Revert optional system patches" \
      "Task Manager — Revertir parches opcionales del sistema" \
      "Task Manager — Reverter patches opcionais do sistema" \
      "Task Manager — Annuler les correctifs système optionnels" \
      "Task Manager — Optionale System-Patches rückgängig machen"
  echo
  for f in "$USER_CPU_CONF" "$LEGACY_USER_CPU_CONF" "$USER_IO_CONF" "$LEGACY_USER_IO_CONF" "$SYS_IO_CONF" "$SYS_NICE_CONF" "$SYS_ZRAM_CONF" "$SYS_ZRAM_BIN" "$SYS_ZRAM_SVC" "$SYS_ZRAM_TMR" "$SYS_THP_BIN" "$SYS_THP_SVC" "$SYS_THP_DROPIN" "$SYS_MGLRU_CONF"; do
    [[ -f $f ]] && printf '  - %s\n' "$f"
  done

  if ! confirm "$(say "Remove these patch files? (Task Manager plugin stays installed)" \
                      "¿Quitar estos archivos de parches? (El plugin Task Manager sigue instalado)" \
                      "Remover estes arquivos de patch? (O plugin Task Manager continua instalado)" \
                      "Supprimer ces fichiers ? (Le plugin Task Manager reste installé)" \
                      "Diese Patch-Dateien entfernen? (Das Task-Manager-Plugin bleibt installiert)")"; then
    exit 0
  fi

  rm -f "$USER_CPU_CONF" "$LEGACY_USER_CPU_CONF" "$USER_IO_CONF" "$LEGACY_USER_IO_CONF"
  local_has_sys=0
  for f in "$SYS_IO_CONF" "$SYS_NICE_CONF" "$SYS_ZRAM_CONF" "$SYS_ZRAM_BIN" "$SYS_ZRAM_SVC" "$SYS_ZRAM_TMR" "$SYS_THP_BIN" "$SYS_THP_SVC" "$SYS_THP_DROPIN" "$SYS_MGLRU_CONF"; do
    [[ -f $f ]] && local_has_sys=1
  done
  if (( local_has_sys )); then
    sudo systemctl disable --now omarchy-tm-zram-recompress.timer 2>/dev/null || true
    sudo systemctl disable omarchy-tm-thp.service 2>/dev/null || true
    sudo rm -f "$SYS_IO_CONF" "$SYS_NICE_CONF" "$SYS_ZRAM_CONF" "$SYS_ZRAM_BIN" "$SYS_ZRAM_SVC" "$SYS_ZRAM_TMR" \
               "$SYS_THP_BIN" "$SYS_THP_SVC" "$SYS_THP_DROPIN" "$SYS_MGLRU_CONF"
    sudo systemctl daemon-reload 2>/dev/null || true
  fi
  if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload 2>/dev/null || true
  fi
  echo
  say "Done: all Task Manager system patches were removed cleanly." \
      "Listo: todos los parches del sistema de Task Manager se eliminaron limpiamente." \
      "Pronto: todos os patches do sistema do Task Manager foram removidos." \
      "Terminé : tous les correctifs système de Task Manager ont été supprimés." \
      "Fertig: alle System-Patches von Task Manager wurden sauber entfernt."
  exit 0
fi

# === action == "apply" ======================================================
if (( MISSING_COUNT == 0 )); then
  say "All applicable system patches are already active." \
      "Todos los parches aplicables del sistema ya están activos." \
      "Todos os patches aplicáveis do sistema já estão ativos." \
      "Tous les correctifs système applicables sont déjà actifs." \
      "Alle zutreffenden System-Patches sind bereits aktiv."
  exit 0
fi

say "Task Manager — Install optional system patches (100% reversible)" \
    "Task Manager — Instalar parches opcionales del sistema (100% reversibles)" \
    "Task Manager — Instalar patches opcionais do sistema (100% reversíveis)" \
    "Task Manager — Installer les correctifs système optionnels (100 % réversibles)" \
    "Task Manager — Optionale System-Patches installieren (100 % reversibel)"
echo

NEED_SUDO=0
if [[ $ST_CPU == "missing" ]]; then
  printf '  [user]  +cpu  : %s (CPUWeight=100, rootless)\n' "$USER_CPU_CONF"
fi
if [[ $ST_IO == "missing" ]]; then
  printf '  [sudo]  +io   : %s + %s (Delegate=io, unlocks io.max)\n' "$SYS_IO_CONF" "$USER_IO_CONF"
  NEED_SUDO=1
fi
if [[ $ST_NICE == "missing" ]]; then
  printf '  [sudo]  +nice : %s (LimitNICE=20, unlocks browser background tab renicing)\n' "$SYS_NICE_CONF"
  NEED_SUDO=1
fi
if [[ $ST_ZRAM == "missing" ]]; then
  printf '  [sudo]  zram  : %s + 15m recompress timer (lzo-rle + zstd)\n' "$SYS_ZRAM_CONF"
  NEED_SUDO=1
fi
if [[ $ST_THP == "missing" ]]; then
  printf '  [sudo]  mTHP  : %s (RAM & PMD-size-aware THP/mTHP policy)\n' "$SYS_THP_SVC"
  NEED_SUDO=1
fi
if [[ $ST_MGLRU == "missing" ]]; then
  printf '  [sudo]  MGLRU : %s (lru_gen/enabled=y)\n' "$SYS_MGLRU_CONF"
  NEED_SUDO=1
fi

if ! confirm "$(say "Install these patches now?" \
                    "¿Instalar estos parches ahora?" \
                    "Instalar estes patches agora?" \
                    "Installer ces correctifs maintenant ?" \
                    "Diese Patches jetzt installieren?")"; then
  exit 0
fi

REBOOT_NOTE=0

if [[ $ST_CPU == "missing" ]]; then
  write_user_file "$USER_CPU_CONF" <<'EOF'
[Scope]
CPUWeight=100
EOF
  printf '  +cpu  : installed\n'
fi

if [[ $ST_IO == "missing" ]]; then
  write_user_file "$USER_IO_CONF" <<'EOF'
[Scope]
IOAccounting=yes
EOF
fi

if command -v systemctl >/dev/null 2>&1; then
  systemctl --user daemon-reload 2>/dev/null || true
fi

if (( NEED_SUDO )); then
  echo
  sudo -v

  if [[ $ST_IO == "missing" ]]; then
    write_root_file "$SYS_IO_CONF" 0644 <<'EOF'
# Optional Task Manager drop-in: delegate +io to user session (reversible from Settings).
[Service]
Delegate=io
EOF
    printf '  +io   : installed (activates on next reboot/login)\n'
    REBOOT_NOTE=1
  fi

  if [[ $ST_NICE == "missing" ]]; then
    write_root_file "$SYS_NICE_CONF" 0644 <<'EOF'
# Optional drop-in (upstreamed in omacom/omarchy#23096): allow user session apps
# (Chromium/Electron) to lower background tabs to nice +5 and restore to nice 0.
[Service]
LimitNICE=20
EOF
    printf '  +nice : installed (activates on next reboot/login)\n'
    REBOOT_NOTE=1
  fi

  if [[ $ST_ZRAM == "missing" ]]; then
    write_root_file "$SYS_ZRAM_CONF" 0644 <<'EOF'
# Optional Task Manager drop-in: two-tier zram (lzo-rle primary + zstd recompress).
[zram0]
compression-algorithm = lzo-rle zstd
EOF
    write_root_file "$SYS_ZRAM_BIN" 0755 <<'EOF'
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
    write_root_file "$SYS_ZRAM_SVC" 0644 <<'EOF'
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
    write_root_file "$SYS_ZRAM_TMR" 0644 <<'EOF'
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
    printf '  zram  : installed (activates on next reboot)\n'
    REBOOT_NOTE=1
  fi

  if [[ $ST_THP == "missing" ]]; then
    write_root_file "$SYS_THP_BIN" 0755 <<'EOF'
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

if (( pmd_bytes == 0 )); then
  exit 0
fi

if (( pmd_bytes <= 2097152 )); then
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
    write_root_file "$SYS_THP_SVC" 0644 <<'EOF'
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
    write_root_file "$SYS_THP_DROPIN" 0644 <<'EOF'
[Unit]
Wants=omarchy-tm-thp.service
EOF
    sudo systemctl daemon-reload
    sudo "$SYS_THP_BIN" 2>/dev/null || true
    printf '  mTHP  : active\n'
  fi

  if [[ $ST_MGLRU == "missing" ]]; then
    write_root_file "$SYS_MGLRU_CONF" 0644 <<'EOF'
w- /sys/kernel/mm/lru_gen/enabled - - - - y
EOF
    sudo systemd-tmpfiles --create "$SYS_MGLRU_CONF" 2>/dev/null || true
    printf '  MGLRU : active\n'
  fi

  sudo systemctl daemon-reload 2>/dev/null || true
fi

echo
if (( REBOOT_NOTE )); then
  say "Done! Reboot once so +io delegation, +nice LimitNICE=20, and two-tier zram activate." \
      "¡Listo! Reinicia una vez para activar la delegación +io, +nice LimitNICE=20 y zram en dos niveles." \
      "Pronto! Reinicie uma vez para ativar a delegação +io, +nice LimitNICE=20 e o zram em dois níveis." \
      "Terminé ! Redémarrez une fois pour activer la délégation +io, +nice LimitNICE=20 et zram à deux niveaux." \
      "Fertig! Einmal neu starten, damit +io-Delegation, +nice LimitNICE=20 und zweistufiges zram aktiv werden."
else
  say "Done! All selected system patches are active." \
      "¡Listo! Todos los parches seleccionados ya están activos." \
      "Pronto! Todos os patches selecionados já estão ativos." \
      "Terminé ! Tous les correctifs sélectionnés sont actifs." \
      "Fertig! Alle ausgewählten System-Patches sind aktiv."
fi
