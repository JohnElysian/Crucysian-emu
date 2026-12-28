#!/usr/bin/env bash
# Sets Crucysian up on Linux: what Setup.bat does on Windows (its window is WPF and
# does not run under Wine). Run it once per Crucysian folder: like Setup.bat it makes
# the server's keys, so running it again prepares the client for new keys.
#
#   linux/setup.sh --client "/path/to/EVE 360229/Client"   use a client you have
#   linux/setup.sh --download                            download the client (5 GB) to Client/
#   options: --bots N   enable N player bots (0 = automatic count), --no-bots
#            --no-gm    the first account to log in is NOT a game master
#            --no-desktop  no application menu entries
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
C="$CRUCYSIAN_DIR"
DOWNLOAD=0; BOTS=""; GM=true; DESKTOP=1
while [[ $# -gt 0 ]]; do
  case "$1" in
    --client) EVE_CLIENT_DIR="$(readlink -f "$2")"; shift 2 ;;
    --download) DOWNLOAD=1; shift ;;
    --bots) BOTS="$2"; shift 2 ;;
    --no-bots) BOTS=off; shift ;;
    --no-gm) GM=false; shift ;;
    --no-desktop) DESKTOP=0; shift ;;
    -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
    *) echo "Unknown option: $1 (see --help)"; exit 2 ;;
  esac
done
step() { printf '\n== %s\n' "$*"; }
fail() { echo "[FAILED] $*"; exit 1; }
# Runs one batch line; on failure shows the end of its output.
bat() {
  local name="$1" line="$2"
  printf '%s > _local\\linux\\setup-%s.txt 2>&1\r\nif errorlevel 1 exit /b 1\r\n' "$line" "$name" | "$L/run-bat.sh"
  local rc=$?
  if (( rc != 0 )); then tail -15 "$RUN/setup-$name.txt" 2>/dev/null; fi
  return $rc
}

step "Requirements"
need_steam
command -v python3 >/dev/null || fail "python3 is missing (install it with your package manager)."
if [[ -n "$(pgrep -f '^(K:\\)?bin\\crucysian-server\.exe')" ]]; then fail "Crucysian is running: stop it first (linux/crucysian.sh stop)."; fi
echo "Steam: $STEAM_KIND, $STEAM_DIR"

step "EVE Crucible client (build 360229)"
if [[ ! -f "$EVE_CLIENT_DIR/bin/ExeFile.exe" ]] && (( DOWNLOAD )); then
  SEVEN="$(command -v 7z || command -v 7zz || command -v 7za || true)"
  [[ -n "$SEVEN" ]] || fail "7-Zip is needed to unpack the client: install p7zip-full (Debian/Ubuntu), p7zip (Fedora/Arch) or 7zip."
  command -v curl >/dev/null || fail "curl is missing."
  free=$(df -Pk "$C" | awk 'NR==2 {print $4}')
  (( free > 20 * 1024 * 1024 )) || fail "Not enough free space: the download and the unpacked client need 20 GB in $C."
  DL="$C/_local/client-download"; mkdir -p "$DL"
  while read -r url size sum; do
    f="$DL/$(basename "$url")"
    if [[ ! -f "$f" || $(stat -c%s "$f") -ne $size ]]; then
      echo "Downloading $(basename "$url") ($((size / 1024 / 1024)) MB)..."
      curl -fL --retry 5 -C - -o "$f" "$url" || fail "Download failed; run setup again to continue it."
    fi
    echo "Checking $(basename "$f")..."
    echo "$sum  $f" | sha256sum -c --quiet - || { rm -f "$f"; fail "$(basename "$f") is damaged; run setup again to download it again."; }
  done <<'LIST'
