# Client Logs

Double-click **Client Logs.bat** (Emulator root) for the viewer. With no
arguments it opens the native Rust viewer in `viewer/` (eframe/egui on wgpu,
built on first use with `cargo build --release --offline` in that folder). It
runs the persistent `ClientLogsListener.exe --reliable-live` receiver for
version 7 LogServer shared memory and LogLite TCP on loopback port 3273, and
serves the same current-user live-inspection pipe (`ReadLive.ps1`). If an
original developer viewer already owns the inputs, it mirrors that viewer's
pipe instead. Nothing is saved automatically; scrollback stays in RAM (raw
lines in deflated pages) until the viewer closes. **Export** saves every retained
record since **Clear view**, regardless of search, severity or client filters.
It also includes records received while the list is paused.

Clients are started with **Play.bat** (Emulator root), exactly as a player
starts them; the viewer hears every client on this PC by itself. The old WPF
viewer and its isolated two-client test launcher were retired on 7 November
2026 (kept under `_local/superseded/2026-11-07-isolation-and-wpf-viewer`).

## Using the viewer

- Two views over one live session: **Monolith** (default) and **Event
  Horizon**, switched by the corner toggle. Switching only changes what is
  drawn; feed, scroll position, selection, filters and search carry on.
- The five totals are also the level filter. Search covers messages and
  channels (`/` or Ctrl+F). **All clients** lists running clients, by executable
  and PID. Closed clients leave the picker and Event Horizon satellites on the
  next process refresh; their records remain in **All clients** and in exports.
  Selecting a client that later exits returns the view to **All clients**.
  Event Horizon also filters by clicking a satellite.
- Click a row for details (Blue traces are structured). **Copy event** copies
  the same text as before. Arrow keys, Page Up/Down, Home/End and Esc work.
- **Pause** freezes the list while records keep arriving. **Clear view** resets
  every total. **Follow latest** turns off when you scroll up.
- Closing the window while it owns the listener leaves it in the tray;
  **Quit Client Logs** is refused while legacy clients are attached or an
  export is running. A second launch brings the existing window forward.
- **Animations** honours the Windows animation setting; ambience pauses while
  hidden or minimised, and row arrival motion stops above 40 events/s.
- Measured 7 November 2026 with a live modern client connected: 50,000
  LogLite events/s for 100 s (5.0 million events) with 49 view switches; all
  delivered and displayed with no backlog when the flood stopped; window
  message latency p50 7.5 ms, p99 17.4 ms, max 27.6 ms (event storage is
  chunked, so growth never copies the session); viewer 27% of one core;
  ~2.33 GB private at 5.0 million events. At 10,000/s (2.05 million): p99 16.7 ms, max 19.3 ms.
No original client files are modified for logging. Controlled launches retain
small lifecycle and ACL-recovery receipts so interrupted runs can be recovered;
those receipts are separate from client log records. Bounded crash diagnostics
are also retained on failure. Neither is a saved client capture.

The native inputs share one ordered live feed. Legacy frames come from the
original Windows `EVE` device. The LogLite receiver uses the Windows frame
layout in [CCP's EveLogLite source](https://github.com/ccpgames/EveLogLite/blob/037b5c106a6cd56a0d3b41b5829ad51b70567d22/src/logmodel.cpp)
and reassembles continued messages per TCP connection. Each logical event
has a 128 KiB message limit, with a visible marker if the limit is reached.
The receiver retries an occupied input while continuing to capture from the
available input. Hover over the listener status for its startup details.

## Collector and explicit recording

Build the normal viewer's collector with `build.bat`. Its executable is
`target\release\ClientLogsListener.exe`. The PID-scoped research binary
`target\release\ClientLogs.exe` is built separately for a reviewed pin update.
It uses the Windows GUI subsystem and emits NDJSON through an inherited stdout
pipe. A caller must drain that pipe. Authorize the actual target PID explicitly:

```text
ClientLogs.exe --pid 1234 --reliable-live
```

Only an explicit `--log-dir` enables file recording. The directory must already
exist privately within `_local` under the working directory:

```text
ClientLogs.exe --pid 1234 --reliable-live --log-dir _local\client-logs
```

Explicit recording uses four 16-MiB active slots and preserves closed segments
before reuse. Disk-space and output failures are reported. The read-only CLI
follower and `--history` modes remain developer options for deliberately recorded
captures; the normal viewer does not load them automatically.

Start the listener before resuming the target and wait for `ready`. This means
the listener is ready, not that the client attached. An existing `EVE` device is
an error. No network connection is opened. The collector keeps draining until
all authorized processes exit, then performs a final drain. Stopping the sole
reader early can leave a client producer waiting for its shared buffer.
A stdin line `{"v":1,"type":"stop"}` requests shutdown; it is deferred while
an authorized target is alive.

## Feed and evidence

The feed is NDJSON v1. Use `(session_id, seq)` as a record cursor. Records include
receive time, native performance-counter ticks, PID, kind, severity, channel and
message. Native counter ticks are not a proven UTC timestamp; no thread ID is
invented. Only authorized PIDs are emitted. Unknown record kinds are counted and
withheld where their PID location has not been verified.

Sequence numbers are assigned before queueing. Terminal status reports upstream,
live and, when enabled, file losses separately; the controller reports relay loss.
A complete file capture does not establish complete live delivery. Queue-full
losses and broken output are visible, not reported as successful delivery.
Common labeled secrets are masked heuristically; treat the complete feed as private.

The latest focused RAM regression read the actual 32,701-record capture and
compared every retained raw record exactly. It verified Clear resets all totals,
the next arrival is counted once, and no display-index file is created. The
previous disk-backed GUI was also visually checked with all 32,701 records and
matching severity totals before this RAM change. The next native client run delivered the actual station and wallet logs through
the live-only path; its session has no automatic capture directory. Clear was
visually checked against that real feed and reset every total.

Developer inspection reads the same RAM records through a current-user Windows
named pipe. It opens no HTTP listener and saves no records:

```powershell
.\ReadLive.ps1 -Since 1234 -Limit 256
```

Each response has `feed_start`, original record lines, then `feed_end` with its
next sequence cursor. The first request defaults to recent rows; `-Oldest`
requests the available beginning. Responses are limited to 1,024 records and
1 MiB, and report whether more remain. Clear's sequence boundary also applies
to inspection. Restarting the viewer changes `session_id`; start a fresh cursor.
