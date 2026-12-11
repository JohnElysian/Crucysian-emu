use super::*;

fn next_revision(revision: u64) -> Result<u64> {
    revision
        .checked_add(1)
        .filter(|v| *v <= i64::MAX as u64)
        .ok_or(Error::Invalid("world event revision exhausted"))
}
fn alliance(tx: &Transaction<'_>, owner: Option<u32>) -> Result<()> {
    if let Some(owner) = owner
        && !tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM alliance_profiles WHERE alliance_id=?1)")?.query_row([owner],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(Error::NotFound);
    }
    Ok(())
}
fn influence(value: f64) -> Result<f64> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(Error::Invalid("incursion influence outside zero to one"));
    }
    Ok(value)
}
impl Storage {
    /// Trusted simulation/domain transition. No RPC can directly invoke this.
    /// Owner identity, old state, static source, CAS, time and replay are checked
    /// in the same transaction as the ownership state and immutable event.
    pub fn record_sovereignty_transition(
        &self,
        change: SovereigntyTransition,
    ) -> Result<AppliedReportEvent> {
        let at = id(change.effective_filetime)?;
        let next = next_revision(change.expected_revision)?;
        let mut hash = digest_header(b"sov", change.source);
        hash.update(change.system_id.to_le_bytes());
        hash.update(change.expected_revision.to_le_bytes());
        owner_digest(&mut hash, change.previous_owner_id);
        owner_digest(&mut hash, change.new_owner_id);
        hash.update(at.to_le_bytes());
        let payload = hash.finalize().into();
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;let epoch=universe::new_universe_epoch(&tx)?;source(&tx,change.source)?;
            if let Some(replay)=begin_operation(&tx,change.operation_id,"sov",payload,next)? {tx.commit()?;return Ok(replay);}
            if change.effective_filetime<epoch {return Err(Error::Invalid("sovereignty event predates universe origin"));}
            claimable_system(&tx,change.system_id)?;alliance(&tx,change.previous_owner_id)?;alliance(&tx,change.new_owner_id)?;
            let prior:Option<(Option<u32>,i64,i64)>=tx.prepare_cached("SELECT owner_id,revision,effective_filetime FROM world_sovereignty_state WHERE system_id=?1")?.query_row([change.system_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            let (owner,revision,last)=prior.unwrap_or((None,0,0));
            if revision<0 || revision as u64!=change.expected_revision || owner!=change.previous_owner_id || at<last {return Err(Error::Conflict("sovereignty transition changed or out of order"));}
            if owner==change.new_owner_id {return Err(Error::Invalid("unchanged sovereignty owner"));}
            if revision==0 {
                tx.prepare_cached("INSERT INTO world_sovereignty_state VALUES(?1,?2,?3,?4)")?.execute(params![change.system_id,change.new_owner_id,id(next)?,at])?;
            } else {
                let changed=tx.prepare_cached("UPDATE world_sovereignty_state SET owner_id=?2,revision=?3,effective_filetime=?4 WHERE system_id=?1 AND revision=?5")?.execute(params![change.system_id,change.new_owner_id,id(next)?,at,revision])?;
                if changed!=1 {return Err(Error::Conflict("sovereignty compare-and-swap failed"));}
            }
            tx.prepare_cached("INSERT INTO world_sovereignty_events VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![change.operation_id.as_slice(),change.system_id,owner,change.new_owner_id,at,id(next)?])?;
            tx.commit()?;Ok(AppliedReportEvent{revision:next,replayed:false})
        })
    }
    /// Internal incursion lifecycle facts. Encounter generation, combat and
    /// influence calculation remain the calling NPC domain's responsibility.
    pub fn record_incursion_transition(
        &self,
        change: IncursionTransition,
    ) -> Result<AppliedReportEvent> {
        let incursion = id(change.incursion_id)?;
        let at = id(change.effective_filetime)?;
        let next = next_revision(change.expected_revision)?;
        let mut hash = digest_header(b"incursion", change.source);
        hash.update(incursion.to_le_bytes());
        hash.update(change.expected_revision.to_le_bytes());
        hash.update(at.to_le_bytes());
        match change.action {
            IncursionAction::Start {
                staging_system_id,
                influence: value,
            } => {
                influence(value)?;
                hash.update([1]);
                hash.update(staging_system_id.to_le_bytes());
                hash.update(value.to_bits().to_le_bytes());
            }
            IncursionAction::SetInfluence { influence: value } => {
                influence(value)?;
                hash.update([2]);
                hash.update(value.to_bits().to_le_bytes());
            }
            IncursionAction::End => hash.update([3]),
        }
        let payload = hash.finalize().into();
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;let epoch=universe::new_universe_epoch(&tx)?;source(&tx,change.source)?;
            if let Some(replay)=begin_operation(&tx,change.operation_id,"incursion",payload,next)? {tx.commit()?;return Ok(replay);}
            if change.effective_filetime<epoch {return Err(Error::Invalid("incursion event predates universe origin"));}
            let current:Option<(u32,f64,i64,Option<i64>,i64,i64)>=tx.prepare_cached("SELECT staging_system_id,influence,started_filetime,ended_filetime,effective_filetime,revision FROM world_incursions WHERE incursion_id=?1")?.query_row([incursion],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?;
            let (kind,value)=match change.action {
                IncursionAction::Start{staging_system_id,influence:value}=>{
                    if current.is_some() || change.expected_revision!=0 {return Err(Error::Conflict("incursion already exists"));}system(&tx,staging_system_id)?;
                    tx.prepare_cached("INSERT INTO world_incursions VALUES(?1,?2,?3,?4,NULL,?4,?5)")?.execute(params![incursion,staging_system_id,value,at,id(next)?])?;(1,value)
                }
                action=>{
                    let (_,old,_,ended,last,revision)=current.ok_or(Error::NotFound)?;
                    if ended.is_some() || revision<=0 || revision as u64!=change.expected_revision || at<last {return Err(Error::Conflict("incursion transition changed or out of order"));}
                    let (kind,value,ended)=match action {IncursionAction::SetInfluence{influence:value}=>(2,value,None),IncursionAction::End=>(3,old,Some(at)),IncursionAction::Start{..}=>unreachable!()};
                    if kind==2 && old==value {return Err(Error::Invalid("unchanged incursion influence"));}
                    let changed=tx.prepare_cached("UPDATE world_incursions SET influence=?2,ended_filetime=?3,effective_filetime=?4,revision=?5 WHERE incursion_id=?1 AND revision=?6 AND ended_filetime IS NULL")?.execute(params![incursion,value,ended,at,id(next)?,revision])?;
                    if changed!=1 {return Err(Error::Conflict("incursion compare-and-swap failed"));}(kind,value)
                }
            };
            tx.prepare_cached("INSERT INTO world_incursion_events VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![change.operation_id.as_slice(),incursion,kind,value,at,id(next)?])?;
            tx.commit()?;Ok(AppliedReportEvent{revision:next,replayed:false})
        })
    }
    /// Sole epic-run lifecycle journal for the report. A trusted mission owner
    /// submits Complete only after validating its real terminal mission outcome.
    /// No login, tutorial opt-out, character creation or GM command calls this.
    pub fn record_epic_arc_transition(
        &self,
        change: EpicArcTransition,
        rules: Arc<EpicArcRules>,
    ) -> Result<AppliedReportEvent> {
        if change.run_id == [0; 16] || change.source != rules.source() {
            return Err(Error::Invalid("epic arc run/source identity"));
        }
        let at = id(change.request.now_filetime)?;
        let next = next_revision(change.expected_revision)?;
        let mut hash = digest_header(b"epic_arc", change.source);
        hash.update(rules.identity());
        hash.update(change.request.account_id.to_le_bytes());
        hash.update(change.request.character_id.to_le_bytes());
        hash.update(change.request.expected_context_revision.to_le_bytes());
        hash.update(change.run_id);
        hash.update(change.expected_revision.to_le_bytes());
        hash.update(at.to_le_bytes());
        match change.action {
            EpicArcAction::Begin {
                epic_arc_id,
                starting_agent_id,
            } => {
                hash.update([1]);
                hash.update(epic_arc_id.to_le_bytes());
                hash.update(starting_agent_id.to_le_bytes());
            }
            EpicArcAction::Complete => hash.update([2]),
        }
        let payload = hash.finalize().into();
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;let(profile,epoch)=owned_with_epoch(&tx,change.request)?;source(&tx,change.source)?;
            if profile.delete_prepare_time.is_some_and(|time|time>0) {return Err(Error::Conflict("epic arc character pending deletion"));}
            let character=id(profile.character_id)?;
            let initialized:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_agent_journal_initializations WHERE character_id=?1 AND policy_version=1 AND initialized_filetime=?2)")?.query_row(params![character,id(profile.created_filetime)?],|r|r.get(0))?;
            if !initialized {return Err(Error::IncompleteCharacterProfile);}
            if let Some(replay)=begin_operation(&tx,change.operation_id,"epic_arc",payload,next)? {tx.commit()?;return Ok(replay);}
            if change.request.now_filetime<epoch || change.request.now_filetime<profile.created_filetime {return Err(Error::Invalid("epic arc event predates its origin"));}
            type EpicRunRow = (i64, u32, u32, i64, Option<i64>, i64, Vec<u8>);
            let current:Option<EpicRunRow>=tx.prepare_cached("SELECT character_id,epic_arc_id,starting_agent_id,started_filetime,completed_filetime,revision,rules_sha256 FROM character_epic_arc_runs WHERE run_id=?1")?.query_row([change.run_id.as_slice()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?))).optional()?;
            let kind=match change.action {
                EpicArcAction::Begin{epic_arc_id,starting_agent_id}=>{
                    if current.is_some() || change.expected_revision!=0 || !rules.allows(epic_arc_id,starting_agent_id) {return Err(Error::Conflict("epic arc start changed or unknown"));}
                    let table=registered_table(&tx,3_200_016)?;
                    let agent:bool=tx.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE characterID=?1 AND agentType>1 AND COALESCE(deleted,0)=0)"),[starting_agent_id],|r|r.get(0))?;
                    if !agent {return Err(Error::NotFound);}
                    tx.prepare_cached("INSERT INTO character_epic_arc_runs VALUES(?1,?2,?3,?4,?5,NULL,?6,?7)")?.execute(params![change.run_id.as_slice(),character,epic_arc_id,starting_agent_id,at,id(next)?,rules.identity().as_slice()])?;1
                }
                EpicArcAction::Complete=>{
                    let (owner,arc,agent,started,completed,revision,rule_identity)=current.ok_or(Error::NotFound)?;
                    if owner!=character || completed.is_some() || revision<=0 || revision as u64!=change.expected_revision || at<started || !rules.allows(arc,agent) || rule_identity.as_slice()!=rules.identity() {return Err(Error::Conflict("epic arc completion changed or out of order"));}
                    let changed=tx.prepare_cached("UPDATE character_epic_arc_runs SET completed_filetime=?2,revision=?3 WHERE run_id=?1 AND character_id=?4 AND revision=?5 AND completed_filetime IS NULL")?.execute(params![change.run_id.as_slice(),at,id(next)?,character,revision])?;
                    if changed!=1 {return Err(Error::Conflict("epic arc compare-and-swap failed"));}2
                }
            };
            tx.prepare_cached("INSERT INTO character_epic_arc_events VALUES(?1,?2,?3,?4,?5)")?.execute(params![change.operation_id.as_slice(),change.run_id.as_slice(),kind,at,id(next)?])?;
            tx.commit()?;Ok(AppliedReportEvent{revision:next,replayed:false})
        })
    }
}