https://files.evesharp.dev/cruc/client/eveonline_360229_1of2.7z 2406856171 417bf1233c06c1b4ecb4dfc05224c5945dd7bc27ec5a53d8a1942a000dd53eea
https://files.evesharp.dev/cruc/client/eveonline_360229_2of2.7z 2557009136 a4c68e91b7f41be7086ce6768746d72ff3c9667f0100be993205f0869fd409af
LIST
  rm -rf "$C/Client.partial"; mkdir -p "$C/Client.partial"
  for f in "$DL"/eveonline_360229_*.7z; do
    echo "Unpacking $(basename "$f")..."
    "$SEVEN" x -y -bso0 -bsp0 -o"$C/Client.partial" "$f" || fail "Could not unpack $(basename "$f")."
  done
  # The archives may hold the client in one folder.
  inner="$(dirname "$(find "$C/Client.partial" -maxdepth 3 -iname ExeFile.exe -path '*/bin/*' | head -1)")"
  [[ -n "$inner" && "$inner" != "." ]] || fail "The unpacked archives have no bin/ExeFile.exe."
  rm -rf "$C/Client"; mv "$(dirname "$inner")" "$C/Client" 2>/dev/null || mv "$C/Client.partial" "$C/Client"
  rm -rf "$C/Client.partial" "$DL"
  EVE_CLIENT_DIR="$C/Client"
fi
[[ -f "$EVE_CLIENT_DIR/bin/ExeFile.exe" ]] || fail "No EVE Crucible client in $EVE_CLIENT_DIR. Use --client \"/path/to/the/client\" (the folder with bin/ExeFile.exe) or --download."
echo "Client: $EVE_CLIENT_DIR"
# Remember a client outside the Crucysian folder.
if [[ "$EVE_CLIENT_DIR" != "$C/Client" ]]; then
  touch "$L/config.sh"
  grep -v '^EVE_CLIENT_DIR=' "$L/config.sh" > "$L/config.sh.new" || true
  printf 'EVE_CLIENT_DIR="%s"\n' "$EVE_CLIENT_DIR" >> "$L/config.sh.new"
  mv "$L/config.sh.new" "$L/config.sh"
fi
# The Flatpak only sees folders it was given.
if [[ $STEAM_KIND == flatpak ]]; then
  flatpak override --user --filesystem="$C" --filesystem="$(dirname "$EVE_CLIENT_DIR")" com.valvesoftware.Steam
fi
CLIENT_WIN="$(winpath "$EVE_CLIENT_DIR")"

step "Checking the client (978 files)"
bat check "bin\\crucysian-builder.exe setup-check --client \"$CLIENT_WIN\"" || fail "The client is not a stock Crucible 360229 client (see above)."

step "Server keys and client preparation"
bat prepare "bin\\crucysian-builder.exe setup-prepare --client \"$CLIENT_WIN\"" || fail "Preparation failed (see above)."

step "Building the universe (several minutes)"
bat universe "bin\\crucysian-builder.exe universe --config config\\default.toml" || fail "The universe could not be built (see above)."
bat servercheck "bin\\crucysian-server.exe --config config\\default.toml --check" || fail "The server check failed (see above)."

step "Settings"
bat settings "bin\\crucysian-builder.exe setup-settings --first-login-game-master $GM" || fail "Settings could not be saved."
echo "First account to log in is a game master: $GM"

step "Market"
bat market "bin\\crucysian-market-seed.exe seed" || fail "The market could not be seeded (see above)."
bat services "bin\\crucysian-server.exe --config config\\default.toml --services-check" || fail "The services check failed (see above)."

if [[ -n "$BOTS" ]]; then
  step "Player bots"
  "$L/player-bots.sh" "$BOTS" || fail "The player bot settings were not saved."
fi

mkdir -p "$C/_local/setup"
python3 - "$C/_local/setup/state.json" "$CLIENT_WIN" <<'PY'
import datetime, json, sys
json.dump({"complete": True, "completed_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
           "client": sys.argv[2], "tidied_bytes": 0, "seconds": 0}, open(sys.argv[1], "w"), indent=2)
PY

(( DESKTOP )) && "$L/install-desktop.sh"

step "Done"
echo "Start the server and play:  linux/crucysian.sh start && linux/crucysian.sh play"
echo "The first account you log in with is created then (any name and password)."
echo "The first time the client opens it is windowed; from the second PLAY it opens full screen"
echo "at this screen's resolution (CRUCYSIAN_RESOLUTION in linux/config.sh, or: linux/crucysian.sh resolution)."
