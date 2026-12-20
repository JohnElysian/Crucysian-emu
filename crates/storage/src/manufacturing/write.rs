use super::*;
use crate::{
    inventory::InventoryItem,
    inventory_trash::retire_consumed_stack,
    item_moves::{self, RelocatedItem},
    player_corporations::{LedgerEntry, character_party, ledger_move, sink_party},
};
use crucysian_domain::{clock::FILETIME_SECOND, flags::HANGAR};

pub(super) struct Plan {
    pub quote: Quote,
    print: Blueprint,
    inputs: Vec<Stack>,
    owner: i64,
}
#[derive(Debug, Clone, Copy)]
struct Stack {
    item: i64,
    ty: i64,
    quantity: i64,
}
impl Stack {
    fn row(self, actor: Actor, station: i64, flag: u32, singleton: i64) -> InventoryItem {
        InventoryItem {
            item: crate::Item {
                id: self.item as u64,
                type_id: self.ty as u64,
                owner_id: actor.character,
                location_id: station as u64,
                quantity: self.quantity as u64,
            },
            flag_id: flag,
            encoded_singleton: singleton as u64,
        }
    }
}
fn relocated(item: InventoryItem, station: i64, flag: u32) -> RelocatedItem {
    RelocatedItem {
        from_location: station as u64,
        from_flag: flag,
        from_owner: item.item.owner_id,
        item,
    }
}
pub(super) fn prepare(
    tx: &Transaction<'_>,
    actor: Actor,
    req: Install,
    catalog: &Catalog,
    trained: &Levels,
) -> Result<Plan> {
    let now = id(actor.now)?;
    let station = catalog
        .facilities
        .get(&req.station)
        .filter(|s| s.lines().contains(&req.line))
        .ok_or(Error::Invalid(
            "Select a manufacturing line at this station.",
        ))?;
    let pilot = id(actor.character)?;
    let print = blueprint(tx, pilot, req.blueprint)?;
    if print.station != req.station || print.quantity < 1 {
        return Err(Error::Invalid(
            "Place the blueprint in your hangar at this station.",
        ));
    }
    let starts = tx
        .prepare_cached(
            "SELECT coalesce(max(ends_at),?3) FROM manufacturing_jobs
        WHERE station_id=?1 AND line_id=?2 AND ends_at>?3",
        )?
        .query_row((req.station, req.line, now), |r| r.get(0))?;
    // A player may have spent several minutes reading the quote. Only a
    // future queue delay can violate their selected latest start time.
    if starts > req.latest_start.max(now) {
        return Err(Error::Conflict(
            "This line is now busy. Select a line again.",
        ));
    }
    let mut quote = catalog.plan(print, req.runs, trained, &Counts::new(), starts)?;
    let mut inputs = Vec::new();
    // Use only loose personal hangar stacks. A fitted item, escrowed
    // order, container or another job's input cannot contribute.
    let mut q = tx.prepare_cached(
        "SELECT i.id,i.type_id,i.quantity FROM items i
        JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.location_id=?2
        AND m.flag_id=4 AND m.encoded_singleton=0 AND i.id<>?3
        AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id)
        ORDER BY i.id",
    )?;
    let mut rows = q.query((pilot, req.station, req.blueprint))?;
    let mut outstanding = quote.consume.len();
    while let Some(r) = rows.next()? {
        let ty = r.get(1)?;
        if !quote.consume.contains_key(&ty) {
            continue;
        }
        let Some(missing) = quote.missing.get_mut(&ty) else {
            continue;
        };
        let quantity = r.get(2)?;
        if inputs.len() >= MAX_MATERIAL_STACKS {
            return Err(Error::Invalid(
                "Stack your materials together and try again.",
            ));
        }
        inputs.push(Stack {
            item: r.get(0)?,
            ty,
            quantity,
        });
        *missing -= quantity;
        if *missing <= 0 {
            quote.missing.remove(&ty);
            outstanding -= 1;
        }
        if outstanding == 0 {
            break;
        }
    }
    Ok(Plan {
        quote,
        print,
        inputs,
        owner: station.owner,
    })
}

