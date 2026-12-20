use super::*;
use rusqlite::Connection;

pub(crate) fn migrate(tx: &Transaction<'_>) -> crate::Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE reprocessing_operations(
        fingerprint BLOB PRIMARY KEY CHECK(typeof(fingerprint)='blob' AND length(fingerprint)=32),
        request_key BLOB NOT NULL CHECK(length(request_key)=32),
        account_id INTEGER NOT NULL REFERENCES accounts(id),character_id INTEGER NOT NULL REFERENCES characters(id),
        context_revision INTEGER NOT NULL CHECK(context_revision>0),station_id INTEGER NOT NULL CHECK(station_id>0),
        owner_id INTEGER NOT NULL CHECK(owner_id>0),catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0),
        catalog_manifest_sha256 BLOB NOT NULL CHECK(length(catalog_manifest_sha256)=32),effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0),
        policy_version INTEGER NOT NULL CHECK(policy_version=1),plan BLOB NOT NULL CHECK(typeof(plan)='blob' AND length(plan) BETWEEN 1 AND 8388608),
        total_inputs INTEGER NOT NULL CHECK(total_inputs BETWEEN 1 AND 65536),
        staged INTEGER NOT NULL DEFAULT 0 CHECK(staged BETWEEN 0 AND total_inputs),
        consumed INTEGER NOT NULL DEFAULT 0 CHECK(consumed BETWEEN 0 AND staged),
        state INTEGER NOT NULL DEFAULT 0 CHECK(state BETWEEN 0 AND 4),
        CHECK(state<>1 OR staged=total_inputs),CHECK(state NOT IN(2,3) OR consumed=total_inputs),CHECK(state<>4 OR consumed=0));
      CREATE INDEX reprocessing_requests ON reprocessing_operations(character_id,request_key,effective_filetime);
      CREATE UNIQUE INDEX reprocessing_one_pending ON reprocessing_operations(character_id) WHERE state<3;
      CREATE TABLE reprocessing_inputs(
        operation BLOB NOT NULL REFERENCES reprocessing_operations(fingerprint),ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 65535),
        item_id INTEGER NOT NULL REFERENCES items(id),type_id INTEGER NOT NULL CHECK(type_id>0),
        quantity INTEGER NOT NULL CHECK(quantity BETWEEN 1 AND 2147483647),singleton INTEGER NOT NULL CHECK(singleton BETWEEN 0 AND 2147483647),
        portion_size INTEGER NOT NULL CHECK(portion_size>0),consumed_quantity INTEGER NOT NULL CHECK(consumed_quantity>0),
        remainder INTEGER NOT NULL CHECK(remainder>=0 AND remainder<portion_size),
        PRIMARY KEY(operation,ordinal),UNIQUE(operation,item_id),CHECK(quantity=consumed_quantity+remainder),CHECK(consumed_quantity%portion_size=0));
      CREATE INDEX reprocessing_item_locks ON reprocessing_inputs(item_id,operation);
      CREATE TABLE reprocessing_consumptions(
        operation BLOB NOT NULL,ordinal INTEGER NOT NULL,PRIMARY KEY(operation,ordinal),
        FOREIGN KEY(operation,ordinal) REFERENCES reprocessing_inputs(operation,ordinal));
      CREATE TABLE reprocessing_materials(
        operation BLOB NOT NULL REFERENCES reprocessing_operations(fingerprint),type_id INTEGER NOT NULL CHECK(type_id>0),
        base INTEGER NOT NULL CHECK(typeof(base)='integer' AND base>=0),client INTEGER NOT NULL CHECK(typeof(client)='integer' AND client>=0),
        station INTEGER NOT NULL CHECK(typeof(station)='integer' AND station>=0),waste INTEGER NOT NULL CHECK(typeof(waste)='integer' AND waste>=0),
        delivered INTEGER NOT NULL DEFAULT 0 CHECK(typeof(delivered)='integer' AND delivered BETWEEN 0 AND client),
        last_delivery_ordinal INTEGER NOT NULL DEFAULT -1 CHECK(last_delivery_ordinal BETWEEN -1 AND 65535),
        PRIMARY KEY(operation,type_id),CHECK(base=client+station+waste));
      CREATE INDEX reprocessing_pending_materials ON reprocessing_materials(operation,type_id) WHERE delivered<client;
      CREATE TABLE reprocessing_deliveries(
        operation BLOB NOT NULL REFERENCES reprocessing_operations(fingerprint),ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 65535),
        item_id INTEGER NOT NULL UNIQUE REFERENCES items(id),type_id INTEGER NOT NULL,quantity INTEGER NOT NULL CHECK(quantity BETWEEN 1 AND 2147483647),
        PRIMARY KEY(operation,ordinal),FOREIGN KEY(operation,type_id) REFERENCES reprocessing_materials(operation,type_id));
      CREATE INDEX reprocessing_delivered_material ON reprocessing_deliveries(operation,type_id);
      CREATE TABLE reprocessing_write_permits(item_id INTEGER PRIMARY KEY REFERENCES items(id),operation BLOB NOT NULL REFERENCES reprocessing_operations(fingerprint));
      CREATE TRIGGER reprocessing_parent_no_replace BEFORE INSERT ON reprocessing_operations
       WHEN EXISTS(SELECT 1 FROM reprocessing_operations WHERE fingerprint=NEW.fingerprint)
       BEGIN SELECT RAISE(ABORT,'reprocessing parent cannot be replaced'); END;
      CREATE TRIGGER reprocessing_parent_identity BEFORE UPDATE ON reprocessing_operations
       WHEN NEW.fingerprint<>OLD.fingerprint OR NEW.request_key<>OLD.request_key OR NEW.account_id<>OLD.account_id OR NEW.character_id<>OLD.character_id
         OR NEW.context_revision<>OLD.context_revision OR NEW.station_id<>OLD.station_id OR NEW.owner_id<>OLD.owner_id
         OR NEW.catalog_generation<>OLD.catalog_generation OR NEW.catalog_manifest_sha256<>OLD.catalog_manifest_sha256
         OR NEW.effective_filetime<>OLD.effective_filetime OR NEW.policy_version<>OLD.policy_version OR NEW.plan<>OLD.plan OR NEW.total_inputs<>OLD.total_inputs
         OR NEW.staged<OLD.staged OR NEW.consumed<OLD.consumed OR OLD.state>=3
         OR NOT(NEW.state=OLD.state OR (OLD.state=0 AND NEW.state IN(1,4)) OR (OLD.state=1 AND NEW.state=2)
            OR (OLD.state=1 AND NEW.state=4 AND OLD.consumed=0 AND NEW.consumed=0 AND NOT EXISTS(SELECT 1 FROM reprocessing_write_permits WHERE operation=OLD.fingerprint))
            OR (OLD.state=2 AND NEW.state=3))
       BEGIN SELECT RAISE(ABORT,'invalid reprocessing parent transition'); END;
      CREATE TRIGGER reprocessing_parent_no_delete BEFORE DELETE ON reprocessing_operations BEGIN SELECT RAISE(ABORT,'reprocessing history cannot be deleted'); END;
      CREATE TRIGGER reprocessing_parent_progress BEFORE UPDATE ON reprocessing_operations
       WHEN NEW.staged<>(SELECT coalesce(max(ordinal)+1,0) FROM reprocessing_inputs WHERE operation=NEW.fingerprint)
        OR NEW.consumed<>(SELECT coalesce(max(ordinal)+1,0) FROM reprocessing_consumptions WHERE operation=NEW.fingerprint)
        OR (NEW.state=3 AND (EXISTS(SELECT 1 FROM reprocessing_write_permits WHERE operation=NEW.fingerprint)
          OR EXISTS(SELECT 1 FROM reprocessing_materials m WHERE m.operation=NEW.fingerprint AND m.delivered<m.client)))
       BEGIN SELECT RAISE(ABORT,'reprocessing cursors require exact committed work'); END;
      CREATE TRIGGER reprocessing_parent_revision AFTER INSERT ON reprocessing_operations BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER reprocessing_parent_update_revision AFTER UPDATE ON reprocessing_operations BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER reprocessing_input_sequence BEFORE INSERT ON reprocessing_inputs
       WHEN EXISTS(SELECT 1 FROM reprocessing_inputs WHERE operation=NEW.operation AND (ordinal=NEW.ordinal OR item_id=NEW.item_id))
        OR NOT EXISTS(SELECT 1 FROM reprocessing_operations WHERE fingerprint=NEW.operation AND state=0)
        OR NEW.ordinal<>(SELECT coalesce(max(ordinal)+1,0) FROM reprocessing_inputs WHERE operation=NEW.operation)
       BEGIN SELECT RAISE(ABORT,'invalid reprocessing input sequence'); END;
      CREATE TRIGGER reprocessing_consumption_valid BEFORE INSERT ON reprocessing_consumptions
       WHEN EXISTS(SELECT 1 FROM reprocessing_consumptions WHERE operation=NEW.operation AND ordinal=NEW.ordinal)
        OR NEW.ordinal<>(SELECT coalesce(max(ordinal)+1,0) FROM reprocessing_consumptions WHERE operation=NEW.operation)
        OR NOT EXISTS(SELECT 1 FROM reprocessing_operations WHERE fingerprint=NEW.operation AND state=1)
       BEGIN SELECT RAISE(ABORT,'invalid reprocessing consumption sequence'); END;
      CREATE TRIGGER reprocessing_consumption_item BEFORE INSERT ON reprocessing_consumptions
       WHEN NOT EXISTS(SELECT 1 FROM reprocessing_inputs r JOIN reprocessing_operations p ON p.fingerprint=r.operation
          JOIN items i ON i.id=r.item_id JOIN item_metadata m ON m.item_id=i.id
          WHERE r.operation=NEW.operation AND r.ordinal=NEW.ordinal AND i.owner_id=p.character_id AND i.type_id=r.type_id
           AND m.encoded_singleton=r.singleton AND ((r.remainder=0 AND i.location_id=10 AND i.quantity=r.quantity AND m.flag_id=146)
             OR (r.remainder>0 AND i.location_id=p.station_id AND i.quantity=r.remainder AND m.flag_id=4)))
       BEGIN SELECT RAISE(ABORT,'consumption requires actual terminal item or remainder'); END;
      CREATE TRIGGER reprocessing_material_insert BEFORE INSERT ON reprocessing_materials
       WHEN EXISTS(SELECT 1 FROM reprocessing_materials WHERE operation=NEW.operation AND type_id=NEW.type_id)
        OR NOT EXISTS(SELECT 1 FROM reprocessing_operations WHERE fingerprint=NEW.operation AND state=1)
       BEGIN SELECT RAISE(ABORT,'material credit requires consuming operation'); END;
      CREATE TRIGGER reprocessing_material_update BEFORE UPDATE ON reprocessing_materials
       WHEN NEW.operation<>OLD.operation OR NEW.type_id<>OLD.type_id OR NOT(
        (EXISTS(SELECT 1 FROM reprocessing_operations WHERE fingerprint=NEW.operation AND state=1)
         AND NEW.base>=OLD.base AND NEW.client>=OLD.client AND NEW.station>=OLD.station AND NEW.waste>=OLD.waste
         AND NEW.delivered=OLD.delivered AND NEW.last_delivery_ordinal=OLD.last_delivery_ordinal)
        OR (EXISTS(SELECT 1 FROM reprocessing_operations WHERE fingerprint=NEW.operation AND state=2)
         AND NEW.base=OLD.base AND NEW.client=OLD.client AND NEW.station=OLD.station AND NEW.waste=OLD.waste
         AND NEW.last_delivery_ordinal>OLD.last_delivery_ordinal
         AND EXISTS(SELECT 1 FROM reprocessing_deliveries d WHERE d.operation=NEW.operation AND d.type_id=NEW.type_id
             AND d.ordinal=NEW.last_delivery_ordinal AND d.quantity=NEW.delivered-OLD.delivered)))
       BEGIN SELECT RAISE(ABORT,'invalid material credit accumulation'); END;
      CREATE TRIGGER reprocessing_material_no_delete BEFORE DELETE ON reprocessing_materials BEGIN SELECT RAISE(ABORT,'material credit history cannot be deleted'); END;
      CREATE TRIGGER reprocessing_delivery_valid BEFORE INSERT ON reprocessing_deliveries
       WHEN EXISTS(SELECT 1 FROM reprocessing_deliveries WHERE (operation=NEW.operation AND ordinal=NEW.ordinal) OR item_id=NEW.item_id)
        OR NEW.ordinal<>(SELECT coalesce(max(ordinal)+1,0) FROM reprocessing_deliveries WHERE operation=NEW.operation)
        OR NOT EXISTS(SELECT 1 FROM reprocessing_materials WHERE operation=NEW.operation AND type_id=NEW.type_id)
        OR NOT EXISTS(SELECT 1 FROM reprocessing_operations p JOIN items i ON i.id=NEW.item_id JOIN item_metadata m ON m.item_id=i.id
          WHERE p.fingerprint=NEW.operation AND p.state=2 AND i.owner_id=p.character_id AND i.location_id=p.station_id
          AND i.type_id=NEW.type_id AND i.quantity=NEW.quantity AND m.flag_id=4 AND m.encoded_singleton=0)
        OR NEW.quantity>(SELECT client-delivered FROM reprocessing_materials WHERE operation=NEW.operation AND type_id=NEW.type_id)
       BEGIN SELECT RAISE(ABORT,'delivery exceeds canonical material credit'); END;
      CREATE TRIGGER reprocessing_delivery_debit AFTER INSERT ON reprocessing_deliveries
       BEGIN UPDATE reprocessing_materials SET delivered=delivered+NEW.quantity,last_delivery_ordinal=NEW.ordinal WHERE operation=NEW.operation AND type_id=NEW.type_id; END;
      CREATE TRIGGER reprocessing_permit_valid BEFORE INSERT ON reprocessing_write_permits
       WHEN NOT EXISTS(SELECT 1 FROM reprocessing_inputs i JOIN reprocessing_operations p ON p.fingerprint=i.operation
         WHERE i.operation=NEW.operation AND i.item_id=NEW.item_id AND p.state=1
         AND NOT EXISTS(SELECT 1 FROM reprocessing_consumptions c WHERE c.operation=i.operation AND c.ordinal=i.ordinal))
       BEGIN SELECT RAISE(ABORT,'invalid reprocessing mutation permit'); END;
    "#)?;
    for table in [
        "reprocessing_inputs",
        "reprocessing_consumptions",
        "reprocessing_deliveries",
    ] {
        for action in ["UPDATE", "DELETE"] {
            tx.execute_batch(&format!("CREATE TRIGGER {table}_immutable_{action} BEFORE {action} ON {table} BEGIN SELECT RAISE(ABORT,'reprocessing audit is immutable'); END;"))?;
        }
    }
    for table in [
        "reprocessing_inputs",
        "reprocessing_consumptions",
        "reprocessing_materials",
        "reprocessing_deliveries",
    ] {
        let actions = if table == "reprocessing_materials" {
            &["INSERT", "UPDATE"][..]
        } else {
            &["INSERT"][..]
        };
        for action in actions {
            tx.execute_batch(&format!("CREATE TRIGGER {table}_revision_{action} AFTER {action} ON {table} BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=(SELECT character_id FROM reprocessing_operations WHERE fingerprint=NEW.operation); END;"))?;
        }
    }
    // All generic item paths must respect pending input custody and permanent
    // terminal identities. The permits exist only inside the consuming TX.
    let protected = "EXISTS(SELECT 1 FROM reprocessing_inputs r JOIN reprocessing_operations p ON p.fingerprint=r.operation WHERE r.item_id=OLD.id AND p.state<3) OR EXISTS(SELECT 1 FROM reprocessing_inputs r JOIN reprocessing_consumptions c ON c.operation=r.operation AND c.ordinal=r.ordinal WHERE r.item_id=OLD.id AND r.remainder=0)";
    for action in ["UPDATE", "DELETE"] {
        tx.execute_batch(&format!("CREATE TRIGGER reprocessing_item_{action} BEFORE {action} ON items WHEN ({protected}) AND NOT EXISTS(SELECT 1 FROM reprocessing_write_permits WHERE item_id=OLD.id) BEGIN SELECT RAISE(ABORT,'reprocessing input custody is locked or terminal'); END;"))?;
    }
    for table in ["item_metadata", "item_custom_names"] {
        tx.execute_batch(&format!("CREATE TRIGGER reprocessing_{table}_identity BEFORE UPDATE OF item_id ON {table}
         WHEN NEW.item_id<>OLD.item_id AND EXISTS(SELECT 1 FROM reprocessing_inputs r JOIN reprocessing_operations p ON p.fingerprint=r.operation
          WHERE r.item_id IN(OLD.item_id,NEW.item_id) AND (p.state<3 OR EXISTS(SELECT 1 FROM reprocessing_consumptions c WHERE c.operation=r.operation AND c.ordinal=r.ordinal AND r.remainder=0)))
         BEGIN SELECT RAISE(ABORT,'reprocessing metadata identities are immutable'); END;"))?;
        for action in ["INSERT", "UPDATE", "DELETE"] {
            let row = if action == "DELETE" { "OLD" } else { "NEW" };
            let also_old = if action == "UPDATE" {
                " OR r.item_id=OLD.item_id"
            } else {
                ""
            };
            tx.execute_batch(&format!("CREATE TRIGGER reprocessing_{table}_{action} BEFORE {action} ON {table} WHEN (
             EXISTS(SELECT 1 FROM reprocessing_inputs r JOIN reprocessing_operations p ON p.fingerprint=r.operation WHERE (r.item_id={row}.item_id{also_old}) AND p.state<3)
             OR EXISTS(SELECT 1 FROM reprocessing_inputs r JOIN reprocessing_consumptions c ON c.operation=r.operation AND c.ordinal=r.ordinal WHERE (r.item_id={row}.item_id{also_old}) AND r.remainder=0))
             AND NOT EXISTS(SELECT 1 FROM reprocessing_write_permits WHERE item_id={row}.item_id)
             BEGIN SELECT RAISE(ABORT,'reprocessing metadata custody is locked or terminal'); END;"))?;
        }
    }
    for action in ["INSERT", "UPDATE OF location_id"] {
        let suffix = if action == "INSERT" { "insert" } else { "move" };
        tx.execute_batch(&format!("CREATE TRIGGER reprocessing_child_{suffix} BEFORE {action} ON items WHEN
         EXISTS(SELECT 1 FROM reprocessing_inputs r JOIN reprocessing_operations p ON p.fingerprint=r.operation WHERE r.item_id=NEW.location_id AND p.state<3)
         OR EXISTS(SELECT 1 FROM reprocessing_inputs r JOIN reprocessing_consumptions c ON c.operation=r.operation AND c.ordinal=r.ordinal WHERE r.item_id=NEW.location_id AND r.remainder=0)
         BEGIN SELECT RAISE(ABORT,'cannot place items in reprocessing custody'); END;"))?;
    }
    Ok(())
}

pub(crate) fn require_no_incomplete_reprocessing(
    tx: &Transaction<'_>,
    character: i64,
) -> crate::Result<()> {
    let pending: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM reprocessing_operations WHERE character_id=?1 AND state<3)")?.query_row([character],
        |r| r.get(0),
    )?;
    if pending {
        return Err(Error::Conflict("character has unfinished reprocessing"));
    }
    Ok(())
}
impl Storage {
    pub fn reprocessing_progress(
        &self,
        plan: Arc<PreparedReprocessing>,
    ) -> crate::Result<ReprocessingReceipt> {
        self.read(move|conn|{let (consumed,delivered,state):(u32,u32,u8)=conn.prepare_cached("SELECT consumed,(SELECT coalesce(max(ordinal)+1,0) FROM reprocessing_deliveries WHERE operation=p.fingerprint),state FROM reprocessing_operations p WHERE fingerprint=?1")?.query_row([plan.fingerprint.as_slice()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            Ok(ReprocessingReceipt{consumed_inputs:consumed,total_inputs:plan.total_inputs(),delivered_stacks:delivered,complete:state==3,changes:vec![]})})
    }
    /// Look up an exact pending plan before validating old (possibly already
    /// consumed) source IDs. None IDs means recover the sole pending operation.
    pub fn find_reprocessing(
        &self,
        request: ReprocessingRequest,
        mut ids: Option<Vec<u64>>,
        catalog: Arc<RuleCatalog>,
    ) -> crate::Result<Option<Arc<PreparedReprocessing>>> {
        request.validate()?;
        if let Some(ids) = ids.as_mut() {
            if ids.is_empty() || ids.len() > MAX_INPUTS {
                return Err(Error::Invalid("invalid reprocessing selection"));
            }
            ids.sort_unstable();
            if ids.windows(2).any(|p| p[0] == p[1]) {
                return Err(Error::Invalid("duplicate reprocessing input"));
            }
        }
        let expected_source = (catalog.generation, catalog.manifest);
        let result=self.read(move|conn|{
            let tx=conn.transaction()?;context(&tx,request,&catalog)?;
            let pending:Option<(Vec<u8>,Vec<u8>)>=tx.prepare_cached("SELECT fingerprint,plan FROM reprocessing_operations WHERE character_id=?1 AND state<3")?.query_row([id(request.character_id)?],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            let selected=if pending.is_some(){pending}else if let Some(ids)=ids {
                let key=request_key(request,ids.into_iter());
                tx.prepare_cached("SELECT p.fingerprint,p.plan FROM reprocessing_operations p WHERE p.character_id=?1 AND p.request_key=?2 AND p.state=3
                 AND NOT EXISTS(SELECT 1 FROM reprocessing_inputs r JOIN items i ON i.id=r.item_id JOIN item_metadata m ON m.item_id=i.id
                    WHERE r.operation=p.fingerprint AND i.owner_id=p.character_id AND i.location_id=p.station_id AND m.flag_id=4 AND i.quantity>=r.portion_size)
                 ORDER BY p.effective_filetime DESC LIMIT 1")?.query_row(params![id(request.character_id)?,key.as_slice()],|r|Ok((r.get(0)?,r.get(1)?))).optional()?
            }else{None};tx.commit()?;Ok(selected)
        })?;
        result
            .map(|(hash, bytes)| {
                PreparedReprocessing::decode(bytes, &hash).and_then(|p| {
                    if p.body.request.account_id != request.account_id
                        || p.body.request.character_id != request.character_id
                        || p.body.request.context_revision != request.context_revision
                        || p.body.request.station_id != request.station_id
                        || p.body.request.active_ship_id != request.active_ship_id
                        || p.body.generation != expected_source.0
                        || p.body.manifest != expected_source.1
                    {
                        return Err(Error::Conflict(
                            "pending reprocessing context no longer matches",
                        ));
                    }
                    Ok(Arc::new(p))
                })
            })
            .transpose()
    }
    pub fn begin_reprocessing(
        &self,
        plan: Arc<PreparedReprocessing>,
        catalog: Arc<RuleCatalog>,
    ) -> crate::Result<()> {
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=context(&tx,plan.body.request,&catalog)?;
            let exists:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM reprocessing_operations WHERE fingerprint=?1)")?.query_row([plan.fingerprint.as_slice()],|r|r.get(0))?;
            if exists {tx.commit()?;return Ok(());}
            require_no_incomplete_reprocessing(&tx,id(profile.character_id)?)?;
            let bulk:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM development_bulk_operations p WHERE p.character_id=?1 AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)<p.chunk_count)")?.query_row([id(profile.character_id)?],|r|r.get(0))?;
            if bulk || profile.data_revision!=plan.body.initial_revision {return Err(Error::Conflict("reprocessing admission snapshot changed"));}
            if plan.body.generation!=catalog.generation || plan.body.manifest!=catalog.manifest {return Err(Error::Conflict("prepared reprocessing catalog changed"));}
            tx.prepare_cached("INSERT INTO reprocessing_operations(fingerprint,request_key,account_id,character_id,context_revision,station_id,owner_id,catalog_generation,catalog_manifest_sha256,effective_filetime,policy_version,plan,total_inputs) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,1,?11,?12)")?.execute(params![plan.fingerprint.as_slice(),plan.request_key.as_slice(),id(profile.account_id)?,id(profile.character_id)?,id(profile.context_revision)?,id(profile.docked_station()?)?,plan.body.owner_id,id(plan.body.generation)?,plan.body.manifest.as_slice(),id(plan.body.request.effective_filetime)?,plan.bytes,plan.total_inputs()])?;
            tx.commit()?;Ok(())
        })
    }
    /// Abort is possible only before any consumption; it releases staged locks
    /// while keeping the complete failed plan and all staging audit rows.
    pub fn abort_unconsumed_reprocessing(
        &self,
        plan: Arc<PreparedReprocessing>,
    ) -> crate::Result<ReprocessingReceipt> {
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.prepare_cached("UPDATE reprocessing_operations SET state=4 WHERE fingerprint=?1 AND state IN(0,1) AND consumed=0 AND NOT EXISTS(SELECT 1 FROM reprocessing_write_permits WHERE operation=?1)")?.execute([plan.fingerprint.as_slice()])?;
            let (consumed,delivered,state):(u32,u32,u8)=tx.prepare_cached("SELECT consumed,(SELECT coalesce(max(ordinal)+1,0) FROM reprocessing_deliveries WHERE operation=p.fingerprint),state FROM reprocessing_operations p WHERE fingerprint=?1")?.query_row([plan.fingerprint.as_slice()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            if consumed==0 && state!=4 {return Err(Error::Conflict("unconsumed reprocessing still owns mutation permits"));}
            tx.commit()?;Ok(ReprocessingReceipt{consumed_inputs:consumed,total_inputs:plan.total_inputs(),delivered_stacks:delivered,complete:state==3,changes:vec![]})
        })
    }
    pub fn execute_reprocessing_turn<P, F>(
        &self,
        plan: Arc<PreparedReprocessing>,
        catalog: Arc<RuleCatalog>,
        prepare: F,
    ) -> Result<ReprocessingExecution<P>>
    where
        P: Send + 'static,
        F: FnOnce(&ReprocessingReceipt) -> Result<P> + Send + 'static,
    {
        // Let the writer translate its precise publication-fence triggers
        // after the failed turn rolls back. Keep mailbox errors distinct.
        self.call(move |conn| match turn(conn, &plan, &catalog, prepare) {
            Err(ReprocessingError::Storage(error)) => Err(error),
            result => Ok(result),
        })?
    }
}

fn turn<P, F>(
    conn: &mut Connection,
    plan: &PreparedReprocessing,
    catalog: &RuleCatalog,
    prepare: F,
) -> Result<ReprocessingExecution<P>>
where
    F: FnOnce(&ReprocessingReceipt) -> Result<P>,
{
    if plan.body.generation != catalog.generation || plan.body.manifest != catalog.manifest {
        return Err(Error::Conflict("pending reprocessing source publication changed").into());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    context(&tx, plan.body.request, catalog)?;
    let (hash,staged,consumed,state):(Vec<u8>,u32,u32,u8)=tx.prepare_cached("SELECT fingerprint,staged,consumed,state FROM reprocessing_operations WHERE fingerprint=?1")?.query_row([plan.fingerprint.as_slice()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    if hash != plan.fingerprint || state == 4 {
        return Err(Error::Conflict("reprocessing operation is unavailable").into());
    }
    let mut changes = Vec::with_capacity(TURN_ITEMS);
    let mut completed = consumed;
    let key = plan.fingerprint.as_slice();
    if state == 0 {
        let end = (staged as usize + TURN_ITEMS).min(plan.body.inputs.len());
        for (index, quote) in plan.body.inputs[staged as usize..end].iter().enumerate() {
            if read_input(&tx, plan.body.request, quote.input.item_id)? != quote.input {
                return Err(Error::Conflict("reprocessing input changed before custody").into());
            }
            tx.prepare_cached("INSERT INTO reprocessing_inputs VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")?.execute(params![
                    key,
                    i64::from(staged) + index as i64,
                    id(quote.input.item_id)?,
                    quote.input.type_id,
                    id(quote.input.quantity)?,
                    id_or_zero(quote.input.singleton)?,
                    quote.portion_size,
                    id(quote.consumed_quantity)?,
                    id_or_zero(quote.remainder)?
                ],
            )?;
        }
        tx.prepare_cached("UPDATE reprocessing_operations SET staged=?2,state=?3 WHERE fingerprint=?1")?.execute(params![
                key,
                end as i64,
                if end == plan.body.inputs.len() { 1 } else { 0 }
            ],
        )?;
    } else if state == 1 {
        let end = (consumed as usize + TURN_ITEMS).min(plan.body.inputs.len());
        let mut materials: BTreeMap<u32, [u64; 4]> = BTreeMap::new();
        for (index, quote) in plan.body.inputs[consumed as usize..end].iter().enumerate() {
            if read_input(&tx, plan.body.request, quote.input.item_id)? != quote.input {
                return Err(Error::Conflict("reprocessing locked input changed").into());
            }
            tx.prepare_cached("INSERT INTO reprocessing_write_permits VALUES(?1,?2)")?.execute(params![id(quote.input.item_id)?, key],
            )?;
            let (location, flag, quantity) = if quote.remainder == 0 {
                (JUNKYARD, REPROCESSED_FLAG, quote.input.quantity)
            } else {
                (plan.body.request.station_id, 4, quote.remainder)
            };
            tx.prepare_cached("UPDATE items SET location_id=?2,quantity=?3 WHERE id=?1")?.execute(params![id(quote.input.item_id)?, id(location)?, id(quantity)?],
            )?;
            tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,?3)")?.execute(params![
                    id(quote.input.item_id)?,
                    flag,
                    id_or_zero(quote.input.singleton)?
                ],
            )?;
            tx.prepare_cached("INSERT INTO reprocessing_consumptions VALUES(?1,?2)")?.execute(params![key, i64::from(consumed) + index as i64],
            )?;
            tx.prepare_cached("DELETE FROM reprocessing_write_permits WHERE item_id=?1")?.execute([id(quote.input.item_id)?],
            )?;
            let previous_quantity = quote
                .input
                .inventory(
                    plan.body.request.character_id,
                    plan.body.request.station_id,
                    4,
                    quote.input.quantity,
                )
                .wire_quantity()?;
            changes.push(ItemChange {
                current: quote.input.inventory(
                    plan.body.request.character_id,
                    location,
                    flag,
                    quantity,
                ),
                previous_location: plan.body.request.station_id,
                previous_flag: 4,
                previous_quantity,
            });
            for m in &quote.recoverables {
                let values = materials.entry(m.type_id).or_default();
                for (total, add) in
                    values
                        .iter_mut()
                        .zip([m.base, m.client, m.station, m.unrecoverable])
                {
                    *total = total
                        .checked_add(add)
                        .filter(|v| *v <= i64::MAX as u64)
                        .ok_or(Error::Invalid("material credit overflow"))?;
                }
            }
        }
        for (kind, values) in materials {
            let previous:Option<[i64;4]>=tx.prepare_cached("SELECT base,client,station,waste FROM reprocessing_materials WHERE operation=?1 AND type_id=?2")?.query_row(params![key,kind],|r|Ok([r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?])).optional()?;
            let mut total = [0_i64; 4];
            for i in 0..4 {
                total[i] = previous.unwrap_or([0; 4])[i]
                    .checked_add(id_or_zero(values[i])?)
                    .ok_or(Error::Invalid("material credit storage overflow"))?;
            }
            if previous.is_some() {
                tx.prepare_cached("UPDATE reprocessing_materials SET base=?3,client=?4,station=?5,waste=?6 WHERE operation=?1 AND type_id=?2")?.execute(params![key,kind,total[0],total[1],total[2],total[3]])?;
            } else {
                tx.prepare_cached("INSERT INTO reprocessing_materials(operation,type_id,base,client,station,waste) VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![key, kind, total[0], total[1], total[2], total[3]],
                )?;
            }
        }
        completed = end as u32;
        tx.prepare_cached("UPDATE reprocessing_operations SET consumed=?2,state=?3 WHERE fingerprint=?1")?.execute(params![
                key,
                end as i64,
                if end == plan.body.inputs.len() { 2 } else { 1 }
            ],
        )?;
    } else if state == 2 {
        let available = {
            let mut statement=tx.prepare_cached("SELECT m.type_id,m.client-m.delivered remaining FROM reprocessing_materials m WHERE m.operation=?1 AND m.delivered<m.client ORDER BY m.type_id LIMIT 32")?;
            let rows =
                statement.query_map([key], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, i64>(1)?)))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let static_ids = characters::StaticIdCheck::load(&tx)?;
        let mut ordinal: u32 = tx.prepare_cached("SELECT coalesce(max(ordinal)+1,0) FROM reprocessing_deliveries WHERE operation=?1")?.query_row([key],
            |r| r.get(0),
        )?;
        for (kind, remaining) in available {
            if remaining <= 0 {
                return Err(Error::Integrity("invalid pending material credit".into()).into());
            }
            let mut remaining = remaining;
            while remaining > 0 && changes.len() < TURN_ITEMS {
                if ordinal >= MAX_INPUTS as u32 {
                    return Err(
                        Error::Invalid("reprocessing output identity budget exceeded").into(),
                    );
                }
                let quantity = remaining.min(i64::from(i32::MAX));
                let item_id = characters::allocate_skill_item(&tx, &static_ids)?;
                tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?.execute(params![
                        item_id,
                        kind,
                        id(plan.body.request.character_id)?,
                        id(plan.body.request.station_id)?,
                        quantity
                    ],
                )?;
                tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,4,0)")?.execute([item_id])?;
                tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([item_id])?;
                tx.prepare_cached("INSERT INTO reprocessing_deliveries VALUES(?1,?2,?3,?4,?5)")?.execute(params![key, ordinal, item_id, kind, quantity],
                )?;
                changes.push(ItemChange {
                    current: InventoryItem {
                        item: crate::Item {
                            id: item_id as u64,
                            type_id: u64::from(kind),
                            owner_id: plan.body.request.character_id,
                            location_id: plan.body.request.station_id,
                            quantity: quantity as u64,
                        },
                        flag_id: 4,
                        encoded_singleton: 0,
                    },
                    previous_location: 0,
                    previous_flag: 0,
                    previous_quantity: 0,
                });
                ordinal += 1;
                remaining -= quantity;
            }
            if changes.len() == TURN_ITEMS {
                break;
            }
        }
        let pending:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM reprocessing_materials m WHERE m.operation=?1 AND m.delivered<m.client)")?.query_row([key],|r|r.get(0))?;
        if !pending {
            tx.prepare_cached("UPDATE reprocessing_operations SET state=3 WHERE fingerprint=?1")?.execute([key],
            )?;
        }
    }
    let (delivered,final_state):(u32,u8)=tx.prepare_cached("SELECT (SELECT coalesce(max(ordinal)+1,0) FROM reprocessing_deliveries WHERE operation=p.fingerprint),state FROM reprocessing_operations p WHERE fingerprint=?1")?.query_row([key],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let receipt = ReprocessingReceipt {
        consumed_inputs: completed,
        total_inputs: plan.total_inputs(),
        delivered_stacks: delivered,
        complete: final_state == 3,
        changes,
    };
    let publication = if receipt.changes.is_empty() {
        None
    } else {
        Some(prepare(&receipt)?)
    };
    tx.commit()?;
    Ok(ReprocessingExecution {
        receipt,
        publication,
    })
}
fn id_or_zero(value: u64) -> crate::Result<i64> {
    i64::try_from(value).map_err(|_| Error::Invalid("reprocessing integer exceeds storage range"))
}
