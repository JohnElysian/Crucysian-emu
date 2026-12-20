//! Pilots meet in their actual local channel and form organisations through
//! normal applications. Only this owner's confirmed pilot CEOs are advertised.
mod alliance;
mod directory;
mod organization;
pub(crate) mod yards;
use crate::{
    identity::{self, mix},
    pilot::{Career, Pilot},
    settings::now,
    wire::{Arg::*, Client, Session},
};
use anyhow::{Context, Result};
use crucysian_domain::ids::is_player_corporation;
use crucysian_storage::{alliances, player_corporations as corp};
use directory::{Company, Directory};
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
};

const CORP: &str = "corpRegistry";
const ALLIANCE: &str = "allianceRegistry";
pub(crate) const CORPORATION_FEE: f64 = corp::STARTUP_COST_MINOR as f64 / 100.;
// The registration charge is fixed. Leave enough for the founder to buy
// another skillbook, fit a replacement and keep running ordinary errands.
pub(crate) const FOUNDER_RESERVE: f64 = CORPORATION_FEE + 40_000.;
const ALLIANCE_FEE: f64 = alliances::ALLIANCE_COST_MINOR as f64 / 100.;

use crate::wire::checked_rows as application_count;

#[derive(Default)]
pub struct Memory {
    channel: Option<(i64, i64, i64)>,
    next_say: u64,
    next_meeting: u64,
    next_alliance: u64,
    last_line: String,
    generation: u64,
    next_support: u64,
    next_gift: u64,
    founded: i64,
    rejected: std::collections::HashSet<i64>,
    pub active_corp: i64,
}
impl Memory {
    fn needs_join(&self, s: &Session) -> bool {
        // Local membership follows the character across the server's ordered
        // gate transfer. No need for another full Local and corp directory.
        self.channel
            .is_none_or(|(_, corp, alliance)| (corp, alliance) != (s.corp, s.alliance))
    }
    pub fn arrived(&mut self, s: &Session, slot: usize) {
        self.channel = Some((s.system, s.corp, s.alliance));
        if self.next_say == 0 {
            self.next_say = now() + 45 + mix(slot as u64 ^ s.character as u64) % 650;
        }
        let meeting = now() + mix(s.character as u64) % 105;
        self.next_meeting = if self.active_corp == s.corp {
            self.next_meeting.max(meeting)
        } else {
            meeting
        };
        self.active_corp = s.corp;
    }
}

#[derive(Default)]
struct Radio {
    next: u64,
    probe_after: u64,
    lines: VecDeque<(u64, String, Option<i64>)>,
}
impl Radio {
    // Reserve the optional market lookup as well as the eventual send.
    // While an RPC is pending, other pilots in Local can do normal work.
    fn probe(&mut self, at: u64) -> bool {
        if at < self.next || at < self.probe_after {
            return false;
        }
        self.probe_after = at + 60;
        true
    }
    fn admit(&mut self, line: &str, order: Option<i64>, at: u64, mins: u32) -> bool {
        if self.next > at {
            return false;
        }
        self.lines
            .retain(|(when, _, _)| at.saturating_sub(*when) < 6 * 3600);
        if self
            .lines
            .iter()
            .any(|(_, s, id)| s == line || (order.is_some() && *id == order))
        {
            return false;
        }
        self.lines.push_front((at, line.to_string(), order));
        self.lines.truncate(360);
        self.next = at + u64::from(mins) * 60;
        true
    }
}
#[derive(Default)]
pub struct Network {
    directory: Mutex<Directory>,
    yards: Mutex<yards::Yards>,
    systems: Mutex<HashMap<i64, Radio>>,
}