fn create(
    tx: &Transaction<'_>,
    actor: Actor,
    ty: i64,
    quantity: i64,
    station: i64,
    flag: u32,
) -> Result<InventoryItem> {
    let ranges = characters::StaticIdCheck::load(tx)?;
    let item = characters::allocate_skill_item(tx, &ranges)?;
    create_stack(tx, actor, station, flag, Stack { item, ty, quantity }, 0)
}
fn create_stack(
    tx: &Transaction<'_>,
    actor: Actor,
    station: i64,
    flag: u32,
    stack: Stack,
    singleton: i64,
) -> Result<InventoryItem> {
    let Stack { item, ty, quantity } = stack;
    tx.prepare_cached(
        "INSERT INTO items(id,type_id,owner_id,location_id,quantity) VALUES(?1,?2,?3,?4,?5)",
    )?
    .execute((item, ty, id(actor.character)?, station, quantity))?;
    item_moves::restore_metadata(tx, item, i64::from(flag), singleton)?;
    Ok(stack.row(actor, station, flag, singleton))
}
fn resize(
    tx: &Transaction<'_>,
    actor: Actor,
    station: i64,
    mut stack: Stack,
    left: i64,
    moves: &mut MoveReceipt,
) -> Result<()> {
    let was = stack.quantity;
    if left <= 0 || left >= was {
        return Err(Error::Invalid("Invalid manufacturing stack split."));
    }
    item_moves::set_stack(tx, stack.item, station, left, i64::from(HANGAR), 0)?;
    stack.quantity = left;
    moves
        .resized
        .push((stack.row(actor, station, HANGAR, 0), was as u64));
    Ok(())
}
fn install_print(
    tx: &Transaction<'_>,
    actor: Actor,
    bp: Blueprint,
    runs: i64,
    moves: &mut MoveReceipt,
) -> Result<i64> {
    let stack = Stack {
        item: bp.item,
        ty: bp.ty,
        quantity: bp.quantity,
    };
    if bp.quantity > 1 {
        if bp.singleton != 0
            || bp.material_level != 0
            || bp.productivity_level != 0
            || bp.remaining != -1
        {
            return Err(Error::Invalid(
                "Separate this blueprint from the stack first.",
            ));
        }
        resize(tx, actor, bp.station, stack, bp.quantity - 1, moves)?;
        let print = create(tx, actor, bp.ty, 1, bp.station, FACTORY_FLAG)?;
        let item = id(print.item.id)?;
        moves.created.push(print);
        return Ok(item);
    }
    if bp.singleton == 2
        && tx
            .prepare_cached(
                "UPDATE manufacturing_blueprints SET licensed_runs=licensed_runs-?2
        WHERE item_id=?1 AND licensed_runs>=?2",
            )?
            .execute((bp.item, runs))?
            != 1
    {
        return Err(Error::Conflict("Blueprint license changed."));
    }
    if tx
        .prepare_cached("UPDATE item_metadata SET flag_id=?2 WHERE item_id=?1 AND flag_id=4")?
        .execute((bp.item, FACTORY_FLAG))?
        != 1
    {
        return Err(Error::Conflict("Blueprint custody changed."));
    }
    moves.moved.push(relocated(
        stack.row(actor, bp.station, FACTORY_FLAG, bp.singleton),
        bp.station,
        HANGAR,
    ));
    Ok(bp.item)
}
fn consume(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    actor: Actor,
    plan: &Plan,
    change: &mut Change,
) -> Result<()> {
    let station = plan.print.station;
    let mut need = plan.quote.consume.clone();
    let mut journal = tx.prepare_cached("INSERT INTO manufacturing_inputs VALUES(?1,?2,?3,?4)")?;
    for &stack in &plan.inputs {
        let n = need
            .get_mut(&stack.ty)
            .ok_or(Error::Invalid("Unknown material."))?;
        let take = stack.quantity.min(*n);
        if take <= 0 {
            return Err(Error::Conflict("Invalid bill of materials."));
        }
        if take == stack.quantity {
            let item = retire_consumed_stack(tx, profile, stack.item as u64, actor.now)?;
            change.moves.retired.push(relocated(item, station, HANGAR));
        } else {
            resize(
                tx,
                actor,
                station,
                stack,
                stack.quantity - take,
                &mut change.moves,
            )?;
        }
        *n -= take;
        journal.execute((change.job, stack.item, stack.ty, take))?;
    }
    if need.values().any(|&n| n != 0) {
        return Err(Error::Conflict("Materials changed before installation."));
    }
    Ok(())
}

