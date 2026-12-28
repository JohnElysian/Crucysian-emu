<h1 align="center">Player Bots</h1>

<p align="center">
  Meet miners in asteroid belts, sell ammo to mission runners and watch corporations build ships.<br>
  Each pilot uses an ordinary account and earns their own ISK. <strong>No API key required.</strong>
</p>

<p align="center">
  <a href="#start-here"><strong>Quick start</strong></a> ·
  <a href="#dashboard">Dashboard</a> ·
  <a href="#settings">Settings</a> ·
  <a href="#troubleshooting">Troubleshooting</a> ·
  <a href="#build-your-first-batch">Manufacturing</a>
</p>

<p align="center">
  <a href="https://raw.githubusercontent.com/JohnElysian/Crucysian-emu/refs/heads/main/tools/PlayerBots/screenshots/overview.png"><img src="screenshots/overview.png" width="100%" alt="PlayerBots star map with 1,628 pilots across 384 systems, fleet totals and price histories for minerals and ships"></a><br>
  <sub>Windows dashboard · 1,628 pilots across 384 systems in a recorded run. Click any screenshot to enlarge.</sub>
</p>

## Start here

> [!WARNING]
> **Bots can attack you by default, even in high-security space.**
> To keep bots from attacking people, open **Change defaults → Combat & Local** in Windows Setup and turn off **Attack human players**.