/// Built from our own name fragments. Corporate names outlast a session.
fn company_name(seed: u64, alliance: bool) -> String {
    const ADJECTIVES: &[&str] = &[
        "North", "Bright", "Night", "Quiet", "Copper", "Outer", "Meridian", "Solar", "Iron",
        "First", "Indigo", "Winter", "High", "West", "Polar", "Hidden", "Black", "Dawn", "Twin",
        "Burning", "Far", "Pale", "Violet", "South",
    ];
    const NOUNS: &[&str] = &[
        "Current", "Finch", "Jetty", "Cairn", "Station", "Anchor", "Harbor", "Quarry", "Lantern",
        "Passage", "Drift", "Vector", "Hull", "Flare", "Ribbon", "Orchard", "Range", "Signal",
        "Port", "Horizon", "Cloud", "Ring", "Basin", "Reef",
    ];
    const TRADE: &[&str] = &[
        "Logistics",
        "Exchange",
        "Freight",
        "Survey",
        "Resources",
        "Trading",
        "Industries",
        "Salvage",
        "Transit",
        "Partners",
        "Metals",
        "Cooperative",
    ];
    const UNION: &[&str] = &[
        "Accord",
        "Pact",
        "Coalition",
        "League",
        "Assembly",
        "Union",
        "Compact",
        "Concordat",
    ];
    let pick = |v: &'static [&'static str], n| v[mix(seed ^ n) as usize % v.len()];
    format!(
        "{} {} {}",
        pick(ADJECTIVES, 33),
        pick(NOUNS, 67),
        pick(if alliance { UNION } else { TRADE }, 79)
    )
}
async fn name_and_ticker(
    c: &mut Client,
    n: u64,
    alliance: bool,
) -> Result<Option<(String, String)>> {
    let name = company_name(n, alliance);
    let method = if alliance {
        "GetSuggestedAllianceShortNames"
    } else {
        "GetSuggestedTickerNames"
    };
    let field = if alliance { "shortName" } else { "tickerName" };
    let reply = c.bound(CORP, method, vec![Text(name.clone())]).await?;
    let ticker = reply
        .rows()
        .find_map(|row| row.text(field).map(str::to_owned));
    Ok(ticker.map(|t| (name, t)))
}
fn say(seed: u64, job: Career, station: bool, ship_lost: bool, here: &str) -> String {
    let bank: &[&str] = if ship_lost {
        &[
            "Anyone selling a spare frigate?",
            "Time to find another ship.",
            "Looking for a hull nearby. Anyone have one?",
        ]
    } else if station {
        &[
            "o7",
            "Anyone else docked up here?",
            "Checking prices before I head back out.",
            "Anything worth hauling nearby?",
            "How are the belts today?",
            "How's traffic on the gates?",
        ]
    } else {
        match job {
            Career::Miner => &[
                "Any good ore left nearby?",
                "Anyone buying ore around here?",
                "How are mineral prices looking?",
                "Hope I brought enough cargo space.",
                "Quiet shift so far. o7",
            ],
            Career::Trader | Career::Hauler => &[
                "Any freight moving today?",
                "o7 haulers",
                "Who needs minerals?",
                "Any buyers for a small load?",
                "How's the route ahead?",
            ],
            Career::Scout => &[
                "o/",
                "Anyone seen much traffic?",
                "Keep an eye on your overview.",
                "What's moving through here today?",
            ],
            Career::Hunter | Career::Salvager => &[
                "Anyone need help clearing pirates?",
                "How busy are the belts?",
                "Any wrecks up for grabs?",
                "Fly safe o7",
                "Anybody else out hunting?",
            ],
            Career::Student => &[
                "o7",
                "What's worth training first?",
                "Anything going on today?",
            ],
        }
    };
    if !ship_lost && seed.is_multiple_of(7) {
        return format!("o7 {here}");
    }
    bank[seed as usize % bank.len()].to_string()
}
/// Mention only a personal order verified on the market in the current
/// system. Human chat, character names and free text never enter this line.
fn local_order(
    s: &crate::settings::Settings,
    system: i64,
    o: crate::market::book::Order,
    item: &str,
    seed: u64,
) -> Option<String> {
    if !s.local_chat
        || !s.market_chat
        || !o.usable()
        || o.id <= 0
        || o.ty <= 0
        || !o.active(now())
        || o.system != system
        || o.stock()
        || (o.bid && !s.buys())
        || (!o.bid && !s.sells())
        || item.is_empty()
        || item.chars().count() > 56
        || item
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | '&'))
    {
        return None;
    }
    let price = o.price();
    Some(match (o.bid, seed.is_multiple_of(2)) {
        (true, true) => format!("Buying {item} here at {price:.2} ISK each."),
        (true, false) => {
            format!("Anyone hauling {item}? I have a buy order here at {price:.2} ISK.")
        }
        (false, true) => format!("I listed {item} here for {price:.2} ISK each."),
        (false, false) => {
            format!("If anyone needs {item}, I'm selling some here at {price:.2} ISK.")
        }
    })
}