fn reserve(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    actor: Actor,
    req: Install,
    plan: Plan,
    approved: i64,
    slots: i64,
) -> Result<Change> {
    let q = &plan.quote;
    if !q.missing.is_empty() {
        return Err(Error::Invalid(
            "The required skills or materials are missing. Check the quote.",
        ));
    }
    if q.cost_minor != approved {
        return Err(Error::Conflict(
            "The installation price changed. Request a fresh quote.",
        ));
    }
    let pilot = id(actor.character)?;
    let pending: i64 = tx
        .prepare_cached(
            "SELECT count(*) FROM manufacturing_jobs WHERE character_id=?1 AND status=0",
        )?
        .query_row([pilot], |r| r.get(0))?;
    if pending >= slots {
        return Err(Error::Invalid(
            "All your manufacturing slots are in use. Deliver a job or train Mass Production.",
        ));
    }
    let end = q
        .starts
        .checked_add(q.seconds * FILETIME_SECOND as i64)
        .ok_or(Error::Invalid("Invalid production date."))?;
    let mut change = Change::default();
    let print = install_print(tx, actor, plan.print, req.runs, &mut change.moves)?;
    change.job=tx.prepare_cached("INSERT INTO manufacturing_jobs(character_id,station_id,line_id,blueprint_id,blueprint_type,
        product_type,runs,quantity,cost_minor,installed_at,starts_at,ends_at)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12) RETURNING job_id")?
        .query_row(params![pilot,req.station,req.line,print,plan.print.ty,q.product,req.runs,q.units,
            q.cost_minor,id(actor.now)?,q.starts,end],|r|r.get(0))?;
    consume(tx, profile, actor, &plan, &mut change)?;
    for tool in &q.returns {
        tx.prepare_cached(
            "INSERT INTO manufacturing_tool_returns(job_id,type_id,quantity,damage_tenths)
            VALUES(?1,?2,?3,?4)",
        )?
        .execute((change.job, tool.ty, tool.quantity, tool.damage_tenths))?;
    }
    let entry = LedgerEntry {
        ref_type: 14,
        amount_minor: q.cost_minor,
        reference: Some(req.station),
        reason: Some(format!("Factory job {}", change.job)),
        actor: pilot,
        now: id(actor.now)?,
    };
    let (balance, _) = ledger_move(
        tx,
        character_party(tx, pilot)?,
        sink_party(plan.owner),
        entry,
    )?;
    change.balance = Some(balance);
    Ok(change)
}

