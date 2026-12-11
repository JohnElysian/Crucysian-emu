use super::*;
impl Storage {
    pub fn top_bounties_snapshot(
        &self,
        request: ReportReadRequest,
        max_rows: usize,
    ) -> Result<TopBountiesSnapshot> {
        let max = row_bound(max_rows)?;
        self.read(move|conn|{
            let tx=conn.transaction()?;let profile=owned(&tx,request)?;
            // Every character's bounty row is created with the character, in its
            // creation transaction (character_services::initialize_character), and
            // nothing deletes one; a pilot without a positive bounty is not ranked
            // anyway. So the ranking reads the index only and never scans every
            // character (15,008 rows, 1.3 ms warm and 22.85 ms cold in run 7).
            let rows={let mut q=tx.prepare_cached("SELECT b.character_id,c.name,b.minor_units FROM character_bounties b JOIN characters c ON c.id=b.character_id WHERE b.minor_units>0 ORDER BY b.minor_units DESC,b.character_id LIMIT ?1")?;
                let mut r=q.query([max])?;let mut rows=Vec::new();while let Some(row)=r.next()? {
                    let (character,name,amount):(i64,String,i64)=(row.get(0)?,row.get(1)?,row.get(2)?);
                    if character<=0 || character>i32::MAX as i64 || name.is_empty() || name.encode_utf16().count()>128 || amount<=0 {return Err(Error::Integrity("invalid top bounty authority".into()));}
                    rows.push(TopBounty{character_id:character as u64,owner_name:name,minor_units:amount});
                }rows};tx.commit()?;Ok(TopBountiesSnapshot{profile,rows})
        })
    }
    pub fn holoscreen_reports_snapshot(
        &self,
        request: ReportReadRequest,
        lookback_filetime: u64,
        max_rows: usize,
    ) -> Result<HoloscreenReportsSnapshot> {
        let max = row_bound(max_rows)?;
        if lookback_filetime == 0 || lookback_filetime > 365 * crucysian_domain::clock::FILETIME_DAY {
            return Err(Error::Invalid("holoscreen report lookback"));
        }
        let since = id(request.now_filetime)?.saturating_sub(lookback_filetime as i64);
        self.read(move|conn|{
            let tx=conn.transaction()?;let profile=owned(&tx,request)?;
            let sovereignty_changes={let mut q=tx.prepare_cached("SELECT system_id,old_owner_id,new_owner_id,effective_filetime FROM world_sovereignty_events WHERE effective_filetime>=?1 AND effective_filetime<=?2 AND old_owner_id IS NOT NULL AND new_owner_id IS NOT NULL ORDER BY effective_filetime DESC,operation_id LIMIT ?3")?;
                let mut r=q.query(params![since,id(request.now_filetime)?,max])?;let mut rows=Vec::new();while let Some(row)=r.next()? {let time:i64=row.get(3)?;if time<=0{return Err(Error::Integrity("invalid sovereignty event time".into()));}rows.push(SovereigntyReportEntry{system_id:row.get(0)?,old_owner_id:row.get(1)?,new_owner_id:row.get(2)?,occurred_filetime:time as u64});}rows};
            let incursions={let mut q=tx.prepare_cached("SELECT incursion_id,staging_system_id,influence FROM world_incursions WHERE ended_filetime IS NULL AND started_filetime<=?1 ORDER BY started_filetime DESC,incursion_id LIMIT ?2")?;
                let mut r=q.query(params![id(request.now_filetime)?,max])?;let mut rows=Vec::new();while let Some(row)=r.next()? {let (incursion,system,influence):(i64,u32,f64)=(row.get(0)?,row.get(1)?,row.get(2)?);if incursion<=0 || !influence.is_finite() || !(0.0..=1.0).contains(&influence) {return Err(Error::Integrity("invalid incursion report state".into()));}rows.push(IncursionReportEntry{incursion_id:incursion as u64,staging_system_id:system,influence});}rows};
            let epic_arc_completions={let mut q=tx.prepare_cached("SELECT character_id,epic_arc_id,completed_filetime FROM character_epic_arc_runs WHERE completed_filetime>=?1 AND completed_filetime<=?2 ORDER BY completed_filetime DESC,run_id LIMIT ?3")?;
                let mut r=q.query(params![since,id(request.now_filetime)?,max])?;let mut rows=Vec::new();while let Some(row)=r.next()? {let (character,arc,time):(i64,u32,i64)=(row.get(0)?,row.get(1)?,row.get(2)?);if character<=0 || time<=0 {return Err(Error::Integrity("invalid epic arc completion".into()));}rows.push(EpicArcCompletion{character_id:character as u64,epic_arc_id:arc,completed_filetime:time as u64});}rows};
            tx.commit()?;Ok(HoloscreenReportsSnapshot{profile,sovereignty_changes,incursions,epic_arc_completions})
        })
    }
}