impl Pilot<'_> {
    pub async fn social(&mut self) -> Result<()> {
        let at = now();
        let s = &self.w.settings;
        let session = self.c.session.clone();
        let state = (session.system, session.corp, session.alliance);
        if self.memory.social.channel != Some(state) {
            self.w.fleet.signed_in(self.slot, &session);
            let m = &mut self.memory.social;
            if m.active_corp != session.corp {
                self.w
                    .fleet
                    .network
                    .directory
                    .lock()
                    .unwrap()
                    .withdraw(m.active_corp, session.character);
                m.next_meeting = at + 35;
                self.record.event(if is_player_corporation(session.corp) {
                    "Joined a player corporation"
                } else {
                    "Returned to an NPC corporation"
                });
            }
            if m.channel.is_some_and(|(_, _, old)| old != session.alliance) {
                m.next_alliance = at + 35;
                m.next_meeting = at + 35;
                if session.alliance > 0 {
                    self.record.event("Alliance membership active");
                }
            }
            m.active_corp = session.corp;
            if m.needs_join(&session) {
                identity::join(self.c).await?;
            }
            m.channel = Some(state);
        }
        if s.local_chat
            && session.system > 0
            && !self.record.interrupted()
            && self.memory.social.next_say <= at
            && !self.c.sight.me().is_some_and(|x| x.warping)
            && self.c.sight.incoming.is_empty()
        {
            self.speak().await?;
        }
        if (s.corporations || s.alliances)
            && self.c.session.station > 0
            && !self.record.interrupted()
            && self.memory.social.next_meeting <= at
        {
            self.memory.social.next_meeting = at + 180 + mix(session.character as u64 ^ at) % 80;
            Box::pin(self.meeting()).await?;
        }
        if yards::enabled(s)
            && is_player_corporation(session.corp)
            && self.memory.social.next_gift <= at
            && self.still_here(&session)
        {
            Box::pin(self.contribute(&session)).await?;
        }
        Ok(())
    }
    async fn speak(&mut self) -> Result<()> {
        let s = &self.w.settings;
        let at = now();
        let system = self.c.session.system;
        let seed = mix(self.c.session.character as u64 ^ at ^ self.c.sight.unread_chat as u64);
        self.memory.social.next_say = at + 60 + seed % 420;
        if !self
            .w
            .fleet
            .network
            .systems
            .lock()
            .unwrap()
            .entry(system)
            .or_default()
            .probe(at)
        {
            return Ok(());
        }
        let mut advert = None;
        if s.market_chat
            && s.trading
            && self.memory.trade.open_count() > 0
            && self.fit.ty != 670
            && seed.is_multiple_of(3)
            && self.c.session.station > 0
        {
            let orders = crate::market::book::own(self.c).await?;
            if self.record.interrupted() || self.c.session.system != system {
                return Ok(());
            }
            advert = orders
                .iter()
                .filter_map(|&o| {
                    let kind = self.w.chart.types.get(&o.ty)?;
                    if kind.civilian() {
                        return None;
                    }
                    if self.w.chart.station_system.get(&o.station) != Some(&system) {
                        return None;
                    }
                    local_order(s, system, o, &kind.name, seed).map(|line| (line, o.id))
                })
                .next();
        }
        let order = advert.as_ref().map(|(_, id)| *id);
        let line = advert.map(|(line, _)| line).unwrap_or_else(|| {
            say(
                seed,
                self.duty(),
                self.c.session.station > 0,
                self.fit.ty == 670,
                self.w.chart.system_name(system),
            )
        });
        if self.memory.social.last_line == line
            || self.record.interrupted()
            || self.c.session.system != system
        {
            return Ok(());
        }
        let at = now();
        let permit = self
            .w
            .fleet
            .network
            .systems
            .lock()
            .unwrap()
            .entry(system)
            .or_default()
            .admit(&line, order, at, s.chat_minutes);
        if !permit {
            return Ok(());
        }
        self.memory.social.next_say = at + u64::from(s.chat_minutes) * 60 + seed % 900;
        self.memory.social.last_line = line.clone();
        let response = self
            .c
            .service(
                "LSC",
                "SendMessage",
                vec![
                    identity::channel("solarsystemid2", system),
                    Text(line.clone()),
                ],
            )
            .await?;
        if !response.root().none() {
            return Ok(());
        }
        self.record.event(format!("Local · {line}"));
        self.c.sight.unread_chat = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn already_joined_local_follows_a_jump_but_organization_changes_need_membership() {
        let mut memory = Memory::default();
        let mut s = Session::default();
        s.system = 30000001;
        s.corp = 1000001;
        assert!(memory.needs_join(&s));
        memory.arrived(&s, 1);
        s.system += 1;
        assert!(!memory.needs_join(&s));
        s.corp += 1;
        assert!(memory.needs_join(&s));
        memory.arrived(&s, 1);
        s.alliance = 99000001;
        assert!(memory.needs_join(&s));
    }
    #[test]
    fn local_has_one_cooldown_per_system_and_no_recent_repeat() {
        let mut r = Radio::default();
        assert!(r.admit("o7", None, 100, 5));
        assert!(!r.admit("hello", None, 399, 5));
        assert!(!r.admit("o7", None, 400, 5));
        assert!(r.admit("hello", None, 400, 5));
        assert!(r.admit("o7", None, 22000, 5));
    }
    #[test]
    fn crowded_local_schedules_one_lookup_and_one_message() {
        let mut room = Radio::default();
        assert_eq!((1..=1000).filter(|_| room.probe(42)).count(), 1);
        assert!(room.admit("Trading ore", Some(8), 50, 30));
        assert!(!room.probe(1849));
        assert!(room.probe(1850));
        assert!(!room.admit("Another advert", Some(8), 1850, 30));
        assert!(!room.admit("Trading ore", Some(9), 1850, 30));
        assert!(room.admit("Another advert", Some(9), 1910, 30));
        assert!(room.admit("Trading ore", Some(8), 21650, 30));
    }
    #[test]
    fn reconnect_keeps_chat_and_management_cooldowns() {
        let mut s = Session::default();
        s.corp = 23;
        let after = now() + 2000;
        let mut memory = Memory {
            active_corp: 23,
            next_say: after,
            next_meeting: after,
            next_support: after,
            ..Memory::default()
        };
        memory.arrived(&s, 7);
        assert_eq!(
            (memory.next_say, memory.next_meeting, memory.next_support),
            (after, after, after)
        );
    }
    #[test]
    fn local_trade_tips_obey_channel_direction_and_verified_location() {
        let mut s = crate::settings::Settings::default();
        let order = crate::market::book::Order {
            id: 812,
            ty: 34,
            date: (now() as i64 + 11_644_473_600) * 10_000_000,
            cents: 241,
            system: 25,
            station: 42,
            quantity: 10,
            min: 1,
            bid: true,
            days: 3,
            ..Default::default()
        };
        let tip = |s: &crate::settings::Settings, order, name| local_order(s, 25, order, name, 0);
        assert_eq!(
            tip(&s, order, "Tritanium").as_deref(),
            Some("Buying Tritanium here at 2.41 ISK each.")
        );
        assert!(tip(&s, order, "<url>").is_none());
        assert!(tip(&s, order, "test\n/cmd").is_none());
        let expired = crate::market::book::Order {
            date: order.date - 4 * 86_400 * 10_000_000,
            ..order
        };
        assert!(tip(&s, expired, "ore").is_none());
        assert!(tip(&s, crate::market::book::Order { days: 365, ..order }, "ore").is_none());
        assert!(
            tip(
                &s,
                crate::market::book::Order {
                    system: 26,
                    ..order
                },
                "ore"
            )
            .is_none()
        );
        s.buying = false;
        assert!(tip(&s, order, "ore").is_none());
        let sale = crate::market::book::Order {
            bid: false,
            ..order
        };
        assert!(tip(&s, sale, "ore").is_some());
        s.selling = false;
        assert!(tip(&s, sale, "ore").is_none());
        s.selling = true;
        s.trading = false;
        assert!(tip(&s, sale, "ore").is_none());
        s.trading = true;
        s.market_chat = false;
        assert!(tip(&s, sale, "ore").is_none());
        s.market_chat = true;
        s.local_chat = false;
        assert!(tip(&s, sale, "ore").is_none());
    }
    #[test]
    fn company_names_have_human_lengths_and_lines_never_issue_commands() {
        for seed in 0..5000 {
            for alliance in [true, false] {
                let name = company_name(seed, alliance);
                assert!((5..=corp::MAX_CORPORATION_NAME).contains(&name.len()));
            }
            let line = say(seed, Career::Miner, false, false, "日本語");
            assert!(!line.starts_with('/') && line.len() < 90);
        }
    }
}
