#!/bin/sh
# Launch the engine built from this installation in the private user cache.
# Fast POSIX path avoids spawning Python (~25 ms) on every 2-3 s poll while
# keeping the exact same ownership, non-symlink, and outside-plugin guards.
# Falls back to task-manager-runtime.py if the binary is missing or any check
# does not match.
set -eu

if [ -x /usr/bin/readlink ] && [ -x /usr/bin/sha256sum ] && [ -n "${HOME:-}" ]; then
  SELF=$(/usr/bin/readlink -f -- "$0" 2>/dev/null || printf '')
  BIN_DIR=""
  case "$SELF" in
    /*/*) BIN_DIR=${SELF%/*} ;;
    /*)   BIN_DIR=/ ;;
  esac
  if [ -n "$BIN_DIR" ]; then
    SRC_DIR=${BIN_DIR%/*}
    [ -n "$SRC_DIR" ] || SRC_DIR=/
    WATCHED=$(/usr/bin/readlink -f -- "$HOME/.config/omarchy/plugins" 2>/dev/null || printf '%s' "$HOME/.config/omarchy/plugins")
    BASE=""
    case "${XDG_CACHE_HOME:-}" in
      /*) BASE=$(/usr/bin/readlink -f -- "$XDG_CACHE_HOME" 2>/dev/null || printf '') ;;
    esac
    case "$BASE" in
      ""|"$SRC_DIR"|"$SRC_DIR"/*|"$WATCHED"|"$WATCHED"/*)
        BASE=$(/usr/bin/readlink -f -- "$HOME/.cache" 2>/dev/null || printf '')
        ;;
    esac
    case "$BASE" in
      ""|"$SRC_DIR"|"$SRC_DIR"/*|"$WATCHED"|"$WATCHED"/*)
        BASE=""
        ;;
    esac
    if [ -n "$BASE" ] && [ ! -L "$BASE" ] && [ -d "$BASE" ] && [ -O "$BASE" ]; then
      ID=$(printf '%s' "$BIN_DIR" | /usr/bin/sha256sum)
      ID=${ID%% *}
      ID=${ID%????????????????????????????????}
      D1="$BASE/omarchy-task-manager"
      D2="$D1/rust"
      D3="$D2/$ID"
      D4="$D3/release"
      ENG="$D4/task-manager"
      if [ ! -L "$D1" ] && [ -d "$D1" ] && [ -O "$D1" ] &&
         [ ! -L "$D2" ] && [ -d "$D2" ] && [ -O "$D2" ] &&
         [ ! -L "$D3" ] && [ -d "$D3" ] && [ -O "$D3" ] &&
         [ ! -L "$D4" ] && [ -d "$D4" ] && [ -O "$D4" ] &&
         [ ! -L "$ENG" ] && [ -f "$ENG" ] && [ -x "$ENG" ] && [ -O "$ENG" ]; then
        TM_PLUGIN_BIN_DIR="$BIN_DIR" exec "$ENG" "$@"
      fi
    fi
  fi
fi

case "$0" in
  /*/*) DIR=${0%/*} ;;
  /*)   DIR=/ ;;
  */*)  DIR=${0%/*} ;;
  *)    DIR=. ;;
esac
DIR=$(CDPATH= cd -- "$DIR" && pwd)
exec /usr/bin/python3 -I -S "$DIR/task-manager-runtime.py" launch "$@"