fn deliver_output(
    tx: &Transaction<'_>,
    actor: Actor,
    job: &Job,
    moves: &mut MoveReceipt,
) -> Result<i64> {
    let mut tools = Vec::new();
    let mut read = tx.prepare_cached(
        "SELECT type_id,quantity,damage_tenths
        FROM manufacturing_tool_returns WHERE job_id=?1 ORDER BY type_id",
    )?;
    let mut rows = read.query([job.id])?;
    while let Some(row) = rows.next()? {
        let (ty, n, damage): (i64, i64, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
        if !(1..=quote::MAX_RETURNED_TOOLS - tools.len() as i64).contains(&n)
            || !(1..1000).contains(&damage)
            || ty <= 0
        {
            return Err(Error::Integrity("Invalid factory tool reservation".into()));
        }
        tools.extend(std::iter::repeat_n((ty, damage), n as usize));
    }
    let ranges = characters::StaticIdCheck::load(tx)?;
    let mut ids = characters::allocate_item_batch(tx, &ranges, 1 + tools.len())?.into_iter();
    let output = ids
        .next()
        .ok_or_else(|| Error::Integrity("Missing factory output ID".into()))?;
    moves.created.push(create_stack(
        tx,
        actor,
        job.station,
        HANGAR,
        Stack {
            item: output,
            ty: job.product,
            quantity: job.units,
        },
        0,
    )?);
    for (item, (ty, damage)) in ids.zip(tools) {
        let tool = create_stack(
            tx,
            actor,
            job.station,
            HANGAR,
            Stack {
                item,
                ty,
                quantity: 1,
            },
            1,
        )?;
        tx.prepare_cached("INSERT INTO module_damage(item_id,damage) VALUES(?1,?2)")?
            .execute((item, damage as f64 / 10.))?;
        moves.created.push(tool);
    }
    Ok(output)
}
fn finish(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    actor: Actor,
    station: i64,
    job: i64,
    cancel: bool,
) -> Result<Change> {
    let pilot = id(actor.character)?;
    let now = id(actor.now)?;
    let current = tx
        .prepare_cached(&format!(
            "{JOB_SELECT} WHERE job_id=?1 AND character_id=?2 AND status=0 AND station_id=?3"
        ))?
        .query_row((job, pilot, station), job_row)
        .optional()?
        .ok_or(Error::NotFound)?;
    if !cancel && now < current.ends {
        return Err(Error::Invalid("Production is still in progress."));
    }
    let (singleton,remaining):(i64,i64)=tx.prepare_cached("SELECT m.encoded_singleton,coalesce(b.licensed_runs,-1)
        FROM items i JOIN item_metadata m ON m.item_id=i.id LEFT JOIN manufacturing_blueprints b ON b.item_id=i.id
        WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3 AND i.quantity=1 AND i.type_id=?4 AND m.flag_id=100")?
        .query_row((current.blueprint,pilot,station,current.blueprint_type),|r|Ok((r.get(0)?,r.get(1)?)))
        .optional()?.ok_or(Error::Conflict("Blueprint is no longer installed."))?;
    let mut change = Change {
        job,
        ..Default::default()
    };
    let output = if cancel {
        None
    } else {
        Some(deliver_output(tx, actor, &current, &mut change.moves)?)
    };
    // Keep ends_at unchanged. Cancelling does not advance the station's
    // queue and never refunds consumed inputs or fees.
    let status = if cancel { CANCELLED } else { DELIVERED };
    if tx
        .prepare_cached(
            "UPDATE manufacturing_jobs SET status=?2,completed_at=?3,output_item=?4
        WHERE job_id=?1 AND status=0",
        )?
        .execute((job, status, now, output))?
        != 1
    {
        return Err(Error::Conflict("Job is already complete."));
    }
    let print = Stack {
        item: current.blueprint,
        ty: current.blueprint_type,
        quantity: 1,
    };
    let spent = singleton == 2 && remaining == 0;
    if tx.prepare_cached("UPDATE item_metadata SET flag_id=4, encoded_singleton=?2 WHERE item_id=?1 AND flag_id=100")?
        .execute((print.item,if spent {0} else {singleton}))? != 1 {
        return Err(Error::Conflict("Installed blueprint changed."));
    }
    if spent {
        let used = retire_consumed_stack(tx, profile, print.item as u64, actor.now)?;
        change
            .moves
            .retired
            .push(relocated(used, station, FACTORY_FLAG));
    } else {
        change.moves.moved.push(relocated(
            print.row(actor, station, HANGAR, singleton),
            station,
            FACTORY_FLAG,
        ));
    }
    Ok(change)
}

impl Storage {
    fn factory_change<P: Send + 'static>(
        &self,
        actor: Actor,
        station: i64,
        mutate: impl FnOnce(&Transaction<'_>, &CharacterStateSnapshot) -> Result<Change>
        + Send
        + 'static,
        publish: impl FnOnce(&Change) -> Result<P> + Send + 'static,
    ) -> Result<P> {
        self.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let p = docked(&tx, actor, station)?;
            crate::wallet_reads::validate_isk_history(&tx, &p)?;
            let change = mutate(&tx, &p)?;
            item_moves::bump_revision(&tx, id(actor.character)?)?;
            crate::wallet_reads::validate_isk_history(&tx, &p)?;
            let delivery = publish(&change)?;
            tx.commit()?;
            Ok(delivery)
        })
    }

    pub fn install_manufacturing<P: Send + 'static>(
        &self,
        actor: Actor,
        req: Install,
        approved: i64,
        catalog: Arc<Catalog>,
        rules: Arc<SkillRules>,
        publish: impl FnOnce(&Change) -> Result<P> + Send + 'static,
    ) -> Result<P> {
        let evaluator = self.dogma_transition_evaluator()?;
        self.factory_change(
            actor,
            req.station,
            move |tx, profile| {
                let trained = levels(skills::settled_snapshot(
                    tx,
                    actor.request(),
                    &rules,
                    evaluator,
                )?);
                let plan = prepare(tx, actor, req, &catalog, &trained)?;
                reserve(tx, profile, actor, req, plan, approved, trained.slots())
            },
            publish,
        )
    }
    pub fn complete_manufacturing<P: Send + 'static>(
        &self,
        actor: Actor,
        station: i64,
        job: i64,
        cancel: bool,
        publish: impl FnOnce(&Change) -> Result<P> + Send + 'static,
    ) -> Result<P> {
        self.factory_change(
            actor,
            station,
            move |tx, profile| finish(tx, profile, actor, station, job, cancel),
            publish,
        )
    }
}
