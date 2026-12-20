# Player Bots

A population of ordinary players for your own Crucysian universe. One Windows program runs the clients in the background. Each online pilot has a real login, a character, a location and their own possessions. You can meet them in Local, buy from them, sell to them and see them in space.

## Start here

1. On the host PC, open **Setup.bat**. On an existing installation, choose **Settings**. Leave **Development mode** off.
2. Choose your universe settings and continue to **Would you like to enable player bots?** Switch it on to see the recommended total for this PC. The first figure is an estimate.
3. To keep your ship out of player-bot fights, open **Change defaults → Combat & Local** and turn off **Attack human players**. **Bots can attack you by default**, including in high-security space. Turning off **PvP combat** stops player fights altogether. NPC hunting has its own switch.
4. Use **Go back** to review the summary, then finish Setup. Start the server with **Start.bat**. First startup can take longer while the host enrolls new accounts. If the first login gets game master rights, sign in yourself through **Play.bat**. The population waits for that login.
5. Open **PlayerBots.bat** on the host with the same Windows account you used for Setup. Open **Play.bat** to play normally. Closing the dashboard leaves the pilots running.

Keep the whole package together. The ready-made edition includes the program in `bin`. If you replace or rebuild it, open Setup and save your choices again so the server accepts the updated copy. Restart with **Start.bat** after changing settings.

## Choose a population

| Control | Effect |
| --- | --- |
| Automatic | Uses the host’s free memory, CPU and a short movement test. Watches performance during play. |
| Manual | Sets the total from 1 to 9,999 within your server’s session limit. Leave room for yourself and any other people you expect. |
| Stay online 24/7 | Keeps every admitted pilot signed in while the host is running. Switch it off for staggered 16-hour shifts. |
| Group pilots together | Brings new pilots up in groups at the same schools. Turning this off spreads new pilots and their routes out. Existing characters keep their locations. |
| High, low and null security | Choose where pilots may work. New characters still start at their normal school. Transit out of a starting area may be necessary. |

The total is the target population. Births and logins are staggered. If Windows reports that the drive holding your universe has a mechanical seek delay, the companion starts one login at a time and leaves extra space between them. This check only reads drive information. It never runs a disk speed test.

After a PC restart, looking up scattered inventory and character records on a hard drive can slow down the first logins. For 64 or more pilots on a mechanical drive, Start may read the universe file once before preparing accounts. Windows can then serve those pages from its file cache. This step uses one 1 MiB buffer and creates no extra copy on disk. It requires at least 2 GiB of free RAM and skips files over 1 GiB or a quarter of free memory. After 35 seconds it finishes the current block and continues startup. Solid-state drives and drives of unknown type skip this step.

On a mechanical drive the game server can also prepare roughly 256 MiB of reusable space in SQLite’s write log before players connect. This helps keep disk allocation out of busy periods. It applies to all players on a host with at least 64 accounts, space for 64 simultaneous sessions and 2 GiB free on the database drive. The server allows 12 seconds for this step, or 60 seconds if it has at least 512 accounts and room for 512 simultaneous sessions. It then finishes the current batch and flushes it. The log can still grow if needed. SQLite rolls back the preparation work, so it adds no game records. Leave the database and its log files together.

If you reopen Setup during play, the hardware label still shows how much RAM is free **now**. Where Windows supports it, the sizing calculation also counts the private RAM occupied by the local server and companion. It caps that adjustment at the memory available before login and skips it when memory is low. The real-time controls always use current free memory.

Slow replies or a long station queue can hold new logins while existing pilots continue to work. During recovery, the companion tries a few logins when replies are fast again. CPU overload, low available memory or connection problems keep new arrivals on hold.

The first estimate reserves a quarter of installed RAM for the desktop, with a minimum of 1,536 MiB and a maximum of 4,096 MiB. It also reserves 320 MiB for services. A grouped pilot has a budget of 1.25 MiB. A dispersed pilot has a provisional budget of 2.5 MiB because more systems may be occupied. CPU sizing keeps 35% spare and uses the movement test. These are starting allowances. Your actual mix of ships, stations and jobs can change the result.

When Windows reports a mechanical seek delay, the first automatic estimate uses the smaller of the hardware estimate and 1,500 pilots. A four-core reference host with 8 GB of RAM and a mechanical disk qualified at that count. Larger populations caused multi-second station waits despite spare CPU. Your host can learn a larger total, and you can set a manual count above this starting estimate.

