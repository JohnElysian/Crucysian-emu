#!/usr/bin/env bash
# Adds Crucysian to the application menu (~/.local/share/applications):
#   "Crucysian"        start the server and open EVE
#   "Crucysian: menu"  status, start, play, logs, stop
#   "Crucysian: stop"  close the universe safely
# linux/install-desktop.sh --remove takes them out again.
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
A="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
NAMES=(crucysian crucysian-menu crucysian-stop)
if [[ "${1:-}" == "--remove" ]]; then
  for n in "${NAMES[@]}"; do rm -f "$A/$n.desktop"; done
  echo "Menu entries removed."; exit 0
fi
# A terminal to show progress in.
TERM_CMD=""
for t in gnome-terminal konsole cosmic-term ptyxis kgx xfce4-terminal kitty alacritty wezterm xterm x-terminal-emulator; do
  if command -v "$t" >/dev/null; then
    case "$t" in
      gnome-terminal|ptyxis|kgx) TERM_CMD="$t --" ;;
      konsole|xterm|x-terminal-emulator|alacritty|xfce4-terminal) TERM_CMD="$t -e" ;;
      wezterm) TERM_CMD="$t start --" ;;
      *) TERM_CMD="$t --" ;;
    esac
    break
  fi
done
[[ -n "$TERM_CMD" ]] || { echo "No terminal program found: menu entries not created. Use linux/crucysian.sh from a terminal."; exit 0; }
ICON="$L/crucysian.svg"
mkdir -p "$A"
# Desktop entry quoting: double quotes, with " ` $ and \ escaped.
q() { local v="$1"; v="${v//\\/\\\\}"; v="${v//\"/\\\"}"; v="${v//\`/\\\`}"; v="${v//\$/\\\$}"; printf '"%s"' "$v"; }
entry() {
  printf '[Desktop Entry]\nType=Application\nName=%s\nComment=%s\nExec=%s\nIcon=%s\nTerminal=false\nCategories=Game;\n' \
    "$2" "$3" "$4" "$ICON" > "$A/$1.desktop"
}
entry crucysian "Crucysian" "EVE Crucible 360229: start the server and play" "$TERM_CMD $(q "$L/menu.sh") --play"
entry crucysian-menu "Crucysian: menu" "EVE Crucible 360229 server: status, start, play, logs, stop" "$TERM_CMD $(q "$L/menu.sh")"
entry crucysian-stop "Crucysian: stop" "Close the Crucysian universe safely" "$TERM_CMD $(q "$L/menu.sh") --stop"
command -v update-desktop-database >/dev/null && update-desktop-database "$A" >/dev/null 2>&1
echo "Menu entries added: Crucysian, Crucysian: menu, Crucysian: stop."
