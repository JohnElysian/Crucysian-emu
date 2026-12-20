//! Inventory and skill reads are projections for the current character only.
//! A movement is never inferred from a successful RPC with a None result.
use crate::{
    catalog::Catalog,
    overview::Record,
    wire::{Arg::*, Client, Node, Reply},
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::flags::{Rack, rack_of};
use std::collections::HashMap;

pub(crate) const MANAGEMENT: [i64; 6] = [3363, 3368, 3364, 3365, 3731, 3732];

#[derive(Debug, Copy, Clone)]
pub struct Item {
    pub id: i64,
    pub ty: i64,
    pub flag: i64,
    pub quantity: i64,
    pub packaged: bool,
}
pub fn items(reply: &Reply, owner: Option<i64>) -> Result<Vec<Item>> {
    let mut items = Vec::new();
    for row in reply.rows() {
        if owner.is_some() && row.int("ownerID") != owner {
            continue;
        }
        let count = row.int("quantity").context("Missing item quantity")?;
        if count == 0 {
            continue;
        }
        items.push(Item {
            id: row.int("itemID").context("Missing item")?,
            ty: row.int("typeID").context("Missing type")?,
            flag: row.int("flagID").context("Missing item location")?,
            quantity: count.max(1),
            packaged: count > 0,
        });
    }
    Ok(items)
}
#[derive(Default, Clone, Copy, Debug)]
pub struct Module {
    pub id: i64,
    pub ty: i64,
    pub flag: i64,
    pub loaded: i64,
    pub charge: i64,
    pub effect: Option<&'static str>,
    pub range: f64,
    pub falloff: f64,
    pub tracking: f64,
    pub discharge: f64,
    pub period: f64,
    pub online: bool,
}
impl Module {
    pub fn support(&self) -> bool {
        self.online
            && matches!(
                self.effect,
                Some("shieldBoosting" | "speedBoostMassAddition")
            )
    }
}
#[derive(Debug, Default)]
pub struct Fit {
    pub id: i64,
    pub ty: i64,
    pub capacity: f64,
    pub miner: Option<Module>,
    pub turret: Option<Module>,
    pub guns: Vec<Module>,
    pub equipment: Vec<Module>,
    pub protection: usize,
    pub salvager: Option<Module>,
    pub scanner: Option<Module>,
    /// Rookie ships have one low slot. Remember any occupant, including
    /// an offline module that we do not know how to use.
    pub low_slot: Option<Module>,
    pub lock_range: f64,
    pub damaged: bool,
    pub shield: f64,
    pub hull: f64,
    pub armor: f64,
    pub skills: HashMap<i64, i64>,
    pub training: bool,
}
fn attr(n: Node<'_>, id: i64) -> Option<f64> {
    n.get("attributes")?.key(id)?.float()
}
impl Fit {
    pub fn ready_turret(&self) -> Option<Module> {
        self.turret.filter(|m| {
            m.effect.is_some() && (m.loaded > 0 || matches!(m.ty, 3634 | 3636 | 3638 | 3640))
        })
    }
    pub fn meets(&self, ty: i64, chart: &Catalog) -> bool {
        chart.types.get(&ty).is_some_and(|k| {
            k.requirements
                .iter()
                .all(|(sk, lvl)| self.skills.get(sk).copied().unwrap_or(0) >= *lvl)
        })
    }
    pub async fn inspect(c: &mut Client, chart: &Catalog) -> Result<Self> {
        let data = c
            .bound("dogmaIM", "GetAllInfo", vec![B(true), B(true)])
            .await?;
        let fit = Self::from_info(data.root(), chart)?;
        let charge = || {
            let info = data.root().get("shipInfo")?.key(fit.id)?;
            let value = data
                .root()
                .get("shipState")
                .and_then(|s| s.index(0))
                .and_then(|ships| ships.key(fit.id))
                .and_then(|row| row.index(3))
                .and_then(Node::float)
                .or_else(|| attr(info, 18))?;
            Some((value, attr(info, 482)?, attr(info, 55)?))
        };
        c.sight.observe_capacitor(
            fit.id,
            if fit.equipment.iter().any(Module::support) {
                charge()
            } else {
                None
            },
        );
        Ok(fit)
    }
    fn from_info(root: Node<'_>, chart: &Catalog) -> Result<Self> {
        let id = root.int("activeShipID").context("No active ship")?;
        ensure!(id > 0, "No active ship");
        let mut fit = Fit {
            id,
            ..Default::default()
        };
        let map = root.get("shipInfo").context("No fittings")?;
        let mut crystals = Vec::new();
        for (item, info) in map.pairs() {
            let Some(item) = item.integer() else { continue };
            let Some(inv) = info.get("invItem").and_then(Node::row) else {
                continue;
            };
            let Some(ty) = inv.int("typeID") else {
                continue;
            };
            if item == id {
                fit.ty = ty;
                fit.capacity = attr(info, 38)
                    .unwrap_or_else(|| chart.types.get(&ty).map_or(0., |k| k.capacity));
                // The hull's instance row includes its current charge and damage
                // even when a stored attribute was omitted from the summary.
                let state = root
                    .get("shipState")
                    .and_then(|s| s.index(0))
                    .and_then(|m| m.key(item));
                let sample = |index, key| {
                    state
                        .and_then(|row| row.index(index))
                        .and_then(Node::float)
                        .or_else(|| attr(info, key))
                };
                let fraction = |index, damage, maximum| {
                    1. - (sample(index, damage).unwrap_or(0.)
                        / attr(info, maximum).unwrap_or(1.).max(1.))
                    .clamp(0., 1.)
                };
                fit.lock_range = attr(info, 76).unwrap_or(0.).max(0.);
                fit.hull = fraction(2, 3, 9);
                fit.armor = fraction(5, 266, 265);
                fit.shield = sample(6, 264)
                    .zip(attr(info, 263).filter(|v| *v > 0.))
                    .map_or(1., |(s, max)| (s / max).clamp(0., 1.));
                fit.damaged = fit.hull < 0.999 || fit.armor < 0.999;
            } else if let Some(flag) = inv.int("flagID")
                && let Ok(slot) = u32::try_from(flag)
                && let Some(rack @ (Rack::Low | Rack::Medium | Rack::High)) = rack_of(slot)
            {
                let online = root
                    .get("shipState")
                    .and_then(|s| s.index(0))
                    .and_then(|m| m.key(item))
                    .and_then(|m| m.index(1))
                    .and_then(Node::float)
                    .or_else(|| attr(info, 2))
                    .unwrap_or(0.)
                    > 0.;
                if chart.types.get(&ty).is_some_and(|k| k.category == 8) {
                    crystals.push((flag, ty));
                    continue;
                }
                let effect = chart.types.get(&ty).and_then(|k| k.attack.or(k.support));
                let charges = root
                    .get("shipState")
                    .and_then(|s| s.index(1))
                    .and_then(|rows| rows.key(id))
                    .and_then(|flags| flags.key(flag))
                    .and_then(|row| row.get("line"));
                let loaded = charges
                    .and_then(|line| line.index(3))
                    .and_then(Node::integer)
                    .unwrap_or(0);
                let module = Module {
                    id: item,
                    ty,
                    flag,
                    loaded,
                    charge: charges
                        .and_then(|line| line.index(2))
                        .and_then(Node::integer)
                        .unwrap_or(0),
                    effect,
                    range: attr(info, 54).unwrap_or(0.),
                    falloff: attr(info, 158).unwrap_or(0.),
                    tracking: attr(info, 160).unwrap_or(0.),
                    discharge: attr(info, 6).unwrap_or(0.),
                    period: attr(info, 73).or_else(|| attr(info, 51)).unwrap_or(0.),
                    online,
                };
                fit.equipment.push(module);
                if rack == Rack::Low {
                    fit.low_slot = Some(module);
                }
                if online
                    && chart.types.get(&ty).is_some_and(|k| {
                        matches!(k.group, 38 | 40 | 60 | 62 | 98 | 295 | 328 | 329 | 326 | 77)
                    })
                {
                    fit.protection += 1;
                }
                match chart.types.get(&ty).map(|t| t.group) {
                    Some(54) => fit.miner = Some(module),
                    Some(47) => fit.scanner = Some(module),
                    Some(53 | 55 | 74) => {
                        fit.guns.push(module);
                        if fit
                            .turret
                            .is_none_or(|m| matches!(m.ty, 3634 | 3636 | 3638 | 3640))
                        {
                            fit.turret = Some(module);
                        }
                    }
                    Some(1122) if ty == 25861 || ty == 30836 => fit.salvager = Some(module),
                    _ if ty == 25861 || ty == 30836 => fit.salvager = Some(module),
                    _ => {}
                }
            }
        }
        for m in &mut fit.guns {
            if let Some(&(_, ty)) = crystals.iter().find(|(flag, _)| *flag == m.flag) {
                m.loaded = 1;
                m.charge = ty;
                if fit.turret.is_some_and(|x| x.id == m.id) {
                    fit.turret = Some(*m);
                }
            }
        }
        fit.guns.sort_by_key(|m| m.flag);
        if let Some(best) = fit
            .guns
            .iter()
            .filter(|m| {
                m.online
                    && m.effect.is_some()
                    && (m.loaded > 0 || matches!(m.ty, 3634 | 3636 | 3638 | 3640))
            })
            .max_by_key(|m| (!matches!(m.ty, 3634 | 3636 | 3638 | 3640), m.range as i64))
        {
            fit.turret = Some(*best);
        }
        ensure!(fit.ty > 0, "No current hull");
        if let Some(chars) = root.get("charInfo") {
            for (_, info) in chars.pairs() {
                if let Some(item) = info.get("invItem").and_then(Node::row)
                    && let Some(ty) = item.int("typeID")
                    && matches!(item.int("flagID"), Some(7 | 61))
                    && let Some(lvl) = attr(info, 280)
                {
                    fit.skills.insert(ty, lvl as i64);
                    fit.training |= item.int("flagID") == Some(61);
                }
            }
        }
        Ok(fit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{LIMITS, tag, test_rows::numeric_rows};
    use crucysian_protocol::{Graph, Value, decode, encode_legacy, push};

    #[test]
    fn ship_info_distinguishes_fitted_low_slots_from_spares() -> Result<()> {
        let chart = Catalog::default();
        for (flag, expected) in [
            (11, true),
            (18, true),
            (4, false),
            (5, false),
            (19, false),
            (34, false),
        ] {
            let mut g = Graph {
                root: 0,
                nodes: vec![],
            };
            let (_, items) = numeric_rows(
                &mut g,
                ["typeID", "flagID"],
                &[(100, [601, 4]), (101, [1315, flag]), (102, [1302, 5])],
            );
            let mut entries = Vec::new();
            for (key, item) in items {
                let field = tag("invItem").put(&mut g);
                let info = push(&mut g, Value::Dict(vec![(field, item)]));
                entries.push((key, info));
            }
            let ship = (tag("activeShipID").put(&mut g), I(100).put(&mut g));
            let info = (
                tag("shipInfo").put(&mut g),
                push(&mut g, Value::Dict(entries)),
            );
            g.root = push(&mut g, Value::Dict(vec![ship, info]));
            let bytes = encode_legacy(&g, LIMITS)?;
            let reply = Reply::new(decode(&bytes, LIMITS)?, Default::default(), vec![])?;
            let fit = Fit::from_info(reply.root(), &chart)?;
            assert_eq!(fit.ty, 601);
            assert_eq!(
                fit.low_slot.map(|m| (m.id, m.ty, m.flag, m.online)),
                expected.then_some((101, 1315, flag, false)),
                "slot flag {flag}"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Container {
    Hangar,
    Ship,
    Wreck(i64),
}
impl Container {
    pub async fn list(self, c: &mut Client) -> Result<Vec<Item>> {
        let result = c.inventory(self, "List", vec![], vec![]).await?;
        let mut rows = items(
            &result,
            if matches!(self, Self::Wreck(_)) {
                None
            } else {
                Some(c.session.character)
            },
        )?;
        rows.retain(|i| match self {
            Self::Ship => matches!(i.flag, 5 | 134),
            Self::Hangar => i.flag == 4,
            Self::Wreck(_) => true,
        });
        Ok(rows)
    }
    pub async fn add(self, c: &mut Client, item: i64, source: i64, qty: Option<i64>) -> Result<()> {
        self.move_item(
            c,
            item,
            source,
            qty,
            matches!(self, Self::Ship).then_some(5),
        )
        .await
    }
    pub async fn install(c: &mut Client, item: i64) -> Result<()> {
        Self::Ship
            .move_item(c, item, c.session.station, None, Some(0))
            .await
    }
    async fn move_item(
        self,
        c: &mut Client,
        item: i64,
        source: i64,
        qty: Option<i64>,
        flag: Option<i64>,
    ) -> Result<()> {
        let mut kw = vec![];
        if let Some(f) = flag {
            kw.push(("flag", I(f)));
        }
        if let Some(q) = qty {
            kw.push(("qty", I(q)));
        }
        c.inventory(self, "Add", vec![I(item), I(source)], kw)
            .await?;
        Ok(())
    }
}
pub fn units(items: &[Item], ty: i64) -> i64 {
    items
        .iter()
        .filter(|i| i.ty == ty)
        .map(|i| i.quantity)
        .sum()
}
pub fn used(items: &[Item], chart: &Catalog) -> f64 {
    items
        .iter()
        .filter_map(|item| {
            chart
                .types
                .get(&item.ty)
                .map(|k| k.volume * item.quantity as f64)
        })
        .sum()
}
pub async fn wallet(c: &mut Client, record: &Record) -> Result<f64> {
    let cash = c
        .service("account", "GetCashBalance", vec![])
        .await?
        .root()
        .float()
        .context("Wallet unavailable")?;
    c.sight.wallet = None;
    record.row().balance(cash);
    Ok(cash)
}
async fn training_end(c: &mut Client) -> Result<bool> {
    let end = c
        .bound("skillMgr", "GetEndOfTraining", vec![])
        .await?
        .root()
        .integer()
        .unwrap_or(0);
    if end > 0 {
        c.sight.training_update = Some(end);
    }
    Ok(end > 0)
}
/// Leave an existing queue untouched. Train an owned, injected skill only.
/// Put a newly injected profession first, retaining the pending skill and
/// all earned points. Never replace an unfamiliar or extended queue.
pub(crate) async fn first_level(
    c: &mut Client,
    ty: i64,
    record: &Record,
    chart: &Catalog,
) -> Result<()> {
    let queue = c
        .bound("skillMgr", "GetSkillQueueAndFreePoints", vec![])
        .await?;
    let list = queue.root().index(0).context("Invalid skill queue")?;
    if !matches!(
        list.value(),
        crucysian_protocol::Value::List(_) | crucysian_protocol::Value::Tuple(_)
    ) || list.seq().len() > 1
        || record.interrupted()
    {
        return Ok(());
    }
    let mut new = vec![Tuple(vec![I(ty), I(1)])];
    if let Some(current) = list.index(0) {
        let Some((old, level)) = current
            .index(0)
            .and_then(Node::integer)
            .zip(current.index(1).and_then(Node::integer))
        else {
            return Ok(());
        };
        if old == ty || old <= 0 || !(1..=5).contains(&level) {
            return Ok(());
        }
        new.push(Tuple(vec![I(old), I(level)]));
    }
    c.sight.training_update = None;
    c.bound("skillMgr", "SaveSkillQueue", vec![List(new)])
        .await?;
    record.event(format!("Training {} to level 1", chart.name(ty)));
    // Saving starts the queue. The normal skill-start notice carries its
    // ETA. If it is missing, schedule a staggered verification after the
    // update has had time to arrive instead of blocking behind the write.
    c.sight.training_update.get_or_insert(0);
    Ok(())
}

/// True when the server accepted a new queue entry or resumed training.
pub async fn train(
    c: &mut Client,
    f: &Fit,
    record: &Record,
    chart: &Catalog,
    goals: &[i64],
) -> Result<bool> {
    // The fitted character snapshot already identifies an actively training
    // skill. On reconnect, ask only for its end time if still in progress.
    if f.training && training_end(c).await? {
        return Ok(false);
    }
    let queue = c
        .bound("skillMgr", "GetSkillQueueAndFreePoints", vec![])
        .await?;
    let list = queue.root().index(0).context("Invalid skill queue")?;
    if let Some(current) = list.index(0) {
        if !training_end(c).await?
            && let Some(ty) = current.index(0).and_then(Node::integer)
            && !record.interrupted()
        {
            c.bound("skillMgr", "CharStartTrainingSkillByTypeID", vec![I(ty)])
                .await?;
            return Ok(true);
        }
        return Ok(false);
    }
    let next = goals
        .iter()
        .filter_map(|ty| f.skills.get(ty).map(|lvl| (*ty, *lvl)))
        .filter(|(ty, lvl)| {
            *lvl < if matches!(*ty, 3363..=3365 | 3731 | 3732) {
                5
            } else {
                4
            } && f.meets(*ty, chart)
        })
        .min_by_key(|(ty, lvl)| {
            if matches!(*ty, 3363 | 3368 | 3380 | 3443 | 25863) && *lvl == 0 {
                -2
            } else if *ty == 3363 && *lvl < 3 {
                -1
            } else {
                *lvl
            }
        })
        .or_else(|| {
            f.skills
                .iter()
                .filter(|(ty, lvl)| {
                    **lvl < 5
                        && (!MANAGEMENT.contains(ty) || goals.contains(ty))
                        && f.meets(**ty, chart)
                })
                .map(|(&t, &l)| (t, l))
                .min_by_key(|(t, l)| (*l, *t))
        });
    if let Some((ty, lvl)) = next
        && !record.interrupted()
    {
        c.sight.training_update = None;
        c.bound("skillMgr", "AddToEndOfSkillQueue", vec![I(ty), I(lvl + 1)])
            .await?;
        // The server begins an appended queue in the same transaction.
        // A genuinely paused queue is resumed in the existing-queue arm.
        c.sight.training_update.get_or_insert(0);
        record.event(format!("Training {} to level {}", chart.name(ty), lvl + 1));
        return Ok(true);
    }
    Ok(false)
}