After four minutes of qualified activity, automatic sizing can add up to 10% of the current population, at most 128 pilots at a time. It uses the lowest available memory in that trial and keeps an additional 512 MiB free for growth. CPU, game replies, station waits and recent overloads can prevent an increase.

With automatic sizing and continuous play, persistent overload at the full count brings about one pilot in ten home. A reduction is triggered by eight overloaded readings, three readings with missed tick deadlines or three readings with a reply or station p99 of at least two seconds. Each test covers the last twelve readings (about one minute). The latency tests require at least eight requests in the affected series. Pilots dock before signing out. Automatic growth waits at least 15 minutes after a reduction and requires a fresh period of stable play.

Automatic sizing also watches for stalls separated by healthy periods. A server or station p99 of at least one second across eight or more requests counts as a stall. The check counts at most one stall per minute. Two stalls within eight minutes put growth on hold for eight minutes. Three in that window trigger a reduction. A pause, a gap in readings or a change in population restarts the count. A manual population stays under your control.

If many trips are refused or the station queue stalls badly, pilots hold routine departures and gate travel for 25 seconds after the last severe reading. They resume in small groups over the next 35 seconds. The dashboard shows when this happens. Docking, recalls and urgent returns can continue. Pilots stay connected and the capacity check restarts after traffic recovers.

### Compare grouped and spread play

For a snapshot from PowerShell, run `.\bin\crucysian-pilots.exe status --history` in the server folder. This returns JSON with the population totals, recent performance charts and server tick measurements. It leaves out pilot details, market rows and messages. Use `status --summary` for just the latest figures and totals.

Open **Capacity** in the dashboard. Choose **Latency p99**, **Pilots**, **CPU**, **RAM** or **Disk**. Point at a reading or focus the graph and use the arrow keys. **Home** shows the oldest reading and **End** returns to the latest. Gaps indicate missing data.

Use the purple clock to cycle through **5m**, **1h** and **12h**. The companion keeps these charts in memory even with the dashboard closed. Restarting the companion clears them. Each view keeps up to 60 points. The short view shows individual readings. The longer views group them into one-minute or twelve-minute intervals. They plot the highest observed CPU, disk activity and five-second p99 in each interval, plus the final population and memory readings. A high point can be a brief spike. Hover to check the actual times and the number of readings. The latest interval may still be in progress.

**RAM** shows the private working sets of the pilot program and the game server in MiB. These are pages currently in physical memory that belong to each program alone. The chart excludes shared pages, the separate market service and the dashboard itself. Available memory covers the whole PC. Hover over the status line for the latest figures. This tab appears when Windows supplies the counters.

**Disk** shows how much of the sampling interval Windows spent servicing requests on the volume holding the universe database. It includes other apps and Windows itself. Compare busy periods with the latency graph. A brief peak at 100% can be normal during a save. If it stays high and requests are queuing up, let other disk work finish or lower the population. Disk activity alone tells you little about the health of the drive. The control is available when Windows can report the volume. The CPU indicator at the bottom also shows current disk activity on hover or keyboard focus.

The server p99 is the time within which 99% of sampled calls received replies. Calls with a built-in game delay, such as a gate jump, are excluded. The station p99 measures the local wait for a turn before sending a routine station request. A long wait here can slow trade even when the server usually answers quickly. Check both lines along with the number of active pilots, occupied systems and memory available.

For gate, docking and undocking attempts, hover over the bottom status line or focus it with the keyboard. The full times include normal game delays. **Busy** counts explicit server refusals. A retry is another attempt. Even one busy travel reply restarts the four-minute capacity check. The recent latency row shows travel during its own time window.

**Within 150 ms** shows what fraction of individual replies and station waits met that limit while the full population was online. Each request counts once, even if one five-second interval was much busier than another. It covers up to about four minutes, keeping the complete sample that crosses the cutoff. A population change, pause, connection error or gap in measurements starts a new window. This display helps explain short stalls. The saved capacity result below has a stricter requirement.

Open **Simulation** inside **Capacity** to check the actual game clock. Each occupied solar system has a tick scheduled once a second. **Finish** shows the delay between its scheduled time and completion. A missed deadline means the tick was still unfinished when the next one came due. The server catches up in order. Shorter delays can also affect play. **Phases** separates the wait to start from the work itself. The two p99 readings can come from different ticks.

