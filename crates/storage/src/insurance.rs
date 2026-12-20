//! Personal insurance contracts and a provenance-bound quote publication.
//! Initialization is explicit; migration does not invent historical absence.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters, id, universe, wallet_ledger,
};
use crucysian_domain::insurance::{InsuranceQuotePublication, InsuranceRejection};
use crate::player_corporations::{LedgerEntry, character_party, ledger_move, treasury_party};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::Arc;

const INSURER: i64 = 1_000_113;
/// The client's `refInsurance`: a positive argument names the hull type it covered
/// (00920).
const REF_INSURANCE: i64 = 19;
/// The share of a hull's value paid without a contract (CCP's insurance rules since
/// Tyrannis, 2010).
const UNINSURED_TENTHS: u8 = 4;
const DURATION: u64 = 12 * 7 * 24 * 60 * 60 * 10_000_000;
const MAX_CONTRACTS: usize = 4096;

#[derive(Clone, Copy, Debug)]
pub struct InsuranceRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub station_id: u64,
    pub now_filetime: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsuranceContract {
    pub contract_id: u64,
    pub ship_id: u64,
    pub type_id: u32,
    pub owner_id: u64,
    pub start_filetime: u64,
    pub end_filetime: u64,
    pub fraction_tenths: u8,
}
impl InsuranceContract {
    fn expired(&self, now: u64) -> bool { self.end_filetime <= now }
}

pub struct InsuranceReadSnapshot {
    pub profile: CharacterStateSnapshot,
    pub contract: Option<InsuranceContract>,
}
pub struct InsuranceListSnapshot {
    pub profile: CharacterStateSnapshot,
    pub contracts: Vec<InsuranceContract>,
}
pub struct InsurancePurchase {
    pub contract: InsuranceContract,
    pub profile: CharacterStateSnapshot,
    pub balance_minor: i64,
    pub premium_minor: i64,
}
pub struct InsurancePurchaseCommit<P> {
    pub purchase: InsurancePurchase,
    pub reservation: P,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE insurance_origin(singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        universe_epoch INTEGER NOT NULL CHECK(universe_epoch>0),
        catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0),
        catalog_manifest BLOB NOT NULL CHECK(length(catalog_manifest)=32),
        quote_source BLOB NOT NULL CHECK(length(quote_source)=32),
        quote_identity BLOB NOT NULL CHECK(length(quote_identity)=32),
        quote_captured INTEGER NOT NULL CHECK(quote_captured>0),
        initialized_filetime INTEGER NOT NULL CHECK(initialized_filetime>0));
      CREATE TRIGGER insurance_origin_immutable_update BEFORE UPDATE ON insurance_origin BEGIN SELECT RAISE(ABORT,'insurance origin sealed'); END;
      CREATE TRIGGER insurance_origin_immutable_delete BEFORE DELETE ON insurance_origin BEGIN SELECT RAISE(ABORT,'insurance origin sealed'); END;
      CREATE TABLE insurance_contracts(contract_id INTEGER PRIMARY KEY AUTOINCREMENT,
        ship_id INTEGER NOT NULL REFERENCES items(id), type_id INTEGER NOT NULL CHECK(type_id>0),
        owner_id INTEGER NOT NULL REFERENCES characters(id),
        start_filetime INTEGER NOT NULL CHECK(start_filetime>0),
        end_filetime INTEGER NOT NULL CHECK(end_filetime>start_filetime),
        fraction_tenths INTEGER NOT NULL CHECK(fraction_tenths BETWEEN 5 AND 10),
        premium_minor INTEGER NOT NULL CHECK(premium_minor>0),
        quote_source BLOB NOT NULL CHECK(length(quote_source)=32),
        status INTEGER NOT NULL CHECK(status IN(0,1,2,3)));
      CREATE UNIQUE INDEX insurance_active_ship ON insurance_contracts(ship_id) WHERE status=0;
      CREATE INDEX insurance_active_owner ON insurance_contracts(owner_id,end_filetime,contract_id) WHERE status=0;
      CREATE TABLE insurance_contract_events(event_id INTEGER PRIMARY KEY AUTOINCREMENT,
        contract_id INTEGER NOT NULL REFERENCES insurance_contracts(contract_id),
        ship_id INTEGER NOT NULL, character_id INTEGER NOT NULL REFERENCES characters(id),
        event_kind INTEGER NOT NULL CHECK(event_kind BETWEEN 1 AND 5),
        occurred_filetime INTEGER NOT NULL CHECK(occurred_filetime>0));
      CREATE INDEX insurance_event_owner_time ON insurance_contract_events(character_id,occurred_filetime);
      CREATE TRIGGER insurance_contract_no_delete BEFORE DELETE ON insurance_contracts BEGIN SELECT RAISE(ABORT,'insurance contract history retained'); END;
      CREATE TRIGGER insurance_contract_identity BEFORE UPDATE ON insurance_contracts WHEN NEW.contract_id<>OLD.contract_id OR NEW.ship_id<>OLD.ship_id OR NEW.type_id<>OLD.type_id OR NEW.owner_id<>OLD.owner_id OR NEW.start_filetime<>OLD.start_filetime OR NEW.end_filetime<>OLD.end_filetime OR NEW.fraction_tenths<>OLD.fraction_tenths OR NEW.premium_minor<>OLD.premium_minor OR NEW.quote_source<>OLD.quote_source OR OLD.status<>0 OR NEW.status=0 BEGIN SELECT RAISE(ABORT,'insurance contract history immutable'); END;
      CREATE TRIGGER insurance_event_identity BEFORE INSERT ON insurance_contract_events WHEN NOT EXISTS(SELECT 1 FROM insurance_contracts c WHERE c.contract_id=NEW.contract_id AND c.ship_id=NEW.ship_id AND c.owner_id=NEW.character_id) BEGIN SELECT RAISE(ABORT,'insurance event identity mismatch'); END;
      CREATE TRIGGER insurance_event_no_update BEFORE UPDATE ON insurance_contract_events BEGIN SELECT RAISE(ABORT,'insurance event immutable'); END;
      CREATE TRIGGER insurance_event_no_delete BEFORE DELETE ON insurance_contract_events BEGIN SELECT RAISE(ABORT,'insurance event immutable'); END;
      -- Until item lifecycle operations can record a matching invalidation in
      -- their own transaction, do not silently keep a stale active contract.
      CREATE TRIGGER insurance_ship_identity_guard BEFORE UPDATE OF owner_id,type_id,quantity ON items WHEN (NEW.owner_id<>OLD.owner_id OR NEW.type_id<>OLD.type_id OR NEW.quantity<>OLD.quantity) AND EXISTS(SELECT 1 FROM insurance_contracts WHERE ship_id=OLD.id AND status=0) BEGIN SELECT RAISE(ABORT,'insured item transition requires insurance lifecycle'); END;
      CREATE TRIGGER insurance_ship_terminal_guard BEFORE UPDATE OF location_id ON items WHEN NEW.location_id=10 AND NEW.location_id<>OLD.location_id AND EXISTS(SELECT 1 FROM insurance_contracts WHERE ship_id=OLD.id AND status=0) BEGIN SELECT RAISE(ABORT,'insured item destruction requires insurance lifecycle'); END;
      CREATE TRIGGER insurance_ship_repackage_update BEFORE UPDATE OF encoded_singleton ON item_metadata WHEN NEW.encoded_singleton=0 AND EXISTS(SELECT 1 FROM insurance_contracts WHERE ship_id=OLD.item_id AND status=0) BEGIN SELECT RAISE(ABORT,'insured item repackage requires insurance lifecycle'); END;
      CREATE TRIGGER insurance_ship_repackage_insert BEFORE INSERT ON item_metadata WHEN NEW.encoded_singleton=0 AND EXISTS(SELECT 1 FROM insurance_contracts WHERE ship_id=NEW.item_id AND status=0) BEGIN SELECT RAISE(ABORT,'insured item repackage requires insurance lifecycle'); END;
      CREATE TRIGGER insurance_ship_trash_guard BEFORE INSERT ON inventory_item_tombstones WHEN EXISTS(SELECT 1 FROM insurance_contracts WHERE ship_id=NEW.item_id AND status=0) BEGIN SELECT RAISE(ABORT,'insured item destruction requires insurance lifecycle'); END;
    "#)?;
    Ok(())
}

