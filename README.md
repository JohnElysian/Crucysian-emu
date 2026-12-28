<div align="center">

<img src=".github/hero.svg" width="100%" alt="Eve.Rust, Crucible build 360229. A sunrise seen from orbit over the curve of a dark planet. In Rust we trust.">

<br><br>

**A server for the EVE Online Crucible client, build 360229.**<br>
The original client, a modern Rust server, and a persistent universe that is yours alone.

<br>

<a href="https://github.com/JohnElysian/Crucysian-emu/archive/refs/heads/main.zip"><b>Download for Windows x64</b></a> &nbsp;&nbsp;·&nbsp;&nbsp;
<a href="linux/README.md"><b>Linux</b></a> &nbsp;&nbsp;·&nbsp;&nbsp;
<a href="#what-works"><b>What works</b></a> &nbsp;&nbsp;·&nbsp;&nbsp;
<a href="#get-started"><b>Get started</b></a> &nbsp;&nbsp;·&nbsp;&nbsp;
<a href="#under-the-hood"><b>Under the hood</b></a>

</div>

<br>

<a id="what-works"></a>
<h3 align="center">What already works</h3>

<img src=".github/works.svg" width="100%" alt="In the original client: login and creation (encrypted login, characters with portraits, Captain's Quarters); station life (ships, skills, agent missions, the market, chat, mail, corporations and contracts); warp and jump (undock, warp, gate jumps and docking, with pilots in view); fit and fight (lasers and missiles, pirates, CONCORD, mining and wrecks). Needs further testing: personal manufacturing, life in space (loot, salvage, wars, killmails, heat, police and customs). Planned features include drones, fleets, research, exploration and sovereignty.">

<h3 align="center">20 December 2026 · A busier New Eden</h3>

<p align="center">
Take a <b>Security</b> mission, haul cargo for a <b>Distribution</b> agent or build ships for the market.<br>
Enable <a href="tools/PlayerBots/README.md"><b>Player Bots</b></a> in Setup to meet pilots who mine, trade, run missions and form corporations.<br>
Open <code>PlayerBots.bat</code> on the host to follow a pilot, watch market activity or recall the population.
</p>

<p align="center"><sub>Security and Distribution missions have been played in the original client. Some encounters and payouts are reconstructed. Personal manufacturing and pooled shipyard funding still need wider playtesting.</sub></p>

<br>

<a id="get-started"></a>
<h3 align="center">Three steps to the undock</h3>

<img src=".github/journey.svg" width="100%" alt="Setup: open Setup.bat, it finds your client. Prepare: your server gets its own keys. Play: the universe wakes and you undock.">

<p align="center">
You need <b>Windows x64</b> and your own Crucible client, <b>build 360229</b>.<br>
On <b>Linux</b>, Crucysian and the client run with Proton: see <a href="linux/README.md">linux/README.md</a>.<br>
<b>Start with a fresh install on every PC.</b> Use an unmodified client and run <code>Setup.bat</code> in a new folder.<br>
Setup generates a new 2,048-bit server key. Leave older keys and prepared clients in their original folders.
</p>

<div align="center">

| Launcher | What it does |
| :--- | :--- |
| `Setup.bat` | Sets up everything on a new PC: checks it, finds or downloads your client, and creates your universe |
| `Start.bat` | Runs the server, and creates the universe on its first start |
| `Play.bat` | Opens a client connected to your server |
| `PlayerBots.bat` | Opens the host’s [pilot map, market activity and controls](tools/PlayerBots/README.md) |
| `Client Logs.bat` | Shows what the client is saying, live |
| `Tools.bat` | Opens the developer tools |

</div>

<p align="center">
<b>Want company in space?</b> After <b>Your universe</b>, turn on <b>Player Bots</b> to see the recommended total for this PC.<br>
The pilots use ordinary accounts and can attack human players by default. Choose <b>Change defaults</b> to adjust combat, trading and other activities.<br>
Paid AI starts off. See the <a href="tools/PlayerBots/README.md">Player Bots guide</a> for the economy, capacity and owner controls.
</p>