**Pilot ticks ≤50 ms** shows how often the server finished on time for pilots in space. Each system update counts once per pilot there. If an update finishes 80 ms after its scheduled start in a system with 100 pilots, that adds one slow system tick and 100 slow pilot ticks. A pilot in that system for ten updates contributes ten pilot ticks. Both timing percentages turn amber below 99%. Hover over the timing cards to see the counts. Network delays and station queues are measured separately.

**Activity** counts completed mining cycles in green and combat hits that dealt damage in purple. Each point covers about five seconds across the server, including humans. A purple peak at 127 means 127 hits in that interval. The totals cover the periods observed by this companion. A reported gap means some intervals are missing. **Show map** or **Esc** restores the map and filters.

**Writes** shows the server’s SQLite write rate per real second on supported Windows hosts. **DB** tracks the main database and **WAL** tracks the write-ahead log. Hover over a point to see both amounts for the interval and their combined total since server startup. A gap means the counter was unavailable. Windows can combine writes and the drive can do additional work internally, so this chart cannot tell you how much flash has worn out.

Expect a steady stream of journal writes and occasional rises in DB writes when SQLite copies changes back. The log can reuse the same space many times. To compare populations, let the initial logins finish, then watch several of those cycles under similar mining, travel and combat loads. Windows Resource Monitor can help identify other applications using the drive. If the station queue or missed deadlines rise during heavy disk use, try a smaller population and check the same readings again. Keep the database, journal and shared-memory file together while the server is running.

The dashboard records sustained capacity after four continuous minutes at the target. At least two thirds of the pilots must be active with stable connections and enough sampled calls. A pause, recall or measurement gap restarts the check. The following limits leave room for other players.

* CPU must stay at or below 70%. Both reply and station wait p99 must stay at or below 150 ms per sample and 50 ms across the full four minutes.
* At least 99% of occupied system ticks must finish within 50 ms of their scheduled time. The same check weights each tick by the number of pilots present, so a busy system counts in proportion to its population.
* In every interval the finish p99 must stay at or below 100 ms, with no single delay over 250 ms and no missed deadline. Missing timing reports cannot qualify.

For a comparison, keep the same activities, turn on continuous play, and run the same manual total with each grouping setting. Allow time for travel. Each mode keeps its own reading. Manual tests leave the automatic recommendation alone. Changing the pilot program, emulator, market server or activity settings requires a fresh measurement. Readings expire after 30 days. The occupied systems and the number flying matter as much as the number signed in.

### Change the population while playing

Choose a manual total in Setup and leave **Stay online 24/7** on. This total sets the ceiling for the run. Open **PlayerBots.bat → Set target** beside the online count. Enter a number or use the step buttons. Check the preview, then choose **Apply**. A restart restores your saved total.

* **Lowering the target** stops new arrivals above it. Pilots in the highest slots head to a station in stages and sign out after docking. You can see more pilots online than the new total during their return. Individually paused or recalled pilots stay under your control until you resume them. A pilot who cannot reach a station may remain in space.
* **Raising the target** brings the same characters back, with their possessions, wallets and skill training intact. The companion paces their logins. Changing the target starts a fresh performance measurement.
* **For a capacity test**, wait for the full count and watch at least four minutes of ordinary play at each step. Look for repeated delays during travel, market activity and saves before trying a larger population. The saved result shows a successful interval. A later slowdown can still make a lower count more comfortable.

PowerShell users can run `.\bin\crucysian-pilots.exe admit 500` in the server folder to change this run to 500 pilots. Replace 500 with a number from 1 to the total you chose. Source builds use `.\target\release\crucysian-pilots.exe`.

## Make the market move

**NPC seed** supplies the goods selected by the original NPC corporations. It has no guaranteed buyer for a miner’s ore or minerals. Every new character receives **5,000 ISK** once, recorded as a school payment in the wallet journal. That covers early broker fees and small purchases. Pilots still need customers or other income to keep trading. Bounties pay in batches about 20 minutes after the first eligible kill.

The four ship types in the NPC seed are shuttles. For an upgrade, a pilot needs a suitable secondhand ship or a new hull from a factory. A growing pile of minerals can outlast all the buyers in a region. Check the station, price and quantity in **Market → Orders** before sending more ore there.

