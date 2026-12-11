//! What a pilot's loss leaves behind besides the wreck, in the loss's own
//! transaction: the insurance payout, the kill report its victim and its final blow
//! read (`GetRecentShipKillsAndLosses`), and the kill rights of an unlawful kill.
use crate::{
    CharacterStateSnapshot, Result, combat::LostItem, id, insurance, inventory::InventoryItem, killrights,
};
use rusqlite::{Transaction, params};
use std::{collections::BTreeSet, fmt::Write as _};

/// The client's parser takes no more than this much of a report's attackers and items
/// (`ship_kill_reports`' own bound).
const MAX_REPORT_BYTES: usize = 64 * 1024;

/// A pilot, or an NPC ship of a corporation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Combatant {
    pub character: Option<u64>,
    pub corporation: Option<u64>,
    pub alliance: Option<u64>,
    pub faction: Option<u64>,
    pub ship_type: u32,
    /// A pilot's security status.
    pub security: Option<f64>,
}
/// One combatant's share of a kill.
#[derive(Clone, Debug, PartialEq)]
pub struct Attacker {
    pub who: Combatant,
    /// The weapon of its last hit.
    pub weapon_type: u32,
    pub damage: f64,
    /// It attacked against the law, so the victim holds a right to kill it.
    pub unlawful: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Kill {
    pub victim: Combatant,
    pub damage_taken: f64,
    pub final_blow: Attacker,
    pub others: Vec<Attacker>,
}
/// How a hull was lost, as its solar system saw it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LossReport {
    /// What the insurers hold the hull to be worth, in ISK cents; None for a hull they
    /// do not cover.
    pub hull_value: Option<i64>,
    /// Lost under a global criminal countdown: the insurers pay nothing
    /// (`eventInsuranceNoPayoutGCC`, 00481:218).
    pub criminal: bool,
    /// None when nobody shot it (a self-destruct).
    pub kill: Option<Kill>,
}
/// What the pilots concerned hear once the loss has committed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Aftermath {
    /// The victim's balance after an insurance payout.
    pub balance: Option<i64>,
    pub kill_rights: Vec<killrights::KillRightChange>,
}

/// Settle a loss. Runs before the hull and its items are destroyed, and before the
/// loss reads the revision it advances.
pub(crate) fn settle(
    tx: &Transaction<'_>,
    before: &CharacterStateSnapshot,
    report: &LossReport,
    lost: Lost<'_>,
    now: u64,
) -> Result<Aftermath> {
    let mut aftermath = Aftermath::default();
    if lost.ship {
        let value = report.hull_value.filter(|_| !report.criminal);
        aftermath.balance = insurance::settle_loss(tx, before, value, now)?;
    }
    let Some(kill) = &report.kill else { return Ok(aftermath) };
    write_report(tx, before, kill, &lost, now)?;
    let victim = before.character_id;
    if let Some(killer) = kill.final_blow.who.character {
        aftermath.kill_rights.extend(killrights::spend(tx, killer, victim)?);
    }
    let criminals: BTreeSet<u64> = std::iter::once(&kill.final_blow).chain(&kill.others)
        .filter(|attacker| attacker.unlawful).filter_map(|attacker| attacker.who.character).collect();
    for criminal in criminals {
        aftermath.kill_rights.extend(killrights::grant(tx, victim, criminal, now)?);
    }
    Ok(aftermath)
}

/// What a loss takes with it.
pub(crate) struct Lost<'a> {
    /// A ship; otherwise a capsule.
    pub ship: bool,
    pub items: &'a [LostItem],
    /// The top items that dropped into the wreck.
    pub dropping: &'a BTreeSet<u64>,
    pub implants: &'a [&'a InventoryItem],
}

fn write_report(
    tx: &Transaction<'_>, before: &CharacterStateSnapshot, kill: &Kill, lost: &Lost<'_>, now: u64,
) -> Result<()> {
    let some = |value: Option<u64>| value.map(id).transpose();
    let (victim, blow) = (&kill.victim, &kill.final_blow);
    tx.prepare_cached(
        "INSERT INTO ship_kill_reports(kill_time,solar_system_id,victim_character_id,victim_corporation_id,
           victim_alliance_id,victim_faction_id,victim_ship_type_id,victim_damage_taken,final_character_id,
           final_corporation_id,final_alliance_id,final_faction_id,final_ship_type_id,final_weapon_type_id,
           final_damage_done,final_security_status,kill_blob)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
    )?
    .execute(params![
        id(now)?, id(before.solar_system_id)?, id(before.character_id)?, some(victim.corporation)?,
        some(victim.alliance)?, some(victim.faction)?, victim.ship_type, kill.damage_taken.round() as i64,
        some(blow.who.character)?, some(blow.who.corporation)?, some(blow.who.alliance)?, some(blow.who.faction)?,
        known(blow.who.ship_type), known(blow.weapon_type), blow.damage.round() as i64, blow.who.security,
        blob(kill, lost),
    ])?;
    Ok(())
}

fn known(type_id: u32) -> Option<u32> {
    (type_id > 0).then_some(type_id)
}

/// The report's attackers and items as the client's parser reads them
/// (00724:41-160): `<attackers><a .../></attackers><items><i .../></items>`, an item's
/// contents inside it. Its final blow is in the report's own columns instead.
fn blob(kill: &Kill, lost: &Lost<'_>) -> String {
    const CLOSE: &str = "</items>";
    let mut out = String::from("<attackers>");
    for Attacker { who, weapon_type, damage, .. } in &kill.others {
        let mut row = String::from("<a");
        let mut attribute = |name: char, value: Option<String>| {
            if let Some(value) = value { let _ = write!(row, " {name}=\"{value}\""); }
        };
        attribute('c', who.character.map(|v| v.to_string()));
        attribute('r', who.corporation.map(|v| v.to_string()));
        attribute('a', who.alliance.map(|v| v.to_string()));
        attribute('f', who.faction.map(|v| v.to_string()));
        attribute('s', known(who.ship_type).map(|v| v.to_string()));
        attribute('w', known(*weapon_type).map(|v| v.to_string()));
        attribute('d', Some(format!("{:.0}", damage)));
        attribute('t', who.security.map(|v| format!("{v:.1}")));
        row.push_str("/>");
        if out.len() + row.len() > MAX_REPORT_BYTES / 2 { break; }
        out.push_str(&row);
    }
    out.push_str("</attackers><items>");
    let mut add = |row: String| {
        let fits = out.len() + row.len() + CLOSE.len() <= MAX_REPORT_BYTES;
        if fits { out.push_str(&row); }
        fits
    };
    let item = |item: &InventoryItem, dropped: bool| {
        let (dropped, destroyed) = if dropped { (item.item.quantity, 0) } else { (0, item.item.quantity) };
        format!("<i t=\"{}\" f=\"{}\" s=\"{}\" d=\"{dropped}\" x=\"{destroyed}\">",
            item.item.type_id, item.flag_id, item.encoded_singleton)
    };
    for top in lost.items.iter().filter(|item| item.depth == 1) {
        let top_id = top.item.item.id;
        let dropped = lost.dropping.contains(&top_id);
        let mut row = item(&top.item, dropped);
        for inside in lost.items.iter().filter(|inside| inside.depth > 1 && inside.top == top_id) {
            row.push_str(&item(&inside.item, dropped));
            row.push_str("</i>");
        }
        row.push_str("</i>");
        if !add(row) { break; }
    }
    for implant in lost.implants {
        add(item(implant, false) + "</i>");
    }
    out.push_str(CLOSE);
    out
}