fn publication_matches(
    tx: &Transaction<'_>,
    publication: &InsuranceQuotePublication,
) -> Result<()> {
    let manifest = publication
        .target_manifest_sha256()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let row: Option<(i64, String)> = tx
        .prepare_cached("SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if row != Some((id(publication.target_generation())?, manifest)) {
        return Err(Error::Conflict("insurance catalog publication changed"));
    }
    Ok(())
}

fn require_quote_publication(
    tx: &Transaction<'_>,
    publication: &InsuranceQuotePublication,
) -> Result<()> {
    publication_matches(tx, publication)?;
    let origin: Option<(Vec<u8>, Vec<u8>, i64)> = tx.prepare_cached("SELECT quote_source,quote_identity,quote_captured FROM insurance_origin WHERE singleton=1")?.query_row([],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()?;
    if origin
        != Some((
            publication.source_sha256().to_vec(),
            publication.identity().to_vec(),
            id(publication.captured_filetime())?,
        ))
    {
        return Err(Error::Conflict("insurance quote publication changed"));
    }
    Ok(())
}

fn require_origin(tx: &Transaction<'_>) -> Result<(u64, u64, [u8; 32])> {
    let epoch = universe::new_universe_epoch(tx).map_err(|error| match error {
        Error::NotFound => Error::from(InsuranceRejection::UnknownOrigin),
        other => other,
    })?;
    let row: Option<(i64,i64,Vec<u8>)> = tx.prepare_cached("SELECT universe_epoch,catalog_generation,catalog_manifest FROM insurance_origin WHERE singleton=1")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    let (origin, generation, manifest) = row.ok_or(InsuranceRejection::UnknownOrigin)?;
    let manifest: [u8; 32] = manifest
        .try_into()
        .map_err(|_| Error::Integrity("invalid insurance catalog identity".into()))?;
    if origin != id(epoch)? || generation <= 0 || manifest == [0; 32] {
        return Err(Error::Integrity("invalid insurance origin".into()));
    }
    Ok((epoch, generation as u64, manifest))
}

fn context(tx: &Transaction<'_>, request: InsuranceRequest) -> Result<CharacterStateSnapshot> {
    let (epoch, generation, manifest) = require_origin(tx)?;
    let profile = characters::snapshot_in_transaction(
        tx,
        id(request.account_id)?,
        id(request.character_id)?,
    )?;
    if profile.context_revision != request.expected_context_revision
        || profile.station_id != Some(request.station_id)
        || profile.delete_prepare_time.is_some_and(|v| v > 0)
    {
        return Err(Error::Conflict("insurance selected context changed"));
    }
    if profile.catalog_generation != generation || profile.catalog_manifest_sha256 != manifest {
        return Err(Error::Conflict("insurance character publication changed"));
    }
    let expected_manifest = manifest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let active: Option<(i64,String)> = tx.prepare_cached("SELECT p.generation,p.manifest_sha256 FROM static_publication p JOIN static_generation g ON g.singleton=1 AND g.generation=p.generation WHERE p.singleton=1")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if active != Some((id(generation)?, expected_manifest)) {
        return Err(Error::Conflict("insurance static publication changed"));
    }
    if request.now_filetime < epoch || request.now_filetime > i64::MAX as u64 {
        return Err(Error::Invalid("invalid insurance time"));
    }
    let latest: Option<i64> = tx.prepare_cached("SELECT MAX(occurred_filetime) FROM insurance_contract_events WHERE character_id=?1")?.query_row([id(request.character_id)?],
        |r| r.get(0),
    )?;
    if latest.is_some_and(|time| time > request.now_filetime as i64) {
        return Err(Error::Conflict(
            "insurance request precedes committed event",
        ));
    }
    Ok(profile)
}

fn ship(
    tx: &Transaction<'_>,
    request: InsuranceRequest,
    ship_id: u64,
    require_hangar: bool,
) -> Result<(u32, bool)> {
    let row:Option<(i64,i64,i64,i64,Option<i64>,Option<i64>,i64)> = tx.prepare_cached("SELECT i.type_id,i.owner_id,i.location_id,i.quantity,m.flag_id,m.encoded_singleton,g.categoryID FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id JOIN static_cache_600004 t ON t.typeID=i.type_id JOIN static_cache_600002 g ON g.groupID=t.groupID WHERE i.id=?1 AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones x WHERE x.item_id=i.id)")?.query_row([id(ship_id)?],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?))).optional()?;
    let Some((ty, owner, location, quantity, flag, singleton, category)) = row else {
        return Err(InsuranceRejection::InvalidShip.into());
    };
    let Some(singleton) = singleton else {
        return Err(InsuranceRejection::InvalidShip.into());
    };
    let assembled = singleton > 0;
    if owner != id(request.character_id)?
        || category != 6
        || quantity <= 0
        || quantity > i64::from(i32::MAX)
        || singleton < 0
        || singleton > i64::from(i32::MAX)
        || (assembled && quantity != 1)
        || ty <= 0
        || ty > i32::MAX as i64
        || (require_hangar
            && (!assembled || location != id(request.station_id)? || flag != Some(4)))
    {
        return Err(InsuranceRejection::InvalidShip.into());
    }
    Ok((ty as u32, assembled))
}