<p align="center">
<b>Build your first batch.</b> Follow the <a href="tools/PlayerBots/README.md#build-your-first-batch">station manufacturing guide</a> to turn ore into ammunition. You can do this with Player Bots switched off.
</p>

<p align="center">
<b>Playing with others at home?</b> Turn on <b>LAN</b> in Setup, then copy the new <code>ClientSETUP</code> folder to each joining PC<br>
and open <code>ClientSETUP.bat</code> there. It finds your server, gets a client and opens the game.
</p>

<p align="center"><sub>Setup keeps the client's encryption and signature checks switched on. Your server's keys live in <code>config/crypto</code>: keep them private, and keep them when you move the server.</sub></p>

<br>

<a id="under-the-hood"></a>
<h3 align="center">How it is built</h3>

<img src=".github/built.svg" width="100%" alt="Solar systems such as Jita, Amarr and Dodixie each run as one task that owns its ships, combat and dogma. Each CPU core runs one system at a time, and a system never runs on two cores at once; systems with work take turns on the cores. Every change goes through one writer into SQLite, and a reply waits until its change is saved. Reads run in parallel.">

<br>

<details>
<summary><b>The crates</b></summary>
<br>

| Crate | Its job |
| :--- | :--- |
| `domain` | Identities, shared rules and limits |
| `protocol` | The client's wire formats and sessions |
| `simulation` | Movement, bubbles and combat maths |
| `storage` | The SQLite authority and every transaction |
| `cache` | Reading the game data your client keeps in its cache |
| `lan` | Finding the server from other PCs at home, and letting only those in |
| `server` | Services, solar systems and the network |
| `tools` | The developer tools backend |
| `pilots` | Ordinary headless players, market decisions and the local owner console feed |

Database work never runs inside a solar system's tick, every queue is bounded, and
names, chat, mail and search work in every script.

The server, Player Bots, the tools and Client Logs ship ready-made in `bin`, built from this
source. To build the server and tools yourself, set `CRUCYSIAN_FROM_SOURCE=1` before
you open `Setup.bat` and `Start.bat`: Setup then gets the Rust toolchain and builds
them. Your universe is made from your own client by `bin/crucysian-builder.exe`, and
other PCs at home join through `bin/crucysian-client.exe`; both ship ready-made.

</details>

<details>
<summary><b>Configuration</b></summary>
<br>

Server defaults live in [`config/default.toml`](config/default.toml), explained in plain
comments. Setup saves its separate Player Bots choices in `config/pilots.json`. Put changes for one machine in `config/local.toml`, which git ignores. The
server listens on `127.0.0.1:26000`, and other PCs can reach it only over LAN, when you
turn that on.

The news on the character screen comes from [`config/patch-notes.json`](config/patch-notes.json).
Add the newest entry first; it appears within a minute.

</details>

<br>

<img src=".github/footer.svg" width="100%" alt="Eve.Rust Crucible. Built by Elysian.">

<p align="center">
Crucysian is meant as a fun, nostalgic trip back to Crucible, and it comes as is.<br>
It is yours to play, change and share, with credit to JohnElysian.<br>
It may never be used to make money, or to run a server for anyone outside your home,<br>
and what you do with it is your own responsibility. <a href="LICENSE">The licence</a> has the details.
</p>

<p align="center"><sub>
EVE Online and everything related to it are trademarks of CCP hf. Crucysian is an independent fan project:
CCP does not make, support or endorse it. Setup includes compatibility tables and requires a separate copy of the game client.
Login uses Unicode casing tables derived from CPython 2.7.1, under the <a href="LICENSES/CPython-2.7.1-LICENSE.txt">PSF licence</a>.
The programs are built with open-source <a href="LICENSES/Rust-crates.txt">Rust crates</a>, each under its own licence.
The banner is set in Geist and Instrument Serif, under the SIL Open Font License (<a href="LICENSES/Geist-OFL.txt">Geist</a>, <a href="LICENSES/InstrumentSerif-OFL.txt">Instrument Serif</a>).
</sub></p>
