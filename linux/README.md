# Crucysian on Linux

Crucysian's Windows programs (`bin/*.exe`) and the EVE Crucible 360229 client run on
Linux with **Proton**, from Steam. These scripts do what `Setup.bat`, `Start.bat` and
`Play.bat` do on Windows. Nothing needs to be compiled.

## What you need

- **Steam**, from your distribution or the Flatpak (`flatpak install flathub
  com.valvesoftware.Steam`). Open it once and log in.
- In Steam: **Library**, open the filter above the list, tick **Tools**, and install
  **Proton Experimental** and **Steam Linux Runtime 3.0 (sniper)**.
- `python3`, and to download the client: `curl` and 7-Zip (`p7zip-full` on
  Debian/Ubuntu, `p7zip` on Fedora/Arch).
- About 20 GB free if setup downloads the client.

## Set up (once)

Open a terminal in the extracted folder (usually `Crucysian-emu-main`) or your
Git checkout. You should see both `bin/` and `linux/`. Choose one setup command.

```bash
linux/setup.sh --download                 # downloads the client (5 GB) into Client/
# or, with a Crucible 360229 client you already have (the folder with bin/ExeFile.exe):
linux/setup.sh --client "/path/to/EVE 360229/Client"
```

Add `--bots N` to enable Player Bots, or `--bots 0` for automatic sizing.
**Bots can attack human players by default.** Use `--no-gm` to give the first
account ordinary player privileges and `--no-desktop` to skip menu entries.
Setup checks the client file by file, makes your server's keys (`config/crypto/`,
keep them private), builds the universe, seeds the market and adds **Crucysian**,
**Crucysian: menu** and **Crucysian: stop** to your application menu.

## Play

From the application menu (**Crucysian**), or:

```bash
linux/crucysian.sh start     # player bots, market and server (waits for 127.0.0.1:26000)
linux/crucysian.sh play      # opens EVE Crucible
linux/crucysian.sh status
linux/crucysian.sh bots      # the end of the player bots' log
linux/crucysian.sh logs server|pilots|console
linux/crucysian.sh stop      # closes the universe safely
```

Your account is created the first time you log in, with any name and password. The
first account that logs in is the game master (unless `--no-gm`).

**Full screen:** the client opens windowed the first time. From the second PLAY it
opens full screen at this screen's resolution. To change it (client closed):
`linux/crucysian.sh resolution` (this screen) or `linux/crucysian.sh resolution 1920 1080`.
Set `CRUCYSIAN_RESOLUTION` in `linux/config.sh` to `1920x1080`, or to `""` to leave the
client's own setting alone.

**Port 26000:** Crucysian listens on 127.0.0.1:26000. Another EVE server on the same
port must be stopped first; `start` tells you.

## Settings

Copy `linux/config.example.sh` to `linux/config.sh` (it stays out of git) to set the
client folder, Steam, Proton or the prefix by hand. By default:

| What | Where |
| --- | --- |
| Client | `Client/` in this folder (or the folder given to `--client`) |
| Proton prefix | Flatpak Steam: `~/.var/app/com.valvesoftware.Steam/data/crucysian-proton`; native Steam: `~/.local/share/crucysian/proton` |
| Universe | `runtime/crucysian.sqlite` |
| Logs | `runtime/logs/` (server, pilots), `_local/linux/` (start, console, Proton) |

## How it works (when something goes wrong)

- `run-bat.sh` writes a temporary batch file and runs it with Proton. The Crucysian
  folder is seen in Windows as **drive `K:\`**: under `Z:\` Wine shows the home folder
  as a junction (Steam's container mounts it) and the server refuses to start with
  *"client statistics ancestor is not an ordinary directory"*.
- Proton does not start a second program in a prefix while another one runs, so
  `start` runs **one batch file**, as `Start.bat` does: the player bots, a watcher and
  the server.
- The server only accepts connections from the original `ExeFile.exe` that **it can
  see** as a process. The client therefore runs in the server's Wine session: `play`
  leaves `_local/linux/play.request` and the watcher starts
  `crucysian-builder launch-client`. A client started any other way (another prefix, a
  Steam shortcut) fails to log in with "connection closed", and
  `runtime/logs/transport-*.ndjson` shows `program_refused`.
- `stop` sends SIGINT to the server (Wine turns it into Ctrl+C): it saves and closes
  the database; the market and the player bots follow.

### Change the number of player bots

With the server stopped: `linux/player-bots.sh 1000` (`0` lets Crucysian choose),
`linux/player-bots.sh off`, or `linux/player-bots.sh` to see the current settings
(attack_players, pvp, high_sec/low_sec/null_sec, always_online...).

### Start the universe again from scratch

With the server stopped, delete `runtime/` and run `linux/setup.sh` again. Characters
and accounts are lost.