fn read_active(tx: &Transaction<'_>, ship_id: u64) -> Result<Option<InsuranceContract>> {
    let row:Option<(i64,i64,i64,i64,i64,i64,i64)>=tx.prepare_cached("SELECT contract_id,ship_id,type_id,owner_id,start_filetime,end_filetime,fraction_tenths FROM insurance_contracts WHERE ship_id=?1 AND status=0")?.query_row([id(ship_id)?],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?))).optional()?;
    row.map(|(contract, ship, ty, owner, start, end, fraction)| {
        if contract <= 0
            || ship <= 0
            || ty <= 0
            || ty > i32::MAX as i64
            || owner <= 0
            || start <= 0
            || end <= start
            || !(5..=10).contains(&fraction)
        {
            return Err(Error::Integrity("invalid insurance contract".into()));
        }
        Ok(InsuranceContract {
            contract_id: contract as u64,
            ship_id: ship as u64,
            type_id: ty as u32,
            owner_id: owner as u64,
            start_filetime: start as u64,
            end_filetime: end as u64,
            fraction_tenths: fraction as u8,
        })
    })
    .transpose()
}

fn close_contract(
    tx: &Transaction<'_>,
    contract: &InsuranceContract,
    status: i64,
    event_kind: i64,
    at: u64,
) -> Result<()> {
    if at < contract.start_filetime {
        return Err(Error::Conflict("insurance transition precedes contract"));
    }
    let n = tx.prepare_cached("UPDATE insurance_contracts SET status=?2 WHERE contract_id=?1 AND status=0")?.execute(params![id(contract.contract_id)?, status],
    )?;
    if n != 1 {
        return Err(Error::Conflict("insurance contract changed"));
    }
    tx.prepare_cached("INSERT INTO insurance_contract_events(contract_id,ship_id,character_id,event_kind,occurred_filetime) VALUES(?1,?2,?3,?4,?5)")?.execute(params![id(contract.contract_id)?,id(contract.ship_id)?,id(contract.owner_id)?,event_kind,id(at)?])?;
    tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([id(contract.owner_id)?],
    )?;
    Ok(())
}

/// Settle a due expiry in the caller's transaction before testing coverage.
pub(crate) fn expire_ship(tx: &Transaction<'_>, ship_id: u64, now: u64) -> Result<Option<InsuranceContract>> {
    let contract = read_active(tx, ship_id)?;
    if let Some(c) = &contract
        && c.expired(now)
    {
        close_contract(tx, c, 3, 4, c.end_filetime)?;
        return Ok(None);
    }
    Ok(contract)
}

