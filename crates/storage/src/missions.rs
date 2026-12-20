//! Security and Distribution assignments. The durable identity is (pilot, assignment id).
//! Security jobs require acknowledged kills. Deliveries require possession of
//! the issued cargo at the quoted destination. No client-supplied
//! location, price, kill count or standings value participates in settlement.
use super::{
    CharacterStateSnapshot, Error, Result, Storage,
    agent_journal::AgentJournalRequest,
    characters, id,
    npc_bounties::{self, BountyKill},
    player_corporations::{LedgerEntry, character_party, ledger_move, skill_level, treasury_party},
    standings::PersonalStanding,
};
use crucysian_domain::ids;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

mod delivery;
pub use delivery::{Cargo, Delivery, FreightChange};

pub const MINUTE: i64 = 600_000_000;
const WEEK: i64 = 7 * 24 * 60 * MINUTE;
const FREE_DECLINE: i64 = 240 * MINUTE;
const MAX_ACTIVE: i64 = 16;
const ACTIVE: &str = "state IN (1,2)";
const SELECT: &str =
    "SELECT id,character_id,agent,corporation,faction,station,system,level,mission,dungeon,
            targets,reward,bonus,points,bonus_minutes,expires,bonus_until,state,cleared,revision,
            destination,destination_system,cargo_type,cargo_quantity,cargo_singleton,destroyed_installations
     FROM agent_assignments";

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
        CREATE TABLE agent_assignments(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            character_id INTEGER NOT NULL REFERENCES character_agent_journal_initializations(character_id),
            agent INTEGER NOT NULL CHECK(agent>0),
            corporation INTEGER NOT NULL CHECK(corporation>0),
            faction INTEGER, station INTEGER NOT NULL, system INTEGER NOT NULL,
            level INTEGER NOT NULL CHECK(level BETWEEN 1 AND 5),
            mission INTEGER NOT NULL CHECK(mission>0),
            dungeon INTEGER NOT NULL CHECK(dungeon>=0),
            targets INTEGER NOT NULL CHECK(targets BETWEEN 0 AND 62),
            reward INTEGER NOT NULL CHECK(reward>0), bonus INTEGER NOT NULL CHECK(bonus>=0),
            points INTEGER NOT NULL CHECK(points>0), bonus_minutes INTEGER NOT NULL CHECK(bonus_minutes>0),
            offered INTEGER NOT NULL, expires INTEGER NOT NULL, bonus_until INTEGER NOT NULL DEFAULT 0,
            state INTEGER NOT NULL CHECK(state BETWEEN 1 AND 7),
            cleared INTEGER NOT NULL DEFAULT 0 CHECK(cleared>=0 AND cleared < (1 << targets)),
            revision INTEGER NOT NULL CHECK(revision>0),
            ended INTEGER, paid_bonus INTEGER NOT NULL DEFAULT 0,
            destination INTEGER, destination_system INTEGER,
            cargo_type INTEGER, cargo_quantity INTEGER, cargo_singleton INTEGER,
            CHECK(CASE WHEN dungeon=0 THEN targets=0 AND destination IS NOT NULL
                 AND destination_system IS NOT NULL AND destination>0 AND destination<>station
                 AND destination_system>0 AND cargo_type IS NOT NULL AND cargo_type>0
                 AND cargo_quantity IS NOT NULL AND cargo_quantity BETWEEN 1 AND 64
                 AND cargo_singleton IS NOT NULL AND cargo_singleton IN (0,1)
                 AND (cargo_singleton=0 OR cargo_quantity=1)
                 ELSE targets>0 AND destination IS NULL AND destination_system IS NULL
                 AND cargo_type IS NULL AND cargo_quantity IS NULL AND cargo_singleton IS NULL END),
            CHECK((state IN (1,2)) = (ended IS NULL)),
            CHECK(state<>3 OR cleared=(1 << targets)-1)
        ) STRICT;
        CREATE UNIQUE INDEX agent_open ON agent_assignments(character_id,agent) WHERE state IN (1,2);
        CREATE INDEX agent_expiry ON agent_assignments(expires) WHERE state IN (1,2);
        CREATE INDEX agent_declines ON agent_assignments(character_id,agent,ended DESC) WHERE state=4;
        CREATE INDEX agent_last ON agent_assignments(character_id,agent,id DESC);
        CREATE TABLE courier_parcels(
            item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
            assignment INTEGER NOT NULL REFERENCES agent_assignments(id)
        ) STRICT;
        CREATE INDEX parcels_by_assignment ON courier_parcels(assignment);
    "#)?;
    // Upgrade 45 in the same transaction. Keep ticket IDs, kill receipts,
    // timestamps and payouts intact without advancing character revisions.
    if tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='security_assignments')", [], |r| r.get::<_,bool>(0))? {
        tx.execute_batch("INSERT INTO agent_assignments(
            id, character_id, agent, corporation, faction, station, system, level, mission, dungeon,
            targets, reward, bonus, points, bonus_minutes, offered, expires, bonus_until,
            state, cleared, revision, ended, paid_bonus)
            SELECT id, character_id, agent, corporation, faction, station, system, level,
                mission, dungeon, targets, reward, bonus, points, bonus_minutes, offered,
                expires, bonus_until, state, cleared, revision, ended, paid_bonus
            FROM security_assignments;
            DROP TABLE security_assignments;")?;
    }
    tx.execute_batch(r#"
        CREATE TRIGGER assignment_created AFTER INSERT ON agent_assignments BEGIN
            UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id;
        END;
        CREATE TRIGGER assignment_changed AFTER UPDATE ON agent_assignments BEGIN
            UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id;
        END;
    "#)?;
    Ok(())
}

