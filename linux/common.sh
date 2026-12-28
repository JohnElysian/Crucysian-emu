#!/usr/bin/env bash
# Shared settings for the Linux scripts. Sourced, not run.
# Everything has a default; linux/config.sh (not in git, see config.example.sh)
# overrides any of it.
L="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[[ -f "$L/config.sh" ]] && source "$L/config.sh"

CRUCYSIAN_DIR="${CRUCYSIAN_DIR:-$(dirname "$L")}"
# Setup downloads the client here; point EVE_CLIENT_DIR at another folder to use your own.
EVE_CLIENT_DIR="${EVE_CLIENT_DIR:-$CRUCYSIAN_DIR/Client}"

# Steam: the Flatpak (com.valvesoftware.Steam) or a native install.
FLATPAK_STEAM="$HOME/.var/app/com.valvesoftware.Steam/.local/share/Steam"
if [[ -z "${STEAM_DIR:-}" ]]; then
  if [[ -d "$FLATPAK_STEAM/steamapps" ]]; then STEAM_DIR="$FLATPAK_STEAM"
  elif [[ -d "$HOME/.local/share/Steam/steamapps" ]]; then STEAM_DIR="$HOME/.local/share/Steam"
  elif [[ -d "$HOME/.steam/steam/steamapps" ]]; then STEAM_DIR="$(cd "$HOME/.steam/steam" && pwd -P)"
  else STEAM_DIR=""; fi
fi
if [[ -z "${STEAM_KIND:-}" ]]; then
  [[ "$STEAM_DIR" == "$FLATPAK_STEAM" ]] && STEAM_KIND=flatpak || STEAM_KIND=native
fi
EVE_PROTON_DIR="${EVE_PROTON_DIR:-$STEAM_DIR/steamapps/common/Proton - Experimental}"
SLR="$STEAM_DIR/steamapps/common/SteamLinuxRuntime_sniper/_v2-entry-point"
# Crucysian's own Proton prefix (the Flatpak can only write inside its sandbox).
if [[ -z "${CRUCYSIAN_PREFIX:-}" ]]; then
  [[ $STEAM_KIND == flatpak ]] && CRUCYSIAN_PREFIX="$HOME/.var/app/com.valvesoftware.Steam/data/crucysian-proton" \
    || CRUCYSIAN_PREFIX="${XDG_DATA_HOME:-$HOME/.local/share}/crucysian/proton"
fi
# Full screen at this resolution on the first PLAY ("native" = this screen, "" = leave it).
CRUCYSIAN_RESOLUTION="${CRUCYSIAN_RESOLUTION-native}"

RUN="$CRUCYSIAN_DIR/_local/linux"
mkdir -p "$RUN"

# A Linux path as Windows sees it in the prefix (Z: is the root).
winpath() { local p; p="$(readlink -f "$1")"; printf 'Z:%s' "${p//\//\\}"; }

need_steam() {
  if [[ -z "$STEAM_DIR" ]]; then
    echo "Steam was not found. Install Steam (Flatpak: flatpak install flathub com.valvesoftware.Steam), open it once and log in."; exit 1
  fi
  if [[ ! -x "$EVE_PROTON_DIR/proton" ]]; then
    echo "Proton Experimental is not installed. In Steam: Library > filter \"Tools\" > Proton Experimental > Install."; exit 1
  fi
  if [[ ! -e "$SLR" ]]; then
    echo "Steam Linux Runtime 3.0 (sniper) is not installed. In Steam: Library > filter \"Tools\" > Steam Linux Runtime 3.0 (sniper) > Install."; exit 1
  fi
}