/// The payout for a lost hull worth `value` ISK cents (None: not covered), in the
/// loss's own transaction: the contract's share of it, or `UNINSURED_TENTHS` without
/// one, from Pend Insurance. The contract ends with the hull. Returns the pilot's new
/// balance when something was paid.
pub(crate) fn settle_loss(
    tx: &Transaction<'_>,
    pilot: &CharacterStateSnapshot,
    value: Option<i64>,
    now: u64,
) -> Result<Option<i64>> {
    let mut tenths = UNINSURED_TENTHS;
    if let Some(contract) = read_active(tx, pilot.ship_item_id)? {
        if contract.expired(now) {
            close_contract(tx, &contract, 3, 4, contract.end_filetime)?;
        } else {
            if contract.owner_id == pilot.character_id {
                tenths = contract.fraction_tenths;
            }
            close_contract(tx, &contract, 1, 5, now.max(contract.start_filetime))?;
        }
    }
    let payout = value.unwrap_or(0).checked_mul(i64::from(tenths)).ok_or(Error::Invalid("insurance payout overflow"))? / 10;
    if payout <= 0 {
        return Ok(None);
    }
    let insurer = treasury_party(tx, crucysian_domain::ids::INSURANCE_TREASURY, INSURER)?;
    let character = id(pilot.character_id)?;
    let (_, balance) = ledger_move(tx, insurer, character_party(tx, character)?, LedgerEntry {
        ref_type: REF_INSURANCE,
        amount_minor: payout,
        reference: Some(id(pilot.ship_type_id)?),
        reason: None,
        actor: character,
        now: id(now)?,
    })?;
    Ok(Some(balance))
}

/// Invalidate a personal contract in the same transaction as an item custody
/// or destruction transition. The caller must already have verified the exact
/// item and its current owner. No refund or destruction payout is implied.
pub(crate) fn invalidate_for_item_lifecycle(
    tx: &Transaction<'_>,
    ship_id: u64,
    owner_id: u64,
    at: u64,
) -> Result<()> {
    let Some(contract) = read_active(tx, ship_id)? else {
        return Ok(());
    };
    if contract.owner_id != owner_id {
        return Err(Error::Integrity(
            "insured item owner changed without invalidation".into(),
        ));
    }
    if at == 0 || at > i64::MAX as u64 || at < contract.start_filetime {
        return Err(Error::Conflict(
            "item transition precedes insurance contract",
        ));
    }
    if contract.end_filetime <= at {
        close_contract(tx, &contract, 3, 4, contract.end_filetime)
    } else {
        close_contract(tx, &contract, 1, 5, at)
    }
}