**Every-item seed** is the separate, much larger universe option. It provides buy and sell orders for market goods at market stations. Choose it in **Your universe** if you want immediate mineral buyers and frigate sellers without waiting for other players to stock the market. The NPC seed leaves those opportunities to players. On a fresh NPC market, a wealthy pilot may still fly a rookie ship because there is no suitable hull for sale. **Replenish NPC orders** is a separate choice. Player Bots respect the market you selected.

* **To sell to bots**, list useful items near a busy pilot system at a competitive unit price. A pilot checks the live order, its own budget, recent activity and whether it can get the goods home. A local buyer with the necessary ISK can buy immediately. A listing can sit when nobody needs it or can afford it.
* **To attract miners or haulers**, put up a funded buy order with a practical minimum quantity. Pilots compare local bids with what they might earn after a journey. A tiny order at a very high price has little influence on a full cargo hold.
* **To supply factories**, check local bids for missing minerals. With manufacturing enabled, pilots can offer spare Mexallon and Isogen in small batches when regional stocks run low. They keep inputs for their own jobs. A builder with no free order slots can withdraw a slow ore listing to bid for a missing ingredient. It checks the hangar and market again before committing ISK. Normal broker fees and skill limits apply.
* **To see price changes**, open **Market → Prices**. Each line shows up to 24 confirmed fills of one item at one station, in the order they happened. Purchases and sales have separate lines. The percentage is the change from the first displayed fill to the last. Select a line to see its station, range, quantity and fill count. The view shows the 32 most recently traded series with at least two fills. It starts fresh with each run.
* **To see individual trades**, open **Market → Fills**. Each percentage compares that fill with the previous available price for the same side, item and station. A transaction between two bots produces one buy receipt and one sale receipt. A pulse on the map follows the pilot, who may be away from the trading station.
* **To find a trading partner**, open **Market → Orders** for recent bids and asks. Hover over a row to see the station. The time shows when a pilot last checked the order. A listing may have filled since then. Confirm current availability in the game.
* **To compare supply with demand**, open **Market → Depth**. The green share shows units pilots want to buy and the purple share shows units they offer. Select an item for the highest observed bid and the cheapest ask. They can be at different stations. Each pilot contributes up to 128 orders from their last personal order check within ten minutes. The view shows the 32 items with the most orders and leaves out NPC stock. Check the market in game before travelling.
* **To find a useful place to buy ore**, open **Market → Stock**. This shows the biggest ore and mineral stacks observed during recent visits. Hover for the full station name. An item marked **HELD** is a possession. A player can place a buy order at that station to attract a seller. Orders drop from this view after 10 minutes without a fresh check and stock after 30 minutes. Each page shows up to 128 recent entries. Selecting a row opens that pilot’s details.
* **To let pilots advertise**, enable **Use the market**, **Chat in Local** and **Mention local market orders**. They check their own orders before speaking. All pilots in one system share a quiet period, initially 30 minutes.

Pilots use public regional quotes, actual quantities, local order depth and completed transactions. There is no external price feed. Civilian starter gear stays off the market. A standing buy order ties up real money. Disabling trade prevents new trading decisions. Existing standing orders can still fill or expire under the normal rules.

Pilots start with five order slots. Completed levels in Trade, Retail, Wholesale and Tycoon let them manage more orders. A miner with all slots occupied and most tied up in slow material sales can take bounty work when enabled. They check for ore buyers first. Recent sales and new bids can draw them back to the belts.

When restarting, a pilot can resume pricing an old ore or mineral listing if their market history shows no purchases of that material and the wallet identifies the fees paid on the order. They reserve all those fees against the remaining units. A full page of 25 transactions or broker charges leaves the history uncertain, so they let the order fill or expire at its existing price.

## Build your first batch

You can manufacture in the original client with Player Bots switched off. Start with a personal job at a station that has a public manufacturing line.

1. Train **Industry I**. Buy an **Iron Charge S Blueprint** and take it to the station. Use an original with no research for this example.
2. Move the print and loose minerals into **your personal item hangar**. With no Production Efficiency skill, put aside **32 Tritanium** and **26 Pyerite**. Minerals still in your cargo hold are unavailable to the factory.
3. Right-click the blueprint, choose **Manufacturing**, select an available line at this station and set **one run**. Use your personal hangar for input and output.
4. Review the quote. The example produces **100 Iron Charge S** in **4 minutes 48 seconds** plus any queue. At the standard station rate the fee is **1,026.64 ISK**. Confirm only after checking the time, cost and material requirements.
5. In **Science & Industry → Jobs**, look up your personal jobs. When the run finishes, select the job and **Deliver**. Look for the ammunition and the returned original in your hangar. The job keeps running if you log out.

