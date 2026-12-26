#!/usr/bin/env bash
# Crucysian menu in a terminal. --play: start and open EVE. --stop: stop.
L="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
c="$L/crucysian.sh"
pause() { read -rp "Press Enter to continue..." _; }
case "${1:-}" in
  --play) "$c" start && "$c" play || pause; sleep 3; exit ;;
  --stop) "$c" stop; sleep 3; exit ;;
esac
while true; do
  clear; echo "=== Crucysian (EVE Crucible 360229) ==="; "$c" status; echo
  echo "1) Start and play          2) Start the server    3) Open EVE"
  echo "4) Player bots (log)       5) Server log          6) Stop everything"
  echo "7) Full screen at this screen's resolution (client closed)"
  echo "0) Quit (the server keeps running)"
  read -rp "> " o
  case "$o" in
    1) "$c" start && "$c" play; pause ;; 2) "$c" start; pause ;; 3) "$c" play; pause ;;
    4) "$c" bots; pause ;; 5) timeout 600 "$c" logs server ;; 6) "$c" stop; pause ;;
    7) "$c" resolution; pause ;;
    0) exit ;;
  esac
done