pub(super) fn migrate_installations(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("ALTER TABLE agent_assignments ADD COLUMN destroyed_installations BLOB
        CHECK(destroyed_installations IS NULL OR
              (dungeon>0 AND typeof(destroyed_installations)='blob' AND length(destroyed_installations)=32))")?;
    Ok(())
}

/// One bit per installation in plan order, independent of required ship kills.
/// The largest plan in the v2 catalog contains 217 such placements. An offer,
/// delivery or untouched encounter needs no storage for this field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Installations([u8; 32]);

impl Installations {
    pub fn contains(&self, slot: u8) -> bool {
        self.0[usize::from(slot / 8)] & (1 << (slot % 8)) != 0
    }
    pub fn insert(&mut self, slot: u8) {
        self.0[usize::from(slot / 8)] |= 1 << (slot % 8);
    }
    pub fn merge(&mut self, other: Self) {
        for (byte, mask) in self.0.iter_mut().zip(other.0) {
            *byte |= mask;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Agent {
    pub id: u32,
    pub corporation: u32,
    pub faction: Option<u32>,
    pub station: u32,
    pub system: u32,
    pub level: u8,
    pub distribution: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Terms {
    pub mission: u32,
    pub dungeon: u32,
    pub revision: u32,
    pub targets: u8,
    pub delivery: Option<Delivery>,
    pub reward: i64, // hundredths of ISK
    pub bonus: i64,
    pub points: i64,
    pub bonus_minutes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mission {
    pub id: i64,
    pub pilot: u64,
    pub agent: Agent,
    pub terms: Terms,
    pub expires: i64,
    pub bonus_until: i64,
    pub accepted: bool,
    pub cleared: u64,
    pub destroyed: Installations,
    pub cargo: Cargo,
}
impl Mission {
    pub fn complete(&self) -> bool {
        self.accepted
            && match self.terms.delivery {
                Some(d) => self.cargo.at_destination() == d.quantity,
                None => self.cleared == (1u64 << self.terms.targets) - 1,
            }
    }
    fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            pilot: r.get(1)?,
            agent: Agent {
                id: r.get(2)?,
                corporation: r.get(3)?,
                faction: r.get(4)?,
                station: r.get(5)?,
                system: r.get(6)?,
                level: r.get(7)?,
                distribution: r.get::<_, u32>(9)? == 0,
            },
            terms: Terms {
                mission: r.get(8)?,
                dungeon: r.get(9)?,
                targets: r.get(10)?,
                delivery: if let Some(station) = r.get(20)? {
                    Some(Delivery {
                        station,
                        system: r.get(21)?,
                        type_id: r.get(22)?,
                        quantity: r.get(23)?,
                        singleton: r.get(24)?,
                    })
                } else {
                    None
                },
                reward: r.get(11)?,
                bonus: r.get(12)?,
                points: r.get(13)?,
                bonus_minutes: r.get(14)?,
                revision: r.get(19)?,
            },
            expires: r.get(15)?,
            bonus_until: r.get(16)?,
            accepted: r.get::<_, u8>(17)? == 2,
            cleared: r.get(18)?,
            destroyed: Installations(r.get::<_, Option<[u8; 32]>>(25)?.unwrap_or_default()),
            cargo: Cargo::default(),
        })
    }
}

pub(crate) fn active(tx: &Transaction<'_>, pilot: i64, now: i64) -> Result<Vec<Mission>> {
    let mut q = tx.prepare_cached(&format!(
        "{SELECT} WHERE character_id=?1 AND {ACTIVE} AND expires>?2 ORDER BY id"
    ))?;
    Ok(q.query_map(params![pilot, now], Mission::row)?
        .collect::<rusqlite::Result<_>>()?)
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Inspect,
    Request(Terms),
    Accept(i64),
    Decline(i64),
    Quit(i64),
    Complete(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Current,
    Offered,
    Accepted,
    Declined,
    Quit,
    Completed,
    Expired,
    TooMany,
    Standing,
    DockFirst,
    Outstanding,
    Stale,
}

#[derive(Debug)]
pub struct Response {
    pub outcome: Outcome,
    pub assignment: Option<Mission>,
    pub free_decline: i64,
    pub loyalty: i64,
    pub balance: Option<i64>,
    pub earned: i64,
    pub bonus: i64,
    pub standings: Vec<PersonalStanding>,
    pub distribution: bool,
    pub freight: Vec<FreightChange>,
}

fn context(tx: &Transaction<'_>, request: AgentJournalRequest) -> Result<CharacterStateSnapshot> {
    let character = id(request.character_id)?;
    let profile = characters::snapshot_in_transaction(tx, id(request.account_id)?, character)?;
    if profile.context_revision != request.expected_context_revision
        || profile.delete_prepare_time.is_some_and(|v| v > 0)
    {
        return Err(Error::Conflict("agent context changed"));
    }
    super::agent_journal::origin(tx, character, &profile)?;
    Ok(profile)
}

fn standing(tx: &Transaction<'_>, pilot: i64, from: u32) -> Result<Option<f64>> {
    Ok(tx
        .prepare_cached(
            "SELECT standing FROM character_npc_standings WHERE character_id=?1 AND from_id=?2",
        )?
        .query_row(params![pilot, from], |r| r.get(0))
        .optional()?)
}

// Build 360229's access test (00682:97, 01073:8). Normal level one agents
// are open. Higher levels check both the best and worst effective rating.
fn eligible(tx: &Transaction<'_>, pilot: i64, agent: Agent) -> Result<bool> {
    if agent.level == 1 {
        return Ok(true);
    }
    let mut best: f64 = -10.;
    for from in [agent.faction, Some(agent.corporation), Some(agent.id)]
        .into_iter()
        .flatten()
    {
        let value = standing(tx, pilot, from)?.unwrap_or(0.);
        let bonus = if value < 0. {
            3357
        } else if matches!(
            agent.faction,
            Some(500010 | 500011 | 500012 | 500019 | 500020)
        ) {
            3361
        } else {
            3359
        };
        let level = if value == 0. {
            0
        } else {
            skill_level(tx, pilot, bonus)?
        };
        let effective = value + (10. - value) * 0.04 * (level as f64);
        if effective <= -2. {
            return Ok(false);
        }
        best = best.max(effective);
    }
    Ok(best >= f64::from(agent.level) * 2. - 3.)
}

fn loyalty(tx: &Transaction<'_>, pilot: i64, corp: u32) -> Result<i64> {
    Ok(tx.prepare_cached("SELECT amount FROM character_loyalty_points WHERE character_id=?1 AND corporation_id=?2")?
        .query_row(params![pilot,corp],|r|r.get(0)).optional()?.unwrap_or(0))
}

fn modify(
    tx: &Transaction<'_>,
    pilot: i64,
    from: u32,
    at: i64,
    reason: (u32, i64, &str),
    rate: f64,
    changes: &mut Vec<PersonalStanding>,
) -> Result<()> {
    if from == super::standings::CONCORD_OWNER_ID {
        return Ok(());
    }
    let prior = standing(tx, pilot, from)?;
    let old = prior.unwrap_or(0.);
    let new = if rate == 1. {
        10.
    } else {
        (old + rate * (10. - rate.signum() * old)).clamp(-10., 10.)
    };
    if old == new {
        return Ok(());
    }
    tx.prepare_cached("INSERT INTO security_history_permits VALUES(?1)")?
        .execute([pilot])?;
    if prior.is_some() {
        tx.prepare_cached(
            "UPDATE character_npc_standings SET standing=?3 WHERE character_id=?1 AND from_id=?2",
        )?
    } else {
        tx.prepare_cached("INSERT INTO character_npc_standings VALUES(?1,?2,?3)")?
    }
    .execute(params![pilot, from, new])?;
    let (event, source, text) = reason;
    tx.prepare_cached("INSERT INTO security_history(character_id,from_id,event_time,event_type,modification,old_rating,new_rating,int_1,message)
        SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9 WHERE EXISTS(SELECT 1 FROM standing_history_origins WHERE character_id=?1 AND complete=1)")?
        .execute(params![pilot,from,at,event,rate,old,new,source,text])?;
    tx.prepare_cached("DELETE FROM security_history_permits WHERE character_id=?1")?
        .execute([pilot])?;
    changes.push(PersonalStanding {
        from_id: from,
        standing: new,
    });
    Ok(())
}

fn reputation(
    tx: &Transaction<'_>,
    m: Mission,
    at: i64,
    event: u32,
    changes: &mut Vec<PersonalStanding>,
) -> Result<()> {
    let pilot = id(m.pilot)?;
    let rate = match event {
        73 => {
            (0.014 + 0.007 * f64::from(m.agent.level))
                * (1. + 0.05 * skill_level(tx, pilot, 3355)? as f64)
        }
        75 => -0.012,
        _ => -0.04,
    };
    let title = format!("Security assignment #{}", m.id);
    let reason = (event, i64::from(m.agent.id), title.as_str());
    modify(tx, pilot, m.agent.id, at, reason, rate, changes)?;
    modify(
        tx,
        pilot,
        m.agent.corporation,
        at,
        reason,
        rate * 0.42,
        changes,
    )
}

fn pay(tx: &Transaction<'_>, m: Mission, now: i64, out: &mut Response) -> Result<()> {
    let pilot = id(m.pilot)?;
    let source = treasury_party(tx, ids::MISSION_TREASURY, i64::from(m.agent.id))?;
    let player = character_party(tx, pilot)?;
    let corp = npc_bounties::corporation_tax(tx, pilot)?;
    out.earned = m.terms.reward;
    if now <= m.bonus_until {
        out.bonus = m.terms.bonus
    }
    for (amount, kind, tax_kind) in [(out.earned, 33, 93), (out.bonus, 34, 94)] {
        if amount == 0 {
            continue;
        }
        let entry = |amount_minor, ref_type| LedgerEntry {
            ref_type,
            amount_minor,
            reference: Some(m.id),
            reason: None,
            actor: pilot,
            now,
        };
        let (_, balance) = ledger_move(tx, source, player, entry(amount, kind))?;
        out.balance = Some(balance);
        if let Some((party, rate)) = corp {
            let tax = (amount as f64 * rate).round() as i64;
            if tax > 0 {
                out.balance = Some(ledger_move(tx, player, party, entry(tax, tax_kind))?.0)
            }
        }
    }
    out.loyalty = out
        .loyalty
        .checked_add(m.terms.points)
        .filter(|x| *x <= super::station_services::MAX_LOYALTY_POINTS)
        .ok_or(Error::Invalid("loyalty point balance range"))?;
    tx.prepare_cached(
        "INSERT INTO character_loyalty_points VALUES(?1,?2,?3)
        ON CONFLICT(character_id,corporation_id) DO UPDATE SET amount=excluded.amount",
    )?
    .execute(params![pilot, m.agent.corporation, out.loyalty])?;
    reputation(tx, m, now, 73, &mut out.standings)?;
    finish(tx, m, 3, now, out.bonus)
}

fn finish(tx: &Transaction<'_>, m: Mission, state: i64, now: i64, bonus: i64) -> Result<()> {
    if tx.prepare_cached("UPDATE agent_assignments SET state=?2, ended=?3, paid_bonus=?4 WHERE id=?1 AND state IN (1,2)")?
        .execute(params![m.id,state,now,bonus])?!=1{
        return Err(Error::Conflict("assignment already closed"))
    }
    if m.agent.distribution {
        tx.prepare_cached("DELETE FROM courier_parcels WHERE assignment=?1")?
            .execute([m.id])?;
    }
    Ok(())
}

fn expire(
    tx: &Transaction<'_>,
    m: Mission,
    now: i64,
    changes: &mut Vec<PersonalStanding>,
) -> Result<()> {
    if m.accepted {
        reputation(tx, m, now, 74, changes)?
    }
    finish(tx, m, if m.accepted { 7 } else { 6 }, now, 0)
}

fn make_offer(tx: &Transaction<'_>, pilot: i64, agent: Agent, t: Terms, now: i64) -> Result<()> {
    if agent.distribution != t.delivery.is_some()
        || ((t.dungeon == 0 || t.targets == 0) && t.delivery.is_none())
        || t.targets > 62
        || t.reward <= 0
        || t.bonus < 0
        || t.points <= 0
        || t.reward > 100_000_000_000
        || t.bonus > 100_000_000_000
        || t.points > 1_000_000
        || !(1..=1440).contains(&t.bonus_minutes)
    {
        return Err(Error::Invalid("invalid mission quote"));
    }
    let negotiation = skill_level(tx, pilot, 3356)?;
    if let Some(d) = t.delivery {
        delivery::validate(tx, agent, d)?;
    }
    let connections = skill_level(tx, pilot, if agent.distribution { 3894 } else { 3895 })?;
    let reward = t.reward * (100 + 5 * negotiation) / 100;
    let points = t.points * (100 + 10 * connections) / 100;
    let d = t.delivery;
    tx.prepare_cached("INSERT INTO agent_assignments(character_id,agent,corporation,faction,station,system,level,mission,dungeon,targets,reward,bonus,points,bonus_minutes,offered,expires,state,revision,destination,destination_system,cargo_type,cargo_quantity,cargo_singleton)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,1,?17,?18,?19,?20,?21,?22)")?
        .execute(params![pilot,agent.id,agent.corporation,agent.faction,agent.station,agent.system,agent.level,t.mission,t.dungeon,t.targets,reward,t.bonus,points,t.bonus_minutes,now,now+WEEK,t.revision,
            d.map(|d| d.station), d.map(|d| d.system), d.map(|d| d.type_id),
            d.map(|d| d.quantity), d.map(|d| d.singleton)])?;
    Ok(())
}

fn interact(
    tx: &Transaction<'_>,
    request: AgentJournalRequest,
    agent: Agent,
    act: Action,
    now: i64,
) -> Result<Response> {
    use Outcome::*;
    let profile = context(tx, request)?;
    let pilot = id(request.character_id)?;
    if !(1..=5).contains(&agent.level)
        || now < id(profile.created_filetime)?
        || now > i64::MAX - WEEK
    {
        return Err(Error::Invalid("invalid assignment context"));
    }
    let current = || -> Result<Option<Mission>> {
        Ok(tx
            .prepare_cached(&format!(
                "{SELECT} WHERE character_id=?1 AND agent=?2 AND {ACTIVE}"
            ))?
            .query_row(params![pilot, agent.id], Mission::row)
            .optional()?)
    };
    let previous:Option<i64>=tx.prepare_cached("SELECT ended FROM agent_assignments WHERE character_id=?1 AND agent=?2 AND state=4 ORDER BY ended DESC LIMIT 1")?
        .query_row(params![pilot,agent.id],|r|r.get(0)).optional()?;
    let mut out = Response {
        outcome: Current,
        assignment: current()?,
        free_decline: previous.map_or(0, |at| at + FREE_DECLINE),
        loyalty: loyalty(tx, pilot, agent.corporation)?,
        balance: None,
        earned: 0,
        bonus: 0,
        standings: Vec::new(),
        distribution: agent.distribution,
        freight: Vec::new(),
    };
    if let Some(m) = out.assignment {
        if m.agent != agent {
            return Err(Error::Conflict("agent assignment changed"));
        }
        if now >= m.expires {
            expire(tx, m, now, &mut out.standings)?;
            out.assignment = None;
            out.outcome = Expired;
            return Ok(out);
        }
    }
    let home = profile.station_id == Some(u64::from(agent.station))
        && profile.solar_system_id == u64::from(agent.system);
    let drop_off = out.assignment.is_some_and(|m| {
        m.accepted
            && m.terms.delivery.is_some_and(|d| {
                profile.station_id == Some(u64::from(d.station))
                    && profile.solar_system_id == u64::from(d.system)
            })
    });
    if !(home || drop_off) {
        out.outcome = DockFirst;
        return Ok(out);
    }
    if out.assignment.is_none() && !eligible(tx, pilot, agent)? {
        out.outcome = Standing;
        return Ok(out);
    }
    delivery::refresh(tx, &profile, &mut out.assignment)?;
    out.outcome = match (act, out.assignment) {
        (Action::Inspect, _) => return Ok(out),
        (Action::Request(_), Some(_)) => return Ok(out),
        (Action::Request(terms), None) => {
            let count:i64=tx.prepare_cached("SELECT COUNT(*) FROM agent_assignments WHERE character_id=?1 AND state IN (1,2)")?
                .query_row([pilot],|r|r.get(0))?;
            if count >= MAX_ACTIVE {
                TooMany
            } else {
                make_offer(tx, pilot, agent, terms, now)?;
                Offered
            }
        }
        (Action::Accept(ticket), Some(m)) if m.id == ticket && !m.accepted => {
            tx.prepare_cached("UPDATE agent_assignments SET state=2,expires=?2,bonus_until=?3 WHERE id=?1 AND state=1")?
                .execute(params![ticket,now+WEEK,now+MINUTE*i64::from(m.terms.bonus_minutes)])?;
            if let Some(d) = m.terms.delivery {
                out.freight.push(delivery::issue(tx, m, d)?);
            }
            Accepted
        }
        (Action::Decline(ticket), Some(m)) if m.id == ticket && !m.accepted => {
            if now < out.free_decline {
                reputation(tx, m, now, 75, &mut out.standings)?
            }
            finish(tx, m, 4, now, 0)?;
            out.free_decline = now + FREE_DECLINE;
            Declined
        }
        (Action::Quit(ticket), Some(m)) if m.id == ticket && m.accepted => {
            reputation(tx, m, now, 74, &mut out.standings)?;
            finish(tx, m, 5, now, 0)?;
            Quit
        }
        (Action::Complete(ticket), Some(m)) if m.id == ticket && m.accepted => {
            if !m.complete() {
                Outstanding
            } else {
                if let Some(d) = m.terms.delivery {
                    out.freight = delivery::take(tx, &profile, m, d, now)?;
                }
                pay(tx, m, now, &mut out)?;
                Completed
            }
        }
        _ => Stale,
    };
    out.assignment = current()?;
    delivery::refresh(tx, &profile, &mut out.assignment)?;
    Ok(out)
}

impl Storage {
    pub fn last_assignment(
        &self,
        req: AgentJournalRequest,
        agent: u32,
    ) -> Result<Option<(i64, u32)>> {
        self.read(move|conn|{
            let tx=conn.transaction()?;
            context(&tx,req)?;
            let last=tx.prepare_cached("SELECT id,mission FROM agent_assignments WHERE character_id=?1 AND agent=?2 ORDER BY id DESC LIMIT 1")?
                .query_row(params![id(req.character_id)?,agent],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            Ok(last)
        })
    }
    pub fn mission_action(
        &self,
        req: AgentJournalRequest,
        agent: Agent,
        action: Action,
        now: i64,
    ) -> Result<Response> {
        self.prepare_mission_action(req, agent, action, now, |_| Ok(()))
            .map(|(out, ())| out)
    }

    pub fn prepare_mission_action<P: Send + 'static>(
        &self,
        req: AgentJournalRequest,
        agent: Agent,
        action: Action,
        now: i64,
        prepare: impl FnOnce(&Response) -> Result<P> + Send + 'static,
    ) -> Result<(Response, P)> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = interact(&tx, req, agent, action, now)?;
            let pending = prepare(&result)?;
            tx.commit()?;
            Ok((result, pending))
        })
    }

    pub fn free_decline(&self, req: AgentJournalRequest, agent: u32) -> Result<i64> {
        self.read(move|conn|{
            let tx=conn.transaction()?;
            context(&tx,req)?;
            let previous:Option<i64>=tx.prepare_cached("SELECT ended FROM agent_assignments WHERE character_id=?1 AND agent=?2 AND state=4 ORDER BY ended DESC LIMIT 1")?
                .query_row(params![id(req.character_id)?,agent],|r|r.get(0)).optional()?;
            Ok(previous.map_or(0,|v|v+FREE_DECLINE))
        })
    }

    pub fn mission_for_agent(
        &self,
        req: AgentJournalRequest,
        agent: u32,
        now: i64,
    ) -> Result<Option<Mission>> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = context(&tx, req)?;
            let mut mission = tx
                .prepare_cached(&format!(
                    "{SELECT} WHERE character_id=?1 AND agent=?2 AND {ACTIVE} AND expires>?3"
                ))?
                .query_row(params![id(req.character_id)?, agent, now], Mission::row)
                .optional()?;
            delivery::refresh(&tx, &profile, &mut mission)?;
            tx.commit()?;
            Ok(mission)
        })
    }

    /// Process a bounded number of abandoned assignments per maintenance pass.
    pub fn expire_assignments(&self, now: i64) -> Result<Vec<(Mission, Vec<PersonalStanding>)>> {
        let due=self.read(move|conn|Ok(conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM agent_assignments WHERE state IN (1,2) AND expires<=?1)")?
            .query_row([now],|r|r.get::<_,bool>(0))?))?;
        if !due {
            return Ok(Vec::new());
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let rows = tx
                .prepare_cached(&format!(
                    "{SELECT} WHERE {ACTIVE} AND expires<=?1 ORDER BY expires LIMIT 64"
                ))?
                .query_map([now], Mission::row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut updates = Vec::with_capacity(rows.len());
            for m in rows {
                let mut changes = Vec::new();
                expire(&tx, m, now, &mut changes)?;
                updates.push((m, changes))
            }
            tx.commit()?;
            Ok(updates)
        })
    }

    /// Slash service checks the GM role. Only the selected character is changed.
    /// A corp standing suffices for every agent. Also repair individual negative
    /// ratings, without creating thousands of rows for unvisited agents.
    #[cfg(test)]
    pub fn max_agent_standings(
        &self,
        req: AgentJournalRequest,
        now: i64,
    ) -> Result<Vec<PersonalStanding>> {
        self.prepare_max_agent_standings(req, now, |_| Ok(()))
            .map(|(v, ())| v)
    }

    pub fn prepare_max_agent_standings<P: Send + 'static>(
        &self,
        req: AgentJournalRequest,
        now: i64,
        prepare: impl FnOnce(&[PersonalStanding]) -> Result<P> + Send + 'static,
    ) -> Result<(Vec<PersonalStanding>, P)> {
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=context(&tx,req)?;
            let pilot=id(profile.character_id)?;
            let sources=tx.prepare_cached("SELECT corporationID FROM static_cache_2800006 WHERE deleted=0
                UNION SELECT factionID FROM static_cache_2800006 WHERE factionID>0
                UNION SELECT from_id FROM character_npc_standings WHERE character_id=?1 AND standing<10
                UNION SELECT characterID FROM static_cache_3200016 WHERE stationID=?2 AND agentType>1 AND deleted=0")?
                .query_map(params![pilot,profile.station_id],|r|r.get::<_,u32>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut changes=Vec::new();
            for source in sources{
                modify(&tx,pilot,source,now,(84,pilot,"GM mission standings"),1.,&mut changes)?;
            }
            let pending=prepare(&changes)?;
            tx.commit()?;
            Ok((changes,pending))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub enum KillTarget {
    Ship(u8),
    Installations(Installations),
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct Kill {
    pub pilot: u64,
    pub assignment: i64,
    pub system: u32,
    pub target: KillTarget,
    pub now: i64,
    pub bounty: Option<BountyKill>,
}

/// Kill receipts and bounty credits share a transaction. A second event ID
/// naming a previously destroyed target cannot mint another bounty.
pub(crate) fn killed(tx: &Transaction<'_>, kill: Kill) -> Result<()> {
    let changed = match kill.target {
        KillTarget::Ship(slot) => {
            if slot >= 62 {
                return Err(Error::Invalid("invalid target index"));
            }
            let flag = 1i64 << slot;
            tx.prepare_cached("UPDATE agent_assignments SET cleared=cleared | ?1
                WHERE id=?2 AND character_id=?3 AND system=?4 AND state=2 AND targets>?5 AND expires>?6 AND (cleared & ?1)=0")?
                .execute(params![flag,kill.assignment,id(kill.pilot)?,kill.system,slot,kill.now])?
        }
        KillTarget::Installations(hits) => {
            // An administrative sweep can clear a whole site with one receipt.
            // Only an individual, previously live target can carry a bounty.
            let count: u32 = hits.0.iter().map(|b| b.count_ones()).sum();
            if count == 0 || (count != 1 && kill.bounty.is_some()) {
                return Err(Error::Invalid("invalid installation kill"));
            }
            let Some(previous) = tx.prepare_cached(
                "SELECT COALESCE(destroyed_installations,zeroblob(32)) FROM agent_assignments
                 WHERE id=?1 AND character_id=?2 AND system=?3 AND dungeon>0 AND state=2 AND expires>?4")?
                .query_row(params![kill.assignment,id(kill.pilot)?,kill.system,kill.now],
                    |row| row.get::<_, [u8; 32]>(0)).optional()? else { return Ok(()) };
            let mut next = Installations(previous);
            next.merge(hits);
            if next.0 == previous {
                return Ok(());
            }
            tx.prepare_cached(
                "UPDATE agent_assignments SET destroyed_installations=?1 WHERE id=?2",
            )?
            .execute(params![&next.0[..], kill.assignment])?
        }
    };
    if changed == 1
        && let Some(bounty) = kill.bounty
    {
        if bounty.solar_system_id != u64::from(kill.system) || bounty.now_filetime != kill.now {
            return Err(Error::Invalid("invalid assignment bounty"));
        }
        npc_bounties::record_kill(tx, bounty)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
