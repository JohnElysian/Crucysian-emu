//! Install an owned implant and rebase active training in one transaction.
use super::*;
use crate::inventory::decode_item;

/// Take one unit of a personal stack for the pilot to wear: the item keeps its
/// identity and moves into the pilot; any rest of the stack stays where it was as a
/// new item with the same name. The caller writes the new metadata. Returns the
/// remainder's ID.
pub(super) fn take_one(
    tx: &Transaction<'_>,
    item_id: u64,
    type_id: u32,
    character: i64,
    location: i64,
    flag: u32,
    quantity: i64,
) -> Result<Option<i64>> {
    let remainder = if quantity > 1 {
        let static_ids = characters::StaticIdCheck::load(tx)?;
        let rest = characters::allocate_skill_item(tx, &static_ids)?;
        tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?.execute(params![rest,type_id,character,location,quantity-1])?;
        tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,0)")?.execute(params![rest,flag])?;
        let name: Option<Option<String>> = tx.prepare_cached("SELECT custom_name FROM item_custom_names WHERE item_id=?1")?.query_row([id(item_id)?], |r| r.get(0)).optional()?;
        if let Some(name) = name { tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,?2)")?.execute(params![rest,name])?; }
        Some(rest)
    } else { None };
    if tx.prepare_cached("UPDATE items SET location_id=?2,quantity=1 WHERE id=?1 AND owner_id=?2 AND location_id=?3 AND quantity=?4")?.execute(params![id(item_id)?,character,location,quantity])? != 1 { return Err(Error::Conflict("worn item changed")); }
    Ok(remainder)
}

fn owned_pilot(tx: &Transaction<'_>, account: i64, character: i64) -> Result<()> {
    let owned: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM characters WHERE id=?1 AND account_id=?2)")?
        .query_row(params![character, account], |r| r.get(0))?;
    if owned { Ok(()) } else { Err(Error::NotFound) }
}