impl Storage {
    /// Explicit initialization only for the reviewed pristine local universe.
    /// The caller prepares and verifies the quote file before entering storage.
    pub fn initialize_new_world_insurance(
        &self,
        publication: Arc<InsuranceQuotePublication>,
        initialized_filetime: u64,
    ) -> Result<bool> {
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let epoch=universe::new_universe_epoch(&tx)?;
            if initialized_filetime<epoch || initialized_filetime>i64::MAX as u64 {return Err(Error::Invalid("invalid insurance initialization time"));}
            publication_matches(&tx,&publication)?;
            let old:Option<(i64,i64,Vec<u8>,Vec<u8>,Vec<u8>,i64)>=tx.prepare_cached("SELECT universe_epoch,catalog_generation,catalog_manifest,quote_source,quote_identity,quote_captured FROM insurance_origin WHERE singleton=1")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?;
            if let Some((old_epoch,generation,manifest,source,identity,captured))=old {
                if old_epoch!=id(epoch)? || generation!=id(publication.target_generation())? || manifest!=*publication.target_manifest_sha256() || source!=*publication.source_sha256() || identity!=*publication.identity() || captured!=id(publication.captured_filetime())? {return Err(Error::Conflict("insurance origin differs from configured publication"));}
                tx.commit()?; return Ok(false);
            }
            let insurer:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM static_cache_2800006 WHERE corporationID=?1 AND corporationName='Pend Insurance')")?.query_row([INSURER],|r|r.get(0))?;
            let occupied:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM wallets WHERE id=?1 UNION ALL SELECT 1 FROM world_ids WHERE id=?1 UNION ALL SELECT 1 FROM insurance_contracts UNION ALL SELECT 1 FROM insurance_contract_events)")?.query_row([INSURER],|r|r.get(0))?;
            if !insurer || occupied {return Err(Error::Integrity("insurance origin or insurer identity is not pristine".into()));}
            tx.prepare_cached("INSERT INTO wallets(id,balance,allow_negative) VALUES(?1,0,0)")?.execute([INSURER])?;
            wallet_ledger::initialize_insurance_sink(&tx)?;
            tx.prepare_cached("INSERT INTO insurance_origin VALUES(1,?1,?2,?3,?4,?5,?6,?7)")?.execute(params![id(epoch)?,id(publication.target_generation())?,publication.target_manifest_sha256().as_slice(),publication.source_sha256().as_slice(),publication.identity().as_slice(),id(publication.captured_filetime())?,id(initialized_filetime)?])?;
            tx.commit()?; Ok(true)
        })
    }

    pub fn insurance_contract_for_ship(
        &self,
        request: InsuranceRequest,
        ship_id: u64,
    ) -> Result<InsuranceReadSnapshot> {
        self.read_settled(move |tx, mode| {
            let mut profile = context(tx, request)?;
            let (ty, assembled) = ship(tx, request, ship_id, false)?;
            let mut contract = read_active(tx, ship_id)?;
            if !assembled && contract.is_some() {
                return Err(Error::Integrity(
                    "packaged ship has active insurance".into(),
                ));
            }
            if contract
                .as_ref()
                .is_some_and(|c| c.owner_id != request.character_id || c.type_id != ty)
            {
                return Err(Error::Integrity("insurance contract item changed".into()));
            }
            if contract.as_ref().is_some_and(|c| c.expired(request.now_filetime)) {
                if mode == crate::skills::Settlement::Read { return Ok(None); }
                contract = expire_ship(tx, ship_id, request.now_filetime)?;
                profile = context(tx, request)?;
            }
            Ok(Some(InsuranceReadSnapshot { profile, contract }))
        })
    }

    pub fn insurance_contracts(
        &self,
        request: InsuranceRequest,
        publication: Arc<InsuranceQuotePublication>,
    ) -> Result<InsuranceListSnapshot> {
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            context(&tx,request)?;
            require_quote_publication(&tx, &publication)?;
            let ships={let mut statement=tx.prepare_cached("SELECT ship_id FROM insurance_contracts WHERE owner_id=?1 AND status=0 ORDER BY contract_id LIMIT ?2")?;
                let collected=statement.query_map(params![id(request.character_id)?,(MAX_CONTRACTS+1) as i64],|r|r.get::<_,i64>(0))?.collect::<std::result::Result<Vec<_>,_>>()?; collected};
            if ships.len()>MAX_CONTRACTS {return Err(Error::Conflict("insurance contract limit"));}
            let mut contracts=Vec::new();
            for ship_id in ships {if ship_id<=0 {return Err(Error::Integrity("invalid insured ship".into()));} let id=ship_id as u64;
                let (ty,assembled)=ship(&tx,request,id,false)?;
                if !assembled {return Err(Error::Integrity("packaged ship has active insurance".into()));}
                if let Some(c)=expire_ship(&tx,id,request.now_filetime)? {if c.type_id!=ty || c.owner_id!=request.character_id {return Err(Error::Integrity("insurance contract item changed".into()));} contracts.push(c);}}
            let profile=context(&tx,request)?; tx.commit()?; Ok(InsuranceListSnapshot{profile,contracts})
        })
    }

    /// The reservation is prepared under the same SQL transaction and must be
    /// committed by the caller only after this method has committed.
    pub fn purchase_personal_insurance<P, F>(
        &self,
        request: InsuranceRequest,
        ship_id: u64,
        quoted_isk: f64,
        replace: bool,
        publication: Arc<InsuranceQuotePublication>,
        prepare: F,
    ) -> Result<InsurancePurchaseCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&InsurancePurchase) -> Result<P> + Send + 'static,
    {
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=context(&tx,request)?;
            require_quote_publication(&tx,&publication)?;
            let service:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM static_npcStations s JOIN static_cache_2209999 o ON o.operationID=s.operationID WHERE s.stationID=?1 AND (o.serviceMask & 1048576)<>0)")?.query_row([id(request.station_id)?],|r|r.get(0))?;
            if !service {return Err(InsuranceRejection::InvalidShip.into());}
            let (ty,_)=ship(&tx,request,ship_id,true)?;
            let (fraction,premium)=publication.package(ty,quoted_isk)?;
            if let Some(old)=expire_ship(&tx,ship_id,request.now_filetime)? {
                if !replace {return Err(InsuranceRejection::ExistingContract.into());}
                close_contract(&tx,&old,2,3,request.now_filetime)?;
            }
            let end=request.now_filetime.checked_add(DURATION).filter(|n|*n<=i64::MAX as u64).ok_or(Error::Invalid("insurance expiry overflow"))?;
            tx.prepare_cached("INSERT INTO insurance_contracts(ship_id,type_id,owner_id,start_filetime,end_filetime,fraction_tenths,premium_minor,quote_source,status) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,0)")?.execute(params![id(ship_id)?,ty,id(request.character_id)?,id(request.now_filetime)?,id(end)?,fraction,premium,publication.source_sha256().as_slice()])?;
            let contract_id=tx.last_insert_rowid();
            tx.prepare_cached("INSERT INTO insurance_contract_events(contract_id,ship_id,character_id,event_kind,occurred_filetime) VALUES(?1,?2,?3,1,?4)")?.execute(params![contract_id,id(ship_id)?,id(request.character_id)?,id(request.now_filetime)?])?;
            let event_id=tx.last_insert_rowid();
            let mut nonce=[0_u8;16];getrandom::fill(&mut nonce).map_err(|_|Error::Invalid("insurance randomness unavailable"))?;
            let operation=format!("insurance:{}",nonce.iter().map(|b|format!("{b:02x}")).collect::<String>());
            let balance=wallet_ledger::post_insurance_premium(&tx,&profile,&operation,INSURER,INSURER,premium,id(request.now_filetime)?,event_id)?;
            tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([id(request.character_id)?])?;
            let contract=read_active(&tx,ship_id)?.ok_or(Error::Integrity("issued insurance contract missing".into()))?;
            let profile=context(&tx,request)?;
            let purchase=InsurancePurchase{contract,profile,balance_minor:balance,premium_minor:premium};
            let reservation=prepare(&purchase)?;
            tx.commit()?; Ok(InsurancePurchaseCommit{purchase,reservation})
        })
    }

    pub fn cancel_personal_insurance<P, F>(
        &self,
        request: InsuranceRequest,
        ship_id: u64,
        prepare: F,
    ) -> Result<(InsuranceReadSnapshot, P)>
    where
        P: Send + 'static,
        F: FnOnce(&InsuranceReadSnapshot) -> Result<P> + Send + 'static,
    {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            context(&tx, request)?;
            ship(&tx, request, ship_id, true)?;
            let Some(contract) = expire_ship(&tx, ship_id, request.now_filetime)? else {
                // Expiry may have been staged above. Do not commit it without a
                // selected-session reservation; a guarded read can settle it.
                return Err(InsuranceRejection::NoActiveContract.into());
            };
            if contract.owner_id != request.character_id {
                return Err(InsuranceRejection::InvalidShip.into());
            }
            // No refund is the explicit local lifecycle policy, informed by the
            // sibling's modern implementation; target server behavior is unknown.
            close_contract(&tx, &contract, 1, 2, request.now_filetime)?;
            let profile = context(&tx, request)?;
            let snapshot = InsuranceReadSnapshot {
                profile,
                contract: None,
            };
            let reservation = prepare(&snapshot)?;
            tx.commit()?;
            Ok((snapshot, reservation))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        development_commands::{CommandKind, DevelopmentCommand, ItemGrant},
        inventory::InventoryPlace,
        inventory_trash::{PreparedTrash, TrashCommand, TrashError},
        wallet_reads::{WalletJournalQuery, WalletReadRequest},
    };
    use crucysian_domain::{insurance::InsurancePrice, roles::development_game_master};
    use std::collections::BTreeMap;

    #[test]
    fn personal_premium_is_atomic_owned_and_dated() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("insurance.sqlite");
        let db = crate::characters::tests::fixture(&path)?;
        db.call(|conn| {
            let tx=conn.transaction()?;
            crate::character_services::initialize_account(&tx,1)?;
            tx.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(10,1),(3300,2),(3301,2); INSERT INTO static_cache_600002 VALUES(1,6),(2,16); CREATE TABLE static_cache_2800006(corporationID INTEGER,corporationName TEXT); INSERT INTO static_cache_2800006 VALUES(1000113,'Pend Insurance'); CREATE TABLE static_npcStations(stationID INTEGER,operationID INTEGER); INSERT INTO static_npcStations VALUES(6,1); CREATE TABLE static_cache_2209999(operationID INTEGER,serviceMask INTEGER); INSERT INTO static_cache_2209999 VALUES(1,1048576);")?;
            tx.commit()?;Ok(())
        })?;
        let created = db.create_character_transaction(crate::characters::tests::command(
            1,
            "Insured Pilot",
            1,
        ))?;
        let request = InsuranceRequest {
            account_id: 1,
            character_id: created.character_id,
            expected_context_revision: 1,
            station_id: 6,
            now_filetime: 100,
        };
        assert!(matches!(
            db.insurance_contract_for_ship(request, created.ship_item_id),
            Err(Error::InsuranceRejected(InsuranceRejection::UnknownOrigin))
        ));
                db.initialize_new_universe(2)?;
        let prices = BTreeMap::from([
            (10, InsurancePrice::Positive(10_000)),
            (11, InsurancePrice::ExplicitZero),
        ]);
        let publication =
            Arc::new(InsuranceQuotePublication::new(1, [0xab; 32], [0xcd; 32], 3, prices).unwrap());
        assert!(matches!(
            publication.price(11),
            Some(InsurancePrice::ExplicitZero)
        ));
        assert!(publication.price(12).is_none());
        assert!(db.initialize_new_world_insurance(Arc::clone(&publication), 3)?);
        assert!(!db.initialize_new_world_insurance(Arc::clone(&publication), 3)?);
        let changed = Arc::new(
            InsuranceQuotePublication::new(
                1,
                [0xab; 32],
                [0xcd; 32],
                3,
                BTreeMap::from([(10, InsurancePrice::Positive(20_000))]),
            )
            .unwrap(),
        );
        assert!(matches!(
            db.initialize_new_world_insurance(Arc::clone(&changed), 3),
            Err(Error::Conflict(_))
        ));
        assert!(matches!(
            db.insurance_contracts(request, changed),
            Err(Error::Conflict(_))
        ));
        let grant = DevelopmentCommand {
            server_nonce: [3; 16],
            account_id: 1,
            character_id: created.character_id,
            expected_context_revision: 1,
            actor_roles: development_game_master(),
            catalog_generation: 1,
            catalog_manifest_sha256: [0xab; 32],
            effective_filetime: 4,
            kind: CommandKind::GrantIsk {
                minor_units: 12_345,
            },
        };
        db.execute_development_command(grant, |_| Ok(()))
            .map_err(|_| Error::Invalid("fixture grant failed"))?;
        assert!(
            db.insurance_contract_for_ship(request, created.ship_item_id)?
                .contract
                .is_none()
        );
        assert!(
            db.purchase_personal_insurance::<(), _>(
                request,
                created.ship_item_id,
                5.0,
                false,
                Arc::clone(&publication),
                |_| Err(Error::Conflict("reservation refused"))
            )
            .is_err()
        );
        assert_eq!(db.wallet_balance(created.character_id)?, 512_345);
        assert!(
            db.insurance_contract_for_ship(request, created.ship_item_id)?
                .contract
                .is_none()
        );
        let bought = db.purchase_personal_insurance(
            request,
            created.ship_item_id,
            5.0,
            false,
            Arc::clone(&publication),
            |_| Ok(()),
        )?;
        assert_eq!(bought.purchase.premium_minor, 500);
        assert_eq!(bought.purchase.balance_minor, 511_845);
        assert_eq!(bought.purchase.contract.fraction_tenths, 5);
        assert!(matches!(
            db.purchase_personal_insurance(
                request,
                created.ship_item_id,
                5.0,
                false,
                Arc::clone(&publication),
                |_| Ok(())
            ),
            Err(Error::InsuranceRejected(
                InsuranceRejection::ExistingContract
            ))
        ));
        let foreign = InsuranceRequest {
            account_id: 2,
            ..request
        };
        assert!(
            db.insurance_contract_for_ship(foreign, created.ship_item_id)
                .is_err()
        );
        let journal = db.wallet_read_snapshot(
            WalletReadRequest {
                account_id: 1,
                character_id: created.character_id,
                expected_context_revision: 1,
            },
            Some(WalletJournalQuery {
                account_key: 1000,
                before_filetime: None,
                entry_type_id: Some(19),
                transaction_id: None,
                reverse: true,
            }),
        )?;
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries[0].delta_minor_units, -500);
        assert_eq!(
            journal.entries[0].reference_id,
            Some(-(created.ship_item_id as i64))
        );
        assert_eq!(journal.entries[0].transaction_filetime, 100);
        assert!(
            db.purchase_personal_insurance::<(), _>(
                request,
                created.ship_item_id,
                10.0,
                true,
                Arc::clone(&publication),
                |_| Err(Error::Conflict("reservation refused"))
            )
            .is_err()
        );
        assert_eq!(
            db.insurance_contract_for_ship(request, created.ship_item_id)?
                .contract
                .unwrap()
                .contract_id,
            bought.purchase.contract.contract_id
        );
        assert_eq!(db.wallet_balance(created.character_id)?, 511_845);
        let replacement = db.purchase_personal_insurance(
            request,
            created.ship_item_id,
            10.0,
            true,
            Arc::clone(&publication),
            |_| Ok(()),
        )?;
        assert_ne!(
            replacement.purchase.contract.contract_id,
            bought.purchase.contract.contract_id
        );
        assert_eq!(replacement.purchase.contract.fraction_tenths, 6);
        assert_eq!(replacement.purchase.balance_minor, 510_845);
        assert!(
            db.cancel_personal_insurance::<(), _>(request, created.ship_item_id, |_| Err(
                Error::Conflict("reservation refused")
            ))
            .is_err()
        );
        assert!(
            db.insurance_contract_for_ship(request, created.ship_item_id)?
                .contract
                .is_some()
        );
        let cancelled = db
            .cancel_personal_insurance(request, created.ship_item_id, |_| Ok(()))?
            .0;
        assert!(cancelled.contract.is_none());
        assert_eq!(db.wallet_balance(created.character_id)?, 510_845);
        let next = db.purchase_personal_insurance(
            request,
            created.ship_item_id,
            5.0,
            false,
            Arc::clone(&publication),
            |_| Ok(()),
        )?;
        let at_expiry = InsuranceRequest {
            now_filetime: next.purchase.contract.end_filetime,
            ..request
        };
        let contract_id = next.purchase.contract.contract_id as i64;
        let character_id = created.character_id as i64;
        let before_revision: i64 = db.call(move |conn| {
            Ok(conn.prepare_cached("SELECT data_revision FROM character_runtime WHERE character_id=?1")?.query_row([character_id],
                |r| r.get(0),
            )?)
        })?;
        assert!(matches!(
            db.cancel_personal_insurance::<(), _>(at_expiry, created.ship_item_id, |_| panic!(
                "no reservation for rejected cancellation"
            )),
            Err(Error::InsuranceRejected(
                InsuranceRejection::NoActiveContract
            ))
        ));
        let (status, expiry_events, after_revision): (i64, i64, i64) = db.call(move |conn| Ok(conn.prepare_cached("SELECT status,(SELECT count(*) FROM insurance_contract_events WHERE contract_id=?1 AND event_kind=4),(SELECT data_revision FROM character_runtime WHERE character_id=?2) FROM insurance_contracts WHERE contract_id=?1")?.query_row(params![contract_id, character_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?))?;
        assert_eq!(
            (status, expiry_events, after_revision),
            (0, 0, before_revision)
        );
        assert!(
            db.insurance_contract_for_ship(at_expiry, created.ship_item_id)?
                .contract
                .is_none()
        );
        // Exercise real inventory transactions with non-active insured ships.
        let now =
            crucysian_domain::clock::filetime_now().map_err(|_| Error::Invalid("test clock"))?;
        let items = db
            .execute_development_command(
                DevelopmentCommand {
                    server_nonce: [9; 16],
                    account_id: 1,
                    character_id: created.character_id,
                    expected_context_revision: 1,
                    actor_roles: development_game_master(),
                    catalog_generation: 1,
                    catalog_manifest_sha256: [0xab; 32],
                    effective_filetime: now,
                    kind: CommandKind::GrantItems {
                        items: vec![
                            ItemGrant {
                                type_id: 10,
                                quantity: 1,
                                assembled: true
                            };
                            4
                        ],
                    },
                },
                |_| Ok(()),
            )
            .map_err(|_| Error::Invalid("fixture ship issuance"))?
            .receipt
            .new_items;
        let live = InsuranceRequest {
            now_filetime: now,
            ..request
        };
        let packaged = db
            .execute_development_command(
                DevelopmentCommand {
                    server_nonce: [12; 16],
                    account_id: 1,
                    character_id: created.character_id,
                    expected_context_revision: 1,
                    actor_roles: development_game_master(),
                    catalog_generation: 1,
                    catalog_manifest_sha256: [0xab; 32],
                    effective_filetime: now,
                    kind: CommandKind::GrantItems {
                        items: vec![ItemGrant {
                            type_id: 10,
                            quantity: 3,
                            assembled: false,
                        }],
                    },
                },
                |_| Ok(()),
            )
            .map_err(|_| Error::Invalid("fixture packaged ship issuance"))?
            .receipt
            .new_items[0]
            .item
            .id;
        assert!(
            db.insurance_contract_for_ship(live, packaged)?
                .contract
                .is_none()
        );
        assert!(matches!(
            db.insurance_contract_for_ship(
                InsuranceRequest {
                    account_id: 2,
                    ..live
                },
                packaged
            ),
            Err(_)
        ));
        assert!(matches!(
            db.purchase_personal_insurance(
                live,
                packaged,
                5.0,
                false,
                Arc::clone(&publication),
                |_| Ok(())
            ),
            Err(Error::InsuranceRejected(InsuranceRejection::InvalidShip))
        ));
        let mut issued = Vec::new();
        for item in &items {
            issued.push(
                db.purchase_personal_insurance(
                    live,
                    item.item.id,
                    5.0,
                    false,
                    Arc::clone(&publication),
                    |_| Ok(()),
                )?
                .purchase
                .contract,
            );
        }
        let make_plan = |nonce, item, effective_filetime| {
            PreparedTrash::new(TrashCommand {
                server_nonce: [nonce; 16],
                account_id: 1,
                character_id: created.character_id,
                expected_context_revision: 1,
                station_id: 6,
                catalog_generation: 1,
                catalog_manifest_sha256: [0xab; 32],
                effective_filetime,
                item_ids: vec![item],
            })
        };
        let plan = db
            .validate_inventory_trash(make_plan(10, items[0].item.id, now + 1)?)
            .map_err(|_| Error::Invalid("fixture trash validation"))?;
        assert!(
            db.execute_inventory_trash_chunk::<(), _>(Arc::clone(&plan), 0, |_| Err(
                TrashError::PublicationUnavailable
            ))
            .is_err()
        );
        assert!(
            db.insurance_contract_for_ship(
                InsuranceRequest {
                    now_filetime: now + 1,
                    ..live
                },
                items[0].item.id
            )?
            .contract
            .is_some()
        );
        db.execute_inventory_trash_chunk(Arc::clone(&plan), 0, |_| Ok(()))
            .map_err(|_| Error::Invalid("fixture trash"))?;
        assert!(
            db.execute_inventory_trash_chunk(Arc::clone(&plan), 0, |_| Ok(()))
                .map_err(|_| Error::Invalid("fixture trash replay"))?
                .receipt
                .replayed
        );
        // Both legacy move paths close the contract in their own transaction.
        db.move_inventory_item(
            "insured-typed-move".into(),
            items[1].clone(),
            InventoryPlace {
                owner_id: 2,
                location_id: 6,
                flag_id: 4,
            },
        )?;
        db.move_item(
            "insured-move".into(),
            items[2].item.id,
            crate::Place {
                owner_id: created.character_id,
                location_id: 6,
            },
            crate::Place {
                owner_id: 2,
                location_id: 6,
            },
        )?;
        let expiry = issued[3].end_filetime;
        let plan = db
            .validate_inventory_trash(make_plan(11, items[3].item.id, expiry)?)
            .map_err(|_| Error::Invalid("fixture expired trash validation"))?;
        db.execute_inventory_trash_chunk(plan, 0, |_| Ok(()))
            .map_err(|_| Error::Invalid("fixture expired trash"))?;
        let events = db.call(move |conn| {
            let mut stmt = conn.prepare_cached("SELECT c.ship_id,c.status,e.event_kind,e.occurred_filetime FROM insurance_contracts c JOIN insurance_contract_events e USING(contract_id) WHERE c.ship_id IN (?1,?2,?3,?4) AND e.event_kind<>1 ORDER BY c.ship_id")?;
            let ids: Vec<i64> = items.iter().map(|i| i.item.id as i64).collect();
            Ok(stmt.query_map(params![ids[0],ids[1],ids[2],ids[3]], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?)))?.collect::<std::result::Result<Vec<_>,_>>()?)
        })?;
        assert_eq!(events.len(), 4);
        assert_eq!(
            (events[0].1, events[0].2, events[0].3),
            (1, 5, (now + 1) as i64)
        );
        assert_eq!((events[1].1, events[1].2), (1, 5));
        assert_eq!((events[2].1, events[2].2), (1, 5));
        assert_eq!(
            (events[3].1, events[3].2, events[3].3),
            (3, 4, expiry as i64)
        );
        // Deliberately corrupt the disposable fixture: a packaged item must
        // never silently read as uninsured when an active row exists.
        let owner = created.character_id;
        db.call(move |conn| {
            conn.prepare_cached("INSERT INTO insurance_contracts(ship_id,type_id,owner_id,start_filetime,end_filetime,fraction_tenths,premium_minor,quote_source,status) VALUES(?1,10,?2,?3,?4,5,1,?5,0)")?.execute(params![id(packaged)?,id(owner)?,id(now)?,id(expiry+1)?,[0xcd_u8;32].as_slice()])?;
            Ok(())
        })?;
        assert!(matches!(
            db.insurance_contract_for_ship(
                InsuranceRequest {
                    now_filetime: expiry,
                    ..live
                },
                packaged
            ),
            Err(Error::Integrity(_))
        ));
        Ok(())
    }
}