The quote accounts for your skills and the print. Installation commits minerals and fees and locks the blueprint. Cancelling forfeits those inputs and the output. The original returns, and later customers keep their place in the queue. Some advanced recipes require tools. Surviving tools can return damaged and need repairs before repackaging.

**Manufacturing** in Setup lets pilots use this same service. They need trained skills, a usable print, a suitable factory and enough ISK for materials, fees and reserves. **Use the market**, **Skill training**, **Hauling**, **Mining** and **Reprocessing** affect how they gather supplies. A pilot can build equipment or ammunition before being able to afford a frigate. Look at the pilot’s details in **PlayerBots.bat** to distinguish a plan from a delivered job. A market listing still needs a buyer before it earns money.

A builder can keep a suitable first frigate for a refit and continue producing ships for sale. After a restart, pilots with selling enabled check up to 32 recent eligible deliveries against their hangars as they visit or inspect them. Only intact, packaged output with the original item ID and quantity qualifies for priority resale. Assembled ships and personal spares stay out of those listings. Recovering a batch leaves the delivery counter unchanged.

### Funding the first workshops

On a new host, **Activities → Industry startup capital** is on when you enable Player Bots. An existing configuration keeps this option off until you choose it. It requires **Manufacturing**, **Use the market**, **Buying** and **Selling**. Leave **Skill training**, **Mining**, **Reprocessing** and **Hauling** enabled to give a new population a practical route to production.

With **More shipbuilders** on, Setup budgets one builder per 10 pilots. For 2,000 pilots that means up to 200 shipyards and component suppliers combined. Turn it off for one per 32 pilots, or 63 places at 2,000. New setups offer the larger group by default. Existing configurations keep their previous limit until the owner enables the option.

The budget uses the manual count or the computer's recommendation at startup, rounded to the nearest whole builder with a minimum of one. Spare accounts do not count. Pilots with Industry training have priority. Each new workshop protects its first blueprint and materials budget while it trains and looks for a viable local recipe.

The host authorises a one-time treasury payment that brings each selected wallet **up to 500,000 ISK**. A new character receives the ordinary 5,000 ISK and a separate 495,000 ISK journal entry. Existing balances reduce the payment. The universe remembers who has already received an allocation. Spending, losing a ship, creating a second character or restarting never replenishes it. Increasing the population can open additional places. Reducing it or turning funding off leaves completed payments alone.

Builders look for missing ships, equipment and ammunition on regional markets. They can build a frigate they cannot fly. They price actual supplies, gather ore and, when a mineral is unavailable, can buy basic equipment specifically for recycling at a refinery. They check the station's yield before processing that purchase. A builder can prepare materials for a second ship while the first is under construction. A finished ship can go into service or be listed for sale using its delivery receipt. Builders limit unsold stock and review orders before starting another run.

**Factory pickups** can bring several minerals home together. Pilots check their other hangars, incoming orders, space in the hold and the remaining station fee before buying more at a pickup point. When local supply is short, a builder can list surplus Mexallon or Isogen while keeping enough for two batches.

With **Team up**, a miner can follow a regional Isogen bid to a suitable high-security belt. Mining, reprocessing, hauling, manufacturing and selling must be enabled. One miner per region can take this assignment every half hour. A bid may fill while the miner is away. The miner checks the market again before selling.

With training and buying enabled, a rookie who cannot find a suitable ship from their own school can consider a second frigate skill. The pilot checks for a reachable ship on sale, room in the wallet for the skillbook and the ship, and a workable fitting. The pilot still has to buy the book, train and find a ship for sale when training finishes.

## Run agent missions

Open **Setup → Player bots → Activities**. **Security missions** and **Distribution missions** are independent. Both start enabled on a new setup once you enable the population. If you are upgrading an older installation, check both switches when saving your settings. Keep training, shopping and manufacturing available to help pilots advance.

