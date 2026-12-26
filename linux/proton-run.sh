#!/usr/bin/env bash
# Runs a Windows program with Proton in Crucysian's prefix (Flatpak or native Steam).
# Usage: proton-run.sh [--cwd DIR] program.exe [args...]
# Variables for the Windows process: export them and list their names in PROTON_PASS_VARS.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
need_steam
CWD="$PWD"
if [[ "${1:-}" == "--cwd" ]]; then CWD="$2"; shift 2; fi
mkdir -p "$CRUCYSIAN_PREFIX"
MOUNTS="$CRUCYSIAN_DIR:$(dirname "$(readlink -f "$EVE_CLIENT_DIR" 2>/dev/null || echo "$EVE_CLIENT_DIR")"):$L"
if [[ $STEAM_KIND == flatpak ]]; then
  ENVARGS=()
  for name in ${PROTON_PASS_VARS:-}; do ENVARGS+=(--env="$name=${!name-}"); done
  exec flatpak run --command=bash "${ENVARGS[@]}" \
    --env=STEAM_COMPAT_DATA_PATH="$CRUCYSIAN_PREFIX" \
    --env=STEAM_COMPAT_CLIENT_INSTALL_PATH="$STEAM_DIR" \
    --env=SteamAppId=0 --env=SteamGameId=crucysian \
    --env=STEAM_COMPAT_MOUNTS="$MOUNTS" \
    com.valvesoftware.Steam -c 'cd "$1"; shift; exec "$@"' _ "$CWD" \
    "$SLR" --verb=waitforexitandrun -- "$EVE_PROTON_DIR/proton" waitforexitandrun "$@"
fi
cd "$CWD"
export STEAM_COMPAT_DATA_PATH="$CRUCYSIAN_PREFIX" STEAM_COMPAT_CLIENT_INSTALL_PATH="$STEAM_DIR" \
  SteamAppId=0 SteamGameId=crucysian STEAM_COMPAT_MOUNTS="$MOUNTS"
exec "$SLR" --verb=waitforexitandrun -- "$EVE_PROTON_DIR/proton" waitforexitandrun "$@"