impl Storage {
    /// The pilot's remap (base) attributes, charisma to willpower (164-168), as the
    /// neural remap window shows them: never implant-modified.
    pub fn base_attributes(&self, account_id: u64, character_id: u64) -> Result<TrainingAttributes> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.read(move |conn| {
            let tx = conn.transaction()?;
            owned_pilot(&tx, account, character)?;
            let values = attributes(&tx, character)?;
            tx.commit()?;
            Ok(values)
        })
    }
    /// The pilot's installed implants, `(item, type)` in item order.
    pub fn installed_implants(&self, account_id: u64, character_id: u64) -> Result<Vec<(u64, u32)>> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.read(move |conn| {
            let tx = conn.transaction()?;
            owned_pilot(&tx, account, character)?;
            let implants = {
                let mut q = tx.prepare_cached("SELECT i.id,i.type_id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.location_id=?1 AND m.flag_id=89 ORDER BY i.id LIMIT 64")?;
                let rows = q.query_map([character], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, u32>(1)?)))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            tx.commit()?;
            Ok(implants)
        })
    }
    pub fn remove_implant(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        item_id: u64,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        let evaluator = self.dogma_transition_evaluator()?.ok_or(Error::Conflict(
            "implant removal requires initialized dogma",
        ))?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = owned(&tx, request, &rules)?;
            mutable(&tx, request, &rules)?;
            let character = id(request.character_id)?;
            revision(&tx, character, expected_revision)?;
            let profile = characters::snapshot_in_transaction(&tx, id(request.account_id)?, character)?;
            let ready: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_charge_initialization WHERE character_id=?1)")?.query_row([character], |r| r.get(0))?;
            if !ready { return Err(Error::Conflict("implant removal requires initialized dogma")); }
            let seed = start_transition(&tx, request, &rules, Some(Arc::clone(&evaluator)))?;
            let at = settle(&tx, id(request.account_id)?, character, &rules, now, Some(&evaluator), request.at_sim_time)?;
            let restart = active(&tx, character)?.is_some();
            if restart { stop(&tx, character, at, true)?; }
            crate::inventory_trash::destroy_installed_implant(&tx, &profile, item_id, at)?;
            if restart { begin(&tx, id(request.account_id)?, character, &rules, at, Some(&evaluator), request.at_sim_time)?; }
            touch(&tx, character, at)?;
            let result = snapshot(&tx, character, &rules, at, Some(&evaluator))?;
            complete_transition(&tx, request, seed, result.clone())?;
            let event: i64 = tx.prepare_cached("SELECT event_id FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0")?.query_row([character], |r| r.get(0)).optional()?.ok_or(Error::Integrity("implant removal did not produce a dogma transition".into()))?;
            tx.prepare_cached("INSERT INTO dogma_inventory_transfers VALUES(?1,?2,3,?3,89,1,NULL)")?.execute(params![event,id(item_id)?,character])?;
            tx.commit()?;
            Ok(result)
        })
    }
    pub fn install_implant(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        item_id: u64,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        let evaluator = self.dogma_transition_evaluator()?.ok_or(Error::Conflict(
            "implant installation requires initialized dogma",
        ))?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = owned(&tx, request, &rules)?;
            mutable(&tx, request, &rules)?;
            let character = id(request.character_id)?;
            revision(&tx, character, expected_revision)?;
            let profile = characters::snapshot_in_transaction(&tx, id(request.account_id)?, character)?;
            let ready: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_charge_initialization WHERE character_id=?1)")?.query_row([character], |r| r.get(0))?;
            if !ready { return Err(Error::Conflict("implant installation requires initialized dogma")); }
            let seed = start_transition(&tx, request, &rules, Some(Arc::clone(&evaluator)))?;
            let changes = tx.total_changes();
            let at = settle(&tx, id(request.account_id)?, character, &rules, now, Some(&evaluator), request.at_sim_time)?;
            // FailedPlugInImplant: "You cannot plug in an implant while a skill is
            // being trained" (the client's own message, bodyID 259595).
            if active(&tx, character)?.is_some() { return Err(Error::Refused("FailedPlugInImplant")); }
            let dogma = settled_dogma(&tx, request, &rules, &seed, changes, at, &profile, &evaluator)?;
            let (location, flag): (i64,u32) = tx.prepare_cached("SELECT i.location_id,m.flag_id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2")?.query_row(params![id(item_id)?,character], |r| Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or(Error::NotFound)?;
            if !((profile.is_docked_hangar(location) && flag == 4) || (location == id(profile.ship_item_id)? && flag == 5)) { return Err(Error::Invalid("implant must be in personal hangar or active ship cargo")); }
            let current = { let mut q = tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id JOIN world_ids w ON w.id=i.id AND w.kind='item' WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3")?; let mut rows = q.query(params![id(item_id)?,character,location])?; decode_item(rows.next()?.ok_or(Error::NotFound)?, request.character_id, location as u64)? };
            if current.encoded_singleton != 0 { return Err(Error::Invalid("implant is not a packaged personal item")); }
            let type_id = u32::try_from(current.item.type_id).map_err(|_| Error::Invalid("implant type"))?;
            evaluator.validate_implant_install(&dogma, type_id)?;
            let has_children: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE location_id=?1)")?.query_row([id(item_id)?], |r| r.get(0))?;
            if has_children { return Err(Error::Invalid("implant contains items")); }
            let quantity = id(current.item.quantity)?;
            let remainder = take_one(&tx, item_id, type_id, character, location, flag, quantity)?;
            tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,89,1)")?.execute([id(item_id)?])?;
            touch(&tx, character, at)?;
            let result = snapshot(&tx, character, &rules, at, Some(&evaluator))?;
            complete_transition(&tx, request, seed, result.clone())?;
            let event: i64 = tx.prepare_cached("SELECT event_id FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0")?.query_row([character], |r| r.get(0)).optional()?.ok_or(Error::Integrity("implant installation did not produce a dogma transition".into()))?;
            tx.prepare_cached("INSERT INTO dogma_inventory_transfers VALUES(?1,?2,2,?3,?4,?5,?6)")?.execute(params![event,id(item_id)?,location,flag,quantity,remainder])?;
            tx.commit()?;
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    #[test]
    fn remap_window_reads_are_the_owners_base_values() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("remap.sqlite"))?;
        let pilot = db.create_character_transaction(command(1, "Remap Pilot", 1))?;
        assert_eq!(db.base_attributes(1, pilot.character_id)?.values(), &[20.0; 5]);
        assert!(db.installed_implants(1, pilot.character_id)?.is_empty());
        // Another account's pilot is not found, whatever the request says.
        assert!(matches!(db.base_attributes(2, pilot.character_id), Err(Error::NotFound)));
        assert!(matches!(db.installed_implants(2, pilot.character_id), Err(Error::NotFound)));
        db.shutdown()?;
        Ok(())
    }
}