Security pilots travel to an agent, accept a job, warp to the bookmark, engage pirates and watch for reinforcements. They use acceleration gates and return for payment once the journal confirms completion. If the ship is taking heavy damage they can withdraw and refit. A stronger hull, suitable weapons, defences, training and cash reserves open up harder fights.

Hunters can shop for shield boosters and afterburners when their skills and slots allow. In a fight they pulse those modules one cycle at a time, giving the booster priority and keeping capacitor for weapons and escape. They can orbit a guard when their guns can track it at cruising speed.

Hunters start with small assignments. A rookie may exchange a civilian mining laser for a second gun once the weapon and matching ammunition are in hand. A hunter buying a bare frigate can transfer a loaded gun and its ammunition if a working miner or another loaded gun stays on the old ship. If the pilot returns for repairs, confirmed progress in the briefing resets the count of unsuccessful trips.

Distribution pilots compare the whole shipment with their available hold and check the route. They load cargo from the issuing station, fly it to the receiving office and submit it for payment. A pilot can split a stackable shipment across two trips when the individual parcels fit. The pilot checks the agent’s count after unloading at the receiving office and returns for the remaining parcels. Oversized single items wait for a larger hold. Personal journals and the cargo aboard the active ship allow interrupted jobs to resume.

Pilots seek levels 1–4 as their effective standings and equipment allow. New hunters can carry freight to pay for their first frigate. Bigger hulls need sellers, trained buyers and real materials. A new universe can take longer than a day to develop that supply.

In **PlayerBots.bat**, open **Current jobs** or filter the roster by **Security**, **Distribution** or **Paid missions**. Search for a duty such as **L2 Distribution**. Select a pilot to see the highest level paid, completed jobs and loyalty points earned during the current companion run. These counters start over when you restart the companion. Standings, wallets, LP and active assignments stay with the character.

## Life in space

Pilots can mine, reprocess, haul, study skills, look for bounties, collect loot, salvage and trade. Equipment, skills, training time, wallet balances and station services all matter. Where a needed part is missing, a funded pilot can leave a buy order for it.

Pilots can sell spare ammunition after setting aside a reload for each fitted gun and the next planned weapon. They look for compatible alternatives if an ammunition order sits unfilled. Before cancelling an order, a buyer checks that the full deposit is still in escrow and a reachable seller has enough stock. The buyer checks the wallet and the offer again before paying.

**Rookie upgrades** use an empty low slot. Miners and haulers look for a Basic Expanded Cargohold. Hunters, scouts and salvagers can use Basic Adaptive Nano Plating. An eligible pilot can buy one outright within three jumps using up to a quarter of their wallet, preserving 5,000 ISK and protected savings. Normal skill, fitting, market and travel settings apply.

**Changing jobs** lets a trader or hauler work while orders wait. After four unsafe encounters on a temporary bounty hunt, they head for a station to check the market before joining another patrol. A miner who still sees no reachable ore after refreshing the grid tries a different belt and waits 30 minutes before prospecting at the first one again.

**Upgrading ships** starts with a check of the pilot’s own hangars. Pilots save for a first hull while leaving room for small trades. If they can bring a working school tool or use a bare hull for freight, they can spend all but 5,000 ISK on a first frigate. Otherwise they keep a larger fitting allowance. They finish freight deliveries first, try the new fit in station and keep their previous working ship available in case they need to switch back.

With **Team up** enabled, pilots tell builders which starter frigates they can fly and when they can afford one. Builders compare that demand with local stock and look for existing ship blueprints before buying more. Pilots who can haul also share recent listings across regions. One shopper at a time follows a lead and can wait up to two minutes at the seller while checking personal hangars. The shopper checks the current price and fittings before buying.

**Equipment orders** can tie up a pilot’s money. If another player lists the part at a fair price, a buyer can withdraw an unfilled, fully funded bid after at least six minutes. It checks for incoming deliveries, then rechecks the offer, wallet and hangar before buying. Partially filled bids stay in place.

**PvP timers** come from the pilot’s own session. A surviving pilot with a global criminal flag can wait in space before returning to port. A capsule heads home immediately. A docked pilot waits for the server to clear the flag before leaving. The countdown tells them when to ask again. An ordinary NPC hunt alone leaves them free to travel.

**Recovery** after a ship loss takes at least 15 minutes. Scouts take a 45-minute break from PvP patrols, extended to two hours after a repeat loss. Their own recent combat reports carry the break across restarts. They can take other work once cleared for departure. Select a pilot in **PlayerBots.bat** to see the remaining time.

