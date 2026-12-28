#!/usr/bin/env bash
# Crucysian (EVE Crucible 360229) on Linux with Proton: what Start.bat and Play.bat do.
# Usage: crucysian.sh start | stop | status | play | bots | resolution [W H] | logs [server|pilots|console]
set -uo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"
C="$CRUCYSIAN_DIR"
mkdir -p "$C/runtime/logs"

# Windows processes under Wine: their command line starts with the .exe path.
winpid() { pgrep -f "^(K:\\\\)?bin\\\\$1\\.exe" | head -1; }
server_pid() { winpid crucysian-server; }
pilots_pid() { winpid crucysian-pilots; }
port_busy() { ss -ltn 2>/dev/null | grep -q "127.0.0.1:26000 "; }

start() {
  if [[ -n "$(server_pid)" ]]; then echo "Crucysian is already running."; return; fi
  if port_busy; then
    echo "Port 26000 is in use by another program (another EVE server?). Stop it first: Crucysian needs that port."; exit 1
  fi
  if [[ ! -f "$C/_local/setup/state.json" ]]; then
    echo "Crucysian is not set up yet. Run: linux/setup.sh"; exit 1
  fi
  echo "Checking the universe and starting (player bots, market, server)..."
  : > "$RUN/start-status.txt"
  rm -f "$RUN/play.request" "$RUN/server.running"
  # A watcher inside the server's Wine session starts the client when "play" asks.
  # The client MUST run in that session: the server checks which program opens each
  # connection and only accepts the original ExeFile.exe it can see.
  printf '%s\r\n' '@echo off' ':loop' 'if not exist _local\linux\server.running exit /b 0' \
    'if exist _local\linux\play.request (del _local\linux\play.request & start "" /b cmd /c "bin\crucysian-builder.exe launch-client > _local\linux\play.txt 2>&1")' \
    'ping -n 2 127.0.0.1 >nul' 'goto loop' > "$RUN/watch.bat"
  # One batch file, as Start.bat: Proton does not start a second program in the same
  # prefix while one is open, so the bots, the watcher and the server go together.
  cat <<'BAT' | setsid "$L/run-bat.sh" >/dev/null 2>&1 &
bin\crucysian-builder.exe universe --config config\default.toml > _local\linux\universe.txt 2>&1
if errorlevel 1 (echo universe> _local\linux\start-status.txt & exit /b 1)
bin\crucysian-server.exe --config config\default.toml --check > _local\linux\check.txt 2>&1
if errorlevel 1 (echo check> _local\linux\start-status.txt & exit /b 1)
if exist runtime\logs\server.log for %%F in (runtime\logs\server.log) do if %%~zF GTR 10485760 move /y runtime\logs\server.log runtime\logs\server.old.log >nul
if not exist config\pilots.json goto server
if exist runtime\logs\pilots.log for %%F in (runtime\logs\pilots.log) do if %%~zF GTR 10485760 move /y runtime\logs\pilots.log runtime\logs\pilots.old.log >nul
bin\crucysian-pilots.exe prepare 2>> runtime\logs\pilots.log
if errorlevel 1 (echo bots> _local\linux\start-status.txt & goto server)
start "" /b bin\crucysian-pilots.exe run <nul >> runtime\logs\pilots.log 2>&1
:server
echo on> _local\linux\server.running
start "" /b cmd /c _local\linux\watch.bat
bin\crucysian-server.exe --config config\default.toml --no-animation <nul > _local\linux\console.txt 2>> runtime\logs\server.log
del _local\linux\server.running
BAT
  local t0=$SECONDS
  for _ in $(seq 1 600); do
    if port_busy; then echo "Crucysian: OK (127.0.0.1:26000)"; return; fi
    case "$(tr -d '\r ' < "$RUN/start-status.txt" 2>/dev/null)" in
      universe) echo "The universe is missing or damaged. See $RUN/universe.txt (linux/setup.sh builds it)."; exit 1 ;;
      check) echo "Crucysian cannot start:"; tail -12 "$RUN/check.txt"; exit 1 ;;
      bots) echo "(The player bots could not start: see runtime/logs/pilots.log. The server keeps going.)"
            : > "$RUN/start-status.txt" ;;
    esac
    if (( SECONDS - t0 > 240 )) && [[ -z "$(server_pid)" ]]; then
      echo "Crucysian stopped while starting:"; tail -12 "$C/runtime/logs/server.log" 2>/dev/null; exit 1
    fi
    sleep 2
  done
  echo "Crucysian did not open its port after 20 minutes. See $C/runtime/logs/server.log"; exit 1
}