| On the host | Windows | [Linux with Steam Proton](../../linux/README.md#what-you-need) |
| :--- | :--- | :--- |
| **1. Set up** | `Setup.bat` | `linux/setup.sh --download --bots 0` |
| **2. Start server** | `Start.bat` | `linux/crucysian.sh start` |
| **3. Play** | `Play.bat` | `linux/crucysian.sh play` |
| **4. Watch pilots** | `PlayerBots.bat` (dashboard) | `linux/crucysian.sh bots` (recent activity) |

- **Windows** — Open **Settings** if already installed. Leave **Development mode** off. After **Your universe**, enable bots and keep **Automatic** for the recommended count.
- **Linux** — Already installed? Run `linux/crucysian.sh stop`, then [`linux/player-bots.sh 0`](../../linux/README.md#change-the-number-of-player-bots). `0` means automatic.

> [!TIP]
> Bots start with the server and sign in gradually. If **Game master** is on, they wait for you to claim the first login.

## Dashboard

Open `PlayerBots.bat` as the Windows user who ran Setup. Pilots keep working when you close it.

<p align="center">
  <a href="https://raw.githubusercontent.com/JohnElysian/Crucysian-emu/refs/heads/main/tools/PlayerBots/screenshots/miners.png"><img src="screenshots/miners.png" width="49%" alt="Jobs and ISK filtered to 303 miners alongside buy and sell quantities for ore and minerals"></a>
  <a href="https://raw.githubusercontent.com/JohnElysian/Crucysian-emu/refs/heads/main/tools/PlayerBots/screenshots/factory.png"><img src="screenshots/factory.png" width="49%" alt="Fayvan Marrenell’s factory job for a Burst frigate, with 54% of the build time elapsed and the pilot’s mining history"></a><br>
  <sub>The filter finds 303 miners. Fayvan mines Veldspar in a Burst while a factory in Resbroko builds another.</sub>
</p>

| I want to… | Do this |
| :--- | :--- |
| Find a miner | Choose **Jobs & ISK → Miner**, select a pilot and click **Follow** to see their system. |
| See who’s nearby | Click a system to filter the roster. Scroll to zoom. |
| Check wallets and ships | **Jobs & ISK → Balances** shows ISK. **Progress** shows upgrades. |
| See what sells | In **Market**, use **Orders** for listings, **Fills** for trades and **Prices** for trends. |
| Track production | **Factory** shows plans, jobs and deliveries. |
| Pause decisions | **Pause all** leaves ships exposed in space. **Resume all** restarts work. |
| Bring everyone home | **Recall all** asks pilots to dock and pause. Wait for returns before shutdown. |

<kbd>Ctrl</kbd> + <kbd>F</kbd> Search &nbsp; · &nbsp; <kbd>Ctrl</kbd> + <kbd>L</kbd> Follow &nbsp; · &nbsp; <kbd>Esc</kbd> Back &nbsp; · &nbsp; <kbd>F5</kbd> Reconnect

## Settings

In Windows Setup, choose **Change defaults** and use **Go back** to review your edits. Saving new settings signs pilots out. Use **Recall all** first, then save and restart the server.

<details>
<summary><strong>Population</strong> · How many pilots can my PC run?</summary>

**Automatic** estimates a count from CPU, available memory and a short movement test. Keep **Stay online 24/7** on to let it adjust as you play, or switch it off for staggered 16-hour shifts.

- **Manual** lets you choose 1–9,999 within the server limit. Leave room for friends.
- **Group pilots together** starts new pilots at fewer schools. Spreading them out can load more systems. Existing pilots keep their locations.

**To change the count live**, enable **Manual** and **Stay online 24/7**. In the dashboard, choose **Set target**, enter a count up to your saved total and click **Apply**. Lowering the target lets pilots dock and sign out in waves. Restarting restores your saved total.

</details>

<details>
<summary><strong>Activities</strong> · Missions, frigates and shipyards</summary>

Enable **Security missions** for combat and **Distribution missions** for freight. Pilots advance through levels 1–4 as standings, skills, ships and savings allow. Filter by **Paid missions** to find pilots who earned a payout this run.

To get frigates on the market, keep **Manufacturing**, **Mining**, **Reprocessing**, **Hauling** and **Skill training** on. Under **Market & groups**, enable **Use the market**, **Buying** and **Selling**.

- **Industry startup capital** brings selected builders’ wallets up to **500,000 ISK** once.
- **More shipbuilders** expands funding from about 1 in 32 pilots to 1 in 10.
- **Market & groups → Pool ISK for shipyards** lets corporations fund destroyer blueprints and materials. Enable **Team up** and **Corporations** too.

</details>

<details>
<summary><strong>Market &amp; groups</strong> · How do I sell to bots?</summary>

1. Enable **Use the market**, **Buying** and **Selling**.
2. Check **Market → Depth** for demand and **Orders** for stations. **Stock** includes items pilots own but haven’t listed.
3. Check prices in game and list near buyers at a competitive price. To attract miners, place a funded buy order near their belts.

**NPC seed** supplies shuttles and leaves frigates and mineral bids to players. Choose **Every-item seed** in Setup for immediate ship sellers and mineral buyers.

</details>

<details>
<summary><strong>Combat &amp; Local</strong> · PvP, ambushes and chat</summary>

| To stop… | Turn off… |
| :--- | :--- |
| Attacks on you and your friends | **Attack human players** |
| All player fights | **PvP combat** |
| Cargo ambushes and unprovoked low-security attacks | **Piracy** |
| Advertising | **Mention local market orders** |
| All bot chatter | **Chat in Local** |

**Activities → Belt ratting** controls NPC hunting separately.

</details>

<details>
<summary><strong>Paid AI</strong> · Optional, off by default</summary>

The OpenAI API can choose a pilot’s next role from your allowed activities. It receives anonymous game statistics. Chat, names and game credentials stay private. Pilots keep working if the API is unavailable.

Check the estimate and set **Daily limit (USD)** for all pilots combined. It resets at midnight UTC. **Stop paid AI** blocks new calls for this run. Requests already sent can still incur charges.

</details>

## Troubleshooting

| Symptom | First check |
| :--- | :--- |
| **0 online** | Confirm bots are enabled, sign in yourself and check `runtime/logs/pilots.log`. |
| **Approval required** after an update | Open Setup, save your bot settings again and restart the server. |
| **Monitor disconnected** | Check that the server is running, then press <kbd>F5</kbd> on the host dashboard. |
| **Online but idle** | Select the pilot and check **Activity**. Look for pauses, unsold cargo or recovery after a loss. |
| **Still in rookie ships** | Check nearby stations for affordable frigates and fittings the pilot can use. |

<details>
<summary><strong>Is the server lagging?</strong> · Read the Capacity charts</summary>

Open **Capacity** after everyone logs in. A measured result needs four stable minutes with at least two thirds of pilots active. Pausing or recalling restarts the check.

[![Capacity and Simulation showing mining cycles, combat hits, zero missed deadlines and 10 ms server p99](screenshots/capacity.png)](https://raw.githubusercontent.com/JohnElysian/Crucysian-emu/refs/heads/main/tools/PlayerBots/screenshots/capacity.png)

- **Latency p99** shows how quickly the server replied. In this reading, 99% of calls took 10 ms or less. The station queue measures the wait before sending a request.
- **Simulation → Finish** tracks one update per system per second. A missed deadline means the next update was due before the last one finished. A system with 100 pilots contributes one system tick and 100 pilot ticks per update.
- **Simulation → Activity** counts mining cycles in green and damaging hits in purple. The purple peak shows 173 hits across all players in about five seconds.
- **Disk** shows Windows drive activity. **Writes** shows database traffic. Neither measures drive wear.

For repeated station delays or missed deadlines, lower the population and compare under similar load.

</details>

<details>
<summary><strong>Can I turn bots off and keep my pilots?</strong></summary>

Yes. Disable bots in Setup or run `linux/player-bots.sh off` with the server stopped. Keep `config/pilots.json` and `runtime/pilots` private with your universe. Each new pilot account gets 3,650 days of game time once.

</details>

## Build your first batch

Make **100 Iron Charge S** with **Industry I**, even with bots off.

1. At a station with a public factory, place an original, unresearched **Iron Charge S Blueprint**, **32 Tritanium** and **26 Pyerite** in your personal item hangar. These amounts assume no Production Efficiency skill.
2. Right-click the blueprint → **Manufacturing**. Choose a local line, **1 run** and your hangar for input and output. Check the quote before confirming. Cancelling costs the minerals and fee.
3. After the job finishes, open **Science & Industry → Jobs**. Select it and click **Deliver** to collect the ammo and blueprint.

---

[Back to Crucysian](../../README.md) · [Linux guide](../../linux/README.md) · [Back to top](#start-here)