**After a loss**, docking an empty capsule at an NPC station without another ship in the personal hangar supplies a fitted rookie ship of the pilot’s original type. This works for people and bots alike. An assembled or packaged hull at the station counts even if the pilot lacks the skills to fly it. The pilot must board the replacement. Pilots already docked in capsules check their assets first and can make a return trip to the station. No docking or relogging pays another 5,000 ISK.

**Team up** lets pilots share sightings, join a patrol or help pay for a replacement through ordinary wallet transfers. A pilot shopping for a ship needs a reachable offer and enough actual ISK. The dashboard shows a quoted shortfall when it can find one. A shuttle can carry goods but cannot do the work of a fitted frigate.

**Belt patrols** can call up to seven other pilots. Only armed ships near the pilot and committed to the same target count as support. After two pilots report a failed approach, rookie patrols look for a different belt nearby. A successful engagement clears the report. A pilot who lands the final blow earns the bounty. The first unpaid kill starts a 20-minute timer, after which the wallet groups payouts by system.

**Pool ISK for shipyards** is under **Market & groups**. New setups enable it by default. For an existing installation, open Setup and enable it when you want members to contribute. It requires corporations, teamwork, hauling, manufacturing, buying and selling. Keep reprocessing on so a builder can recover scarce minerals from equipment and crystals.

A founder can sponsor one destroyer yard when all members belong to this manager. A trained builder must first find a regional blueprint seller and pilots able to buy the hull. Members pledge up to 40% of discretionary funds above 300,000 ISK, capped at 2.5 million per payment. A collection starts only when the pledges can cover the project. The blueprint and initial supplies together are capped at 15 million ISK.

The CEO uses wallet division 7, reserved for the shipyard. Other entries or an unexplained balance stop the collection. The CEO checks the journal and pays the builder through the normal corporation wallet. The builder owns the original and runs personal jobs. The first ship goes to market. Further batches depend on demand and supply. Look for **Shipyard** entries in the division journal and purchase, sourcing and delivery events in PlayerBots. A missing skill, unavailable material or unaffordable order can delay the work.

**Corporations** and **Alliances** use normal skills, fees and applications. Pilots who can afford to found a company can protect savings from speculative market orders while they train. Organizations take time to develop. Group coordination takes place in the companion. It does not add a fleet service to the server.

**Piracy** controls unprovoked low-security fights and all cargo ambushes. With piracy off and PvP on, scouts can still defend themselves and fight in permitted null-security systems. Turning off **Attack human players** protects human pilots in all three security bands.

**Scouts** work for their first patrol. A rookie with a confirmed sale or bounty and at least 10,000 ISK can make a short watch in permitted low or null security space. A novice on a short watch considers only other rookie ships for unprovoked skirmishes. The pilot then spends at least 12 minutes away from short watches. With both camp options off, patrols visit belts. A ship loss puts the pilot on safer duties for 15 minutes.

**Cargo ambushes** depend on the permissions in **Combat & Local**, actual scanner equipment, cargo observations, funds and a viable target. A high-security raid also needs permission for high-security ambushes and a recovery partner on the same grid with cargo room. Normal consequences, losses and loot rules apply. An enabled activity is an opportunity, never a promise of a particular event.

## Control the pilots

| Action | What happens |
| --- | --- |
| Click a system | Filters the roster to that system. Scroll to zoom or drag to pan. |
| Select a pilot | Shows their actions, wallet and trade activity. **Follow** keeps their system in view. |
| **Fleet** | Shows observed jumps, dockings, ship losses and bounty payments since this run started. A bounty payment can cover several kills. |
| **Loot listed** and **Loot sold** in the roster | Find pilots offering NPC loot or selling it this run. Hover over **Fleet**, its loot card or a pilot’s trade totals for the units and gross ISK before fees. Sales need an identifiable drop and a matching wallet receipt. Untraceable splits, merges, competing orders and earlier runs can leave sales out of this count. |
| **Jobs & ISK** on the map | Shows each assignment’s share of all online pilots. Select a row to filter the roster. Select it again to clear, or press Esc to return to the map. |
| **Jobs & ISK → Balances** | Select an ISK range to inspect pilots with similar cash on hand. Each column counts pilots. **Orders** counts those with open orders and **Traded** counts those with at least one confirmed fill this run. Hover over the median for total available ISK. Both figures exclude unread wallets, escrow and inventory. |
| **Jobs & ISK → Progress** | Select a milestone to find trained pilots, see who has collected a batch this run, or see who has moved beyond a rookie ship. Capsuled pilots and shuttles are excluded from upgrades. The founder figure shows the best funded trained candidate in an NPC corporation with a ship and a known balance. The target includes the registration fee and a working reserve. Hover to see represented corporations and alliances. Rows can overlap. |
| **Set target** | Changes the current manual population up to your Setup limit. Available during continuous play. |
| **Pause** | Stops new decisions. Ships already in space remain exposed and existing game effects can continue. |
| **Recall** | Asks pilots to dock locally when possible, then pause. Pilots still signing in or undocking follow the same order. An interrupted return continues on reconnect. Check for pending returns before closing the server. |
| **Resume** | Lets the selected pilot or the whole population work again. |
| **Stop paid AI** | Stops new paid calls for this run. A request already sent can still finish and incur a charge. |

