#!/usr/bin/env bash
# Player bot settings, with the server stopped.
#   linux/player-bots.sh 500    on, 500 pilots (0 = Crucysian chooses how many)
#   linux/player-bots.sh off    off
#   linux/player-bots.sh        show the current settings
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
if [[ -n "$(pgrep -f '^(K:\\)?bin\\crucysian-server\.exe')" ]]; then echo "Stop Crucysian first (linux/crucysian.sh stop)."; exit 1; fi
printf 'bin\\crucysian-pilots.exe settings > _local\\linux\\pilots-settings.txt 2>&1\r\n' | "$L/run-bat.sh" \
  || { tail -15 "$RUN/pilots-settings.txt"; echo "Could not read the player bot settings."; exit 1; }
python3 - "$RUN/pilots-settings.txt" "$RUN/pilots-draft.json" "${1:-}" <<'PY' || exit 1
import json, sys
text = open(sys.argv[1], encoding="utf-8", errors="replace").read()
current = json.loads(text[text.index("{"):])
settings = current["settings"]
want = sys.argv[3]
if not want:
    print(json.dumps(settings, indent=2))
    raise SystemExit(10)
if want == "off":
    settings["enabled"] = False
else:
    settings["enabled"] = True
    settings["count"] = int(want)
json.dump({"settings": settings, "protected_key": None, "remove_key": False}, open(sys.argv[2], "w"))
PY
rc=$?
(( rc == 10 )) && exit 0
printf 'bin\\crucysian-pilots.exe configure < _local\\linux\\pilots-draft.json > _local\\linux\\pilots-configure.txt 2>&1\r\n' | "$L/run-bat.sh" \
  || { tail -15 "$RUN/pilots-configure.txt"; rm -f "$RUN/pilots-draft.json"; echo "The player bot settings were not saved."; exit 1; }
rm -f "$RUN/pilots-draft.json"
[[ "$1" == off ]] && echo "Player bots: off." || echo "Player bots: on, count $1 (0 = automatic). They start with the server."