stop() {
  local p; p=$(server_pid)
  if [[ -z "$p" ]]; then echo "Crucysian: already stopped."; else
    echo "Closing the universe safely..."
    kill -INT "$p"   # Wine turns it into Ctrl+C: the server saves and closes
    for _ in $(seq 1 60); do kill -0 "$p" 2>/dev/null || break; sleep 1; done
    if kill -0 "$p" 2>/dev/null; then echo "It did not close in time; forcing it."; kill -TERM "$p"; sleep 3; fi
    echo "Crucysian: stopped."
  fi
  p=$(pilots_pid); if [[ -n "$p" ]]; then sleep 5; kill -0 "$p" 2>/dev/null && kill -INT "$p"; fi
  return 0
}

status() {
  [[ -n "$(server_pid)" ]] && echo "server: running" || echo "server: stopped"
  [[ -n "$(pilots_pid)" ]] && echo "player bots: running" || echo "player bots: stopped"
  pgrep -if 'exefile\.exe' >/dev/null && echo "EVE client: open" || echo "EVE client: closed"
}

resolution() {
  if pgrep -if 'exefile\.exe' >/dev/null; then echo "Close the EVE client first."; return 1; fi
  python3 "$L/set-resolution.py" "$CRUCYSIAN_PREFIX" "$@" && touch "$RUN/resolution.done"
}

# Full screen at CRUCYSIAN_RESOLUTION once, when the client has saved its settings.
first_resolution() {
  [[ -n "$CRUCYSIAN_RESOLUTION" && ! -f "$RUN/resolution.done" ]] || return 0
  local args=()
  [[ "$CRUCYSIAN_RESOLUTION" =~ ^([0-9]+)x([0-9]+)$ ]] && args=("${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}")
  if python3 "$L/set-resolution.py" "$CRUCYSIAN_PREFIX" "${args[@]}" >/dev/null 2>&1; then
    touch "$RUN/resolution.done"
  fi
}

play() {
  [[ -n "$(server_pid)" ]] && port_busy || { echo "Crucysian is not running. Start it with: $0 start"; exit 1; }
  if pgrep -if 'exefile\.exe' >/dev/null; then echo "The EVE client is already open."; return; fi
  first_resolution
  : > "$RUN/play.txt"
  touch "$RUN/play.request"
  echo "Opening EVE Crucible (the window takes a moment)..."
}

bots() {
  # Live status is in the Player Bots window on Windows; here, the end of their log.
  grep -v "slow statement\|slow wal" "$C/runtime/logs/pilots.log" 2>/dev/null | tail -n 25
}

case "${1:-}" in
  start) start ;;
  stop) stop ;;
  status) status ;;
  play) play ;;
  bots) bots ;;
  resolution) shift; resolution "$@" ;;
  logs) case "${2:-server}" in
          pilots) tail -n 60 -f "$C/runtime/logs/pilots.log" ;;
          console) tail -n 60 -f "$RUN/console.txt" ;;
          *) tail -n 60 -f "$C/runtime/logs/server.log" ;;
        esac ;;
  *) echo "Usage: $0 start|stop|status|play|bots|resolution [W H]|logs [server|pilots|console]"; exit 2 ;;
esac