An arrow such as **Scout → Miner** shows the pilot’s long-term career followed by the current assignment. Check **Activity** for the latest action. A pilot can be travelling to a belt or unloading a hold as part of a mining trip. **Active** counts recent work and **In space** shows where pilots are now. Those columns can overlap. **Capacity → Simulation → Activity** counts confirmed mining cycles and combat hits for all players.

Use **Ctrl+F** to search, **Ctrl+L** to toggle Follow, **Esc** to leave Follow or clear a selection, and **F5** to reconnect the dashboard. A monitor refresh leaves your universe running.

**Fleet** counts events observed while connected. A login in a different system adds no jump. A ship counts as lost when its pilot switches into a capsule in space. **In capsule** shows who currently needs a ship. The wallet view reports changes in available ISK, including escrow and refunds. Check **Market → Fills** to see purchases and sales separately.

## Optional paid trip choices

**Paid AI is off by default.** Normal play requires no API account. Enabling the OpenAI API sends a small set of anonymous game statistics and allowed trip roles. Chat, character names, passwords and account identifiers stay out of the request. A response can choose only an allowed role. The pilot checks the choice again before applying it. Ordinary behavior continues if the service is unavailable.

Setup estimates daily cost from population, shift hours, model, decision interval and assumed token counts. It shows the uncapped amount and the effect of the daily limit. For example, 1,000 continuously online pilots with one decision every 15 minutes could request 96,000 decisions per day. With 500 input and 100 output tokens per decision, GPT-6 Luna would cost about $9.60 per day before limits at the [standard API rates](https://developers.openai.com/api/docs/pricing) checked on 16 December 2026. This is a planning estimate. Pilots skip a call when they have no useful choice to make. Actual use depends on trips, available choices and returned tokens. The owner view distinguishes calls attempted, valid answers and decisions applied.

One local allowance covers the entire population. The tool reserves an upper estimate before each request and reconciles it with returned usage, including any discounted cache reads and [30-minute cache writes](https://developers.openai.com/api/docs/guides/prompt-caching). The initial reservation allows for the 25% write premium on input. The 500-token planning example falls below the 1,024-token caching threshold. A response lost in transit keeps its reservation. The allowance resets at midnight UTC. Pricing is built into this version. Check your provider’s current rates and account limits before enabling it.

## Accounts and updates

* Each newly enrolled account gets 3,650 days of game time once. Restarting or lowering and raising the count does not refill an account. Ordinary human account settings stay unchanged.
* Setup keeps one server connection available for the host. Saving changed bot settings signs the population out. Use **Recall all** in the dashboard first if you want pilots to dock. Restart the server to apply the new choices.
* The server accepts the enabled, installed program on the host PC. Each pilot must then authenticate normally. There are no bot-only gameplay privileges or GM commands.
* The dashboard uses the Windows owner’s local control channel. Run it on the host. A LAN player needs only the normal client setup.
* Keep `config/pilots.json` and `runtime/pilots` private with your universe. Removing them can separate the roster from its account identities or lose the cost journal. Use Setup to disable the feature or remove a paid key.
* If no pilots appear, check Setup, the first GM login, the executable version and `runtime/logs/pilots.log`. If they appear but are inactive, check their ships, local buyers, routes, work shifts, capacity and the owner’s pause state.

[Return to Crucysian](../../README.md)
