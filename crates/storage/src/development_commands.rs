//! Explicit privileged development issuance, with canonical wallet/item writes.
//! A bounded publication callback reserves real hidden notifications before SQL
//! commit. No transaction survives into a socket write or caller acknowledgement.
use crate::{CharacterStateSnapshot, Error, Storage, characters, id, inventory::InventoryItem};
use crucysian_domain::flags;
use crucysian_domain::roles::{ROLE_ADMIN, ROLE_GMH, ROLE_GML, ROLE_GMS, RoleMask};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};

pub const POLICY_VERSION: u64 = 1;
pub const MAX_GRANT_LINES: usize = 512;
const MAX_DISPLAY_MINOR: i64 = (1_i64 << 53) - 1;
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error(transparent)]
    Storage(#[from] Error),
    #[error("development command publication unavailable")]
    PublicationUnavailable,
}
impl From<rusqlite::Error> for CommandError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(Error::Sql(error))
    }
}
pub type CommandResult<T> = std::result::Result<T, CommandError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemGrant {
    pub type_id: u32,
    pub quantity: u32,
    pub assembled: bool,
}
#[derive(Debug, Clone)]
pub enum CommandKind {
    GrantIsk { minor_units: i64 },
    GrantAur { minor_units: i64 },
    GrantItems { items: Vec<ItemGrant> },
}
#[derive(Debug, Clone)]
pub struct DevelopmentCommand {
    pub server_nonce: [u8; 16],
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub actor_roles: RoleMask,
    pub catalog_generation: u64,
    pub catalog_manifest_sha256: [u8; 32],
    pub effective_filetime: u64,
    pub kind: CommandKind,
}
impl DevelopmentCommand {
    pub fn fingerprint(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(b"crucysian-development-issuance-v1\0");
        for value in [
            POLICY_VERSION,
            self.account_id,
            self.character_id,
            self.expected_context_revision,
            self.catalog_generation,
        ] {
            digest.update(value.to_le_bytes());
        }
        digest.update(self.actor_roles.to_le_bytes());
        digest.update(self.catalog_manifest_sha256);
        digest.update(payload(&self.kind));
        digest.finalize().into()
    }
    pub(super) fn validate(&self) -> CommandResult<()> {
        self.validate_with_limit(MAX_GRANT_LINES)
    }
    pub(super) fn validate_with_limit(&self, max_lines: usize) -> CommandResult<()> {
        for value in [
            self.account_id,
            self.character_id,
            self.expected_context_revision,
            self.catalog_generation,
            self.effective_filetime,
        ] {
            id(value)?;
        }
        if self.server_nonce == [0; 16]
            || !self
                .actor_roles
                .contains_any(ROLE_ADMIN | ROLE_GMH | ROLE_GML | ROLE_GMS)
        {
            return Err(Error::Invalid("development issuance authority missing").into());
        }
        match &self.kind {
            CommandKind::GrantIsk { minor_units }
                if (1..=MAX_DISPLAY_MINOR).contains(minor_units) => {}
            CommandKind::GrantAur { minor_units }
                if *minor_units != 0 && minor_units.unsigned_abs() <= MAX_DISPLAY_MINOR as u64 => {}
            CommandKind::GrantItems { items } if !items.is_empty() && items.len() <= max_lines => {
                for item in items {
                    if item.type_id == 0
                        || item.quantity == 0
                        || item.quantity > i32::MAX as u32
                        || item.assembled && item.quantity != 1
                    {
                        return Err(Error::Invalid("invalid development inventory grant").into());
                    }
                }
            }
            _ => return Err(Error::Invalid("invalid development issuance payload").into()),
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalletGrant {
    pub delta_minor_units: i64,
    pub balance_before: i64,
    pub balance_after: i64,
}
#[derive(Debug)]
pub struct DevelopmentReceipt {
    pub replayed: bool,
    pub character_id: u64,
    /// The selected pilot's station or solar system at the time of the grant.
    pub location_id: u64,
    pub wallet: Option<WalletGrant>,
    pub aur: Option<WalletGrant>,
    pub items_granted: usize,
    /// Newly granted rows for the creation notice, before derived custody
    /// changes such as fitting. A replay contains no item-change notices.
    pub new_items: Vec<InventoryItem>,
}
pub struct DevelopmentExecution<P> {
    pub receipt: DevelopmentReceipt,
    pub publication: Option<P>,
}

pub(crate) fn migrate(tx: &Transaction<'_>) -> crate::Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE development_command_receipts(
        server_nonce BLOB NOT NULL PRIMARY KEY CHECK(typeof(server_nonce)='blob' AND length(server_nonce)=16),
        fingerprint BLOB NOT NULL CHECK(typeof(fingerprint)='blob' AND length(fingerprint)=32),
        account_id INTEGER NOT NULL REFERENCES accounts(id),character_id INTEGER NOT NULL REFERENCES characters(id),
        location_id INTEGER NOT NULL CHECK(location_id>0),context_revision INTEGER NOT NULL CHECK(context_revision>0),
        actor_roles BLOB NOT NULL CHECK(typeof(actor_roles)='blob' AND length(actor_roles)=8),
        catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0),catalog_manifest_sha256 BLOB NOT NULL CHECK(length(catalog_manifest_sha256)=32),
        effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0),policy_version INTEGER NOT NULL CHECK(policy_version=1),
        payload BLOB NOT NULL CHECK(length(payload) BETWEEN 9 AND 4609)
      );
      CREATE TABLE development_wallet_entries(
        server_nonce BLOB NOT NULL PRIMARY KEY REFERENCES development_command_receipts(server_nonce),
        wallet_id INTEGER NOT NULL REFERENCES wallets(id),
        delta_minor_units INTEGER NOT NULL CHECK(typeof(delta_minor_units)='integer' AND delta_minor_units>0),
        balance_before INTEGER NOT NULL CHECK(typeof(balance_before)='integer'),
        balance_after INTEGER NOT NULL CHECK(typeof(balance_after)='integer' AND balance_after=balance_before+delta_minor_units)
      );
      CREATE TABLE development_item_grants(
        server_nonce BLOB NOT NULL REFERENCES development_command_receipts(server_nonce),
        ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 511),item_id INTEGER NOT NULL UNIQUE REFERENCES items(id),
        PRIMARY KEY(server_nonce,ordinal)
      );
    "#)?;
    for (table, key) in [
        ("development_command_receipts", "server_nonce"),
        ("development_wallet_entries", "server_nonce"),
    ] {
        tx.execute_batch(&format!("CREATE TRIGGER {table}_no_replace BEFORE INSERT ON {table} WHEN EXISTS(SELECT 1 FROM {table} WHERE {key}=NEW.{key}) BEGIN SELECT RAISE(ABORT,'development operation cannot be replaced'); END;"))?;
    }
    tx.execute_batch("CREATE TRIGGER development_items_no_replace BEFORE INSERT ON development_item_grants WHEN EXISTS(SELECT 1 FROM development_item_grants WHERE (server_nonce=NEW.server_nonce AND ordinal=NEW.ordinal) OR item_id=NEW.item_id) BEGIN SELECT RAISE(ABORT,'development grant cannot be replaced'); END;
      CREATE TRIGGER development_receipt_revision AFTER INSERT ON development_command_receipts BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER development_wallet_revision AFTER INSERT ON development_wallet_entries BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN (SELECT character_id FROM character_wallets WHERE wallet_id=NEW.wallet_id); END;
      CREATE TRIGGER development_items_revision AFTER INSERT ON development_item_grants BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=(SELECT character_id FROM development_command_receipts WHERE server_nonce=NEW.server_nonce); END;")?;
    for table in [
        "development_command_receipts",
        "development_wallet_entries",
        "development_item_grants",
    ] {
        for action in ["UPDATE", "DELETE"] {
            tx.execute_batch(&format!("CREATE TRIGGER {table}_immutable_{action} BEFORE {action} ON {table} BEGIN SELECT RAISE(ABORT,'development journal is immutable'); END;"))?;
        }
    }
    Ok(())
}

impl Storage {
    /// The callback is bounded in-memory work on the existing writer. Returning
    /// an error aborts every issuance row and ID allocation. Its returned token
    /// must abort on Drop and be committed only after this method returns Ok.
    pub fn execute_development_command<P, F>(
        &self,
        command: DevelopmentCommand,
        prepare_publication: F,
    ) -> CommandResult<DevelopmentExecution<P>>
    where
        P: Send + 'static,
        F: FnOnce(&DevelopmentReceipt) -> CommandResult<P> + Send + 'static,
    {
        command.validate()?;
        self.call(move |conn| {
            Ok(
                execute(conn, command, prepare_publication).map_err(|error| match error {
                    CommandError::Storage(error) => {
                        CommandError::Storage(crate::dogma::map_pending_fence(error))
                    }
                    other => other,
                }),
            )
        })?
    }
}
fn execute<P, F>(
    conn: &mut Connection,
    command: DevelopmentCommand,
    prepare: F,
) -> CommandResult<DevelopmentExecution<P>>
where
    F: FnOnce(&DevelopmentReceipt) -> CommandResult<P>,
{
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let execution = execute_in_transaction(&tx, command, prepare)?;
    crate::mark("command");
    tx.commit()?;
    crate::mark("commit");
    Ok(execution)
}

pub(super) fn execute_in_transaction<P, F>(
    tx: &Transaction<'_>,
    command: DevelopmentCommand,
    prepare: F,
) -> CommandResult<DevelopmentExecution<P>>
where
    F: FnOnce(&DevelopmentReceipt) -> CommandResult<P>,
{
    execute_with_grant(tx, command, |_, _, _| Ok(Vec::new()), |_, _, receipt, _| prepare(receipt))
}

/// Complete a derived item operation and reserve its publication in the same
/// transaction as the audited grant. A replay has already committed both. The
/// optional slots place single units into grant zero (the hull) on insertion.
pub(super) fn execute_with_grant<P, S, F>(
    tx: &Transaction<'_>,
    command: DevelopmentCommand,
    kit_slots: S,
    prepare: F,
) -> CommandResult<DevelopmentExecution<P>>
where
    S: FnOnce(&Transaction<'_>, &CharacterStateSnapshot, &[ItemGrant]) -> crate::Result<Vec<Option<u32>>>,
    F: FnOnce(&Transaction<'_>, &CharacterStateSnapshot, &DevelopmentReceipt, bool) -> CommandResult<P>,
{
    let account = id(command.account_id)?;
    let character = id(command.character_id)?;
    let profile = characters::snapshot_in_transaction(tx, account, character)?;
    if profile.delete_prepare_time.is_some_and(|time| time > 0)
        || profile.context_revision != command.expected_context_revision
    {
        return Err(Error::Conflict("development command selection changed").into());
    }
    let fingerprint = command.fingerprint();
    let old:Option<(Vec<u8>,i64,i64,i64)>=tx.prepare_cached("SELECT fingerprint,account_id,character_id,location_id FROM development_command_receipts WHERE server_nonce=?1")?.query_row([command.server_nonce.as_slice()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    if let Some((stored, owner, target, location)) = old {
        if stored != fingerprint || owner != account || target != character {
            return Err(Error::Conflict("development nonce reused with different input").into());
        }
        let wallet = read_wallet(tx, &command.server_nonce)?;
        let aur = if matches!(command.kind, CommandKind::GrantAur { .. }) {
            Some(
                read_aur(tx, account, character, &command.server_nonce)?.ok_or(
                    Error::Integrity("AUR command has no canonical entry".into()),
                )?,
            )
        } else {
            None
        };
        let count: i64 = tx.prepare_cached("SELECT count(*) FROM development_item_grants WHERE server_nonce=?1")?.query_row([command.server_nonce.as_slice()],
            |r| r.get(0),
        )?;
        return Ok(DevelopmentExecution {
            receipt: DevelopmentReceipt {
                replayed: true,
                character_id: command.character_id,
                location_id: location as u64,
                wallet,
                aur,
                items_granted: count as usize,
                new_items: vec![],
            },
            publication: None,
        });
    }
    let actual: Option<(i64, String)> = tx
        .prepare_cached("SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let hash = command
        .catalog_manifest_sha256
        .iter()
        .map(|value| format!("{value:02x}"))
        .collect::<String>();
    if actual != Some((id(command.catalog_generation)?, hash))
        || profile.catalog_generation != command.catalog_generation
        || profile.catalog_manifest_sha256 != command.catalog_manifest_sha256
    {
        return Err(Error::Conflict("development catalog publication changed").into());
    }
    let scale:Option<(i64,i64)>=tx.prepare_cached("SELECT isk_minor_units_per_unit,aur_minor_units_per_unit FROM local_currency_policy WHERE singleton=1 AND policy_version=1")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if scale != Some((100, 100)) {
        return Err(
            Error::Integrity("development currency denomination unavailable".into()).into(),
        );
    }
    let location = match command.kind {
        CommandKind::GrantItems { .. } => profile.docked_station()?,
        CommandKind::GrantIsk { .. } | CommandKind::GrantAur { .. } => profile.ship_location_id,
    };
    tx.prepare_cached("INSERT INTO development_command_receipts VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,1,?11)")?.execute(params![
            command.server_nonce.as_slice(),
            fingerprint.as_slice(),
            account,
            character,
            id(location)?,
            id(command.expected_context_revision)?,
            command.actor_roles.to_le_bytes().as_slice(),
            id(command.catalog_generation)?,
            command.catalog_manifest_sha256.as_slice(),
            id(command.effective_filetime)?,
            payload(&command.kind)
        ],
    )?;
    let mut new_items = Vec::new();
    let mut placed_in_slots = false;
    let mut wallet = None;
    let mut aur = None;
    match command.kind {
        CommandKind::GrantIsk { minor_units } => {
            super::wallet_reads::validate_isk_history(tx, &profile)?;
            let balance = profile
                .wallet_balance
                .checked_add(minor_units)
                .filter(|balance| balance.abs() <= MAX_DISPLAY_MINOR)
                .ok_or(Error::Invalid(
                    "development wallet amount overflows display range",
                ))?;
            tx.prepare_cached("UPDATE wallets SET balance=?2 WHERE id=?1")?.execute(params![id(profile.wallet_id)?, balance],
            )?;
            tx.prepare_cached("INSERT INTO development_wallet_entries VALUES(?1,?2,?3,?4,?5)")?.execute(params![
                    command.server_nonce.as_slice(),
                    id(profile.wallet_id)?,
                    minor_units,
                    profile.wallet_balance,
                    balance
                ],
            )?;
            wallet = Some(WalletGrant {
                delta_minor_units: minor_units,
                balance_before: profile.wallet_balance,
                balance_after: balance,
            });
        }
        CommandKind::GrantAur { minor_units } => {
            let operation = aur_operation(&command.server_nonce);
            let (before, after, replayed) = crate::character_services::adjust_aur_in_transaction(
                tx,
                account,
                &operation,
                minor_units,
            )?;
            if replayed {
                return Err(Error::Integrity(
                    "AUR entry exists without development receipt".into(),
                )
                .into());
            }
            if after > MAX_DISPLAY_MINOR {
                return Err(Error::Invalid("AUR balance exceeds display range").into());
            }
            tx.prepare_cached("INSERT INTO account_aur_journal_metadata(operation,account_id,character_id,occurred_filetime) VALUES(?1,?2,?3,?4)")?.execute(params![operation,account,character,id(command.effective_filetime)?])?;
            aur = Some(WalletGrant {
                delta_minor_units: minor_units,
                balance_before: before,
                balance_after: after,
            });
        }
        CommandKind::GrantItems { items } => {
            let slots = kit_slots(tx, &profile, &items)?;
            placed_in_slots = !slots.is_empty();
            let station = id(location)?;
            let static_ids = characters::StaticIdCheck::load(tx)?;
            let ids = characters::allocate_item_batch(tx, &static_ids, items.len())?;
            let hull = ids.first().copied().ok_or(Error::Invalid("empty item grant"))?;
            let mut insert_item = tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?;
            let mut insert_metadata = tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,?3)")?;
            let mut insert_name = tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?;
            let mut record_grant = tx.prepare_cached("INSERT INTO development_item_grants VALUES(?1,?2,?3)")?;
            for (ordinal, (item, item_id)) in items.into_iter().zip(ids).enumerate() {
                let (location, flag, assembled) = match slots.get(ordinal).copied().flatten() {
                    Some(flag) => (hull, flag, true),
                    None => (station, flags::HANGAR, item.assembled),
                };
                insert_item.execute(params![item_id, item.type_id, character, location, item.quantity])?;
                insert_metadata.execute(params![item_id, flag, assembled])?;
                insert_name.execute([item_id])?;
                record_grant.execute(params![command.server_nonce.as_slice(), ordinal as i64, item_id])?;
                new_items.push(InventoryItem {
                    item: crate::Item {
                        id: item_id as u64,
                        type_id: u64::from(item.type_id),
                        owner_id: command.character_id,
                        location_id: station as u64,
                        quantity: u64::from(item.quantity),
                    },
                    flag_id: flags::HANGAR,
                    encoded_singleton: u64::from(item.assembled),
                });
            }
        }
    }
    let receipt = DevelopmentReceipt {
        replayed: false,
        character_id: command.character_id,
        location_id: location,
        wallet,
        aur,
        items_granted: new_items.len(),
        new_items,
    };
    crate::mark("grant");
    let publication = prepare(tx, &profile, &receipt, placed_in_slots)?;
    crate::mark("publication");
    Ok(DevelopmentExecution {
        receipt,
        publication: Some(publication),
    })
}
fn read_wallet(tx: &Transaction<'_>, nonce: &[u8; 16]) -> CommandResult<Option<WalletGrant>> {
    Ok(tx.prepare_cached("SELECT delta_minor_units,balance_before,balance_after FROM development_wallet_entries WHERE server_nonce=?1")?.query_row([nonce.as_slice()],|r|Ok(WalletGrant{delta_minor_units:r.get(0)?,balance_before:r.get(1)?,balance_after:r.get(2)?})).optional()?)
}
fn aur_operation(nonce: &[u8; 16]) -> String {
    format!(
        "gm-aur-v1:{}",
        nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}
fn read_aur(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    nonce: &[u8; 16],
) -> CommandResult<Option<WalletGrant>> {
    let row: Option<(i64,i64)> = tx.prepare_cached("SELECT a.delta_minor_units,a.balance_after FROM account_aur_entries a JOIN account_aur_journal_metadata m ON m.operation=a.operation WHERE a.operation=?1 AND a.account_id=?2 AND m.character_id=?3")?.query_row(params![aur_operation(nonce),account,character],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    row.map(|(delta, after)| {
        let before = after
            .checked_sub(delta)
            .filter(|v| *v >= 0)
            .ok_or(Error::Integrity("invalid AUR receipt".into()))?;
        Ok(WalletGrant {
            delta_minor_units: delta,
            balance_before: before,
            balance_after: after,
        })
    })
    .transpose()
}
fn payload(kind: &CommandKind) -> Vec<u8> {
    match kind {
        CommandKind::GrantIsk { minor_units } => {
            let mut bytes = vec![1];
            bytes.extend_from_slice(&minor_units.to_le_bytes());
            bytes
        }
        CommandKind::GrantAur { minor_units } => {
            let mut bytes = vec![3];
            bytes.extend_from_slice(&minor_units.to_le_bytes());
            bytes
        }
        CommandKind::GrantItems { items } => {
            let mut bytes = Vec::with_capacity(1 + items.len() * 9);
            bytes.push(2);
            for item in items {
                bytes.extend_from_slice(&item.type_id.to_le_bytes());
                bytes.extend_from_slice(&item.quantity.to_le_bytes());
                bytes.push(u8::from(item.assembled));
            }
            bytes
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command as creation, fixture};
    use crucysian_domain::roles::development_game_master;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Default)]
    struct Counts {
        prepared: AtomicUsize,
        committed: AtomicUsize,
        aborted: AtomicUsize,
    }
    struct Publication {
        counts: Arc<Counts>,
        committed: bool,
    }
    impl Publication {
        fn new(counts: Arc<Counts>) -> Self {
            counts.prepared.fetch_add(1, Ordering::AcqRel);
            Self {
                counts,
                committed: false,
            }
        }
        fn commit(mut self) {
            self.committed = true;
            self.counts.committed.fetch_add(1, Ordering::AcqRel);
        }
    }
    impl Drop for Publication {
        fn drop(&mut self) {
            if !self.committed {
                self.counts.aborted.fetch_add(1, Ordering::AcqRel);
            }
        }
    }
    fn command(character: u64, nonce: u8, kind: CommandKind) -> DevelopmentCommand {
        DevelopmentCommand {
            server_nonce: [nonce; 16],
            account_id: 1,
            character_id: character,
            expected_context_revision: 1,
            actor_roles: development_game_master(),
            catalog_generation: 1,
            catalog_manifest_sha256: [0xab; 32],
            effective_filetime: 100,
            kind,
        }
    }
    #[test]
    fn aur_grants_share_ledger_replay_rollback_and_dated_journal() -> crate::Result<()> {
        use crate::wallet_reads::{WalletJournalQuery, WalletReadRequest};
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("aur.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            crate::account_profile::initialize_new(&tx, 1)?;
            tx.commit()?;
            Ok(())
        })?;
        let created = db.create_character_transaction(creation(1, "Aurum Command", 1))?;
        let grant = command(
            created.character_id,
            31,
            CommandKind::GrantAur { minor_units: 12345 },
        );
        assert!(
            db.execute_development_command::<(), _>(grant.clone(), |_| Err(
                CommandError::PublicationUnavailable
            ))
            .is_err()
        );
        let request = WalletReadRequest {
            account_id: 1,
            character_id: created.character_id,
            expected_context_revision: 1,
        };
        assert_eq!(db.wallet_read_snapshot(request, None)?.aur_minor_units, 0);
        let applied = db
            .execute_development_command(grant.clone(), |receipt| {
                assert_eq!(receipt.aur.unwrap().balance_after, 12345);
                Ok(())
            })
            .map_err(|_| Error::Invalid("AUR fixture grant failed"))?;
        assert!(!applied.receipt.replayed);
        let replay = db
            .execute_development_command::<(), _>(grant, |_| panic!("replay publishes"))
            .map_err(|_| Error::Invalid("AUR fixture replay failed"))?;
        assert!(replay.receipt.replayed);
        assert_eq!(replay.receipt.aur.unwrap().balance_after, 12345);
        let debit = command(
            created.character_id,
            32,
            CommandKind::GrantAur { minor_units: -345 },
        );
        db.execute_development_command(debit, |_| Ok(()))
            .map_err(|_| Error::Invalid("AUR fixture debit failed"))?;
        let query = WalletJournalQuery {
            account_key: 1200,
            before_filetime: None,
            entry_type_id: None,
            transaction_id: None,
            reverse: true,
        };
        let snapshot = db.wallet_read_snapshot(request, Some(query))?;
        assert_eq!(snapshot.aur_minor_units, 12000);
        assert_eq!(snapshot.entries.len(), 2);
        assert_eq!(
            (
                snapshot.entries[0].delta_minor_units,
                snapshot.entries[0].balance_after,
                snapshot.entries[0].transaction_filetime
            ),
            (-345, 12000, 100)
        );
        assert_eq!(
            (
                snapshot.entries[1].delta_minor_units,
                snapshot.entries[1].balance_after
            ),
            (12345, 12345)
        );
        // Model a real pre-v19 canonical entry with no recoverable date.
        db.call(|conn| {
            let tx = conn.transaction()?;
            tx.prepare_cached("UPDATE account_aur_balances SET minor_units=minor_units+1 WHERE account_id=1")?.execute([])?;
            tx.prepare_cached("INSERT INTO account_aur_entries VALUES('legacy-undated',1,1,12001)")?.execute([])?;
            tx.commit()?;
            Ok(())
        })?;
        assert!(db.wallet_read_snapshot(request, Some(query)).is_err());
        db.shutdown()?;
        Ok(())
    }
    #[test]
    fn wallet_grant_journal_replays_exactly_and_distinct_server_nonce_grants_again()
    -> crate::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("wallet.sqlite");
        let db = fixture(&path)?;
        let created = db.create_character_transaction(creation(1, "Wallet Command", 1))?;
        let counts = Arc::new(Counts::default());
        let publish = Arc::clone(&counts);
        let first = command(
            created.character_id,
            1,
            CommandKind::GrantIsk { minor_units: 12345 },
        );
        let applied = db
            .execute_development_command(first.clone(), move |receipt| {
                assert_eq!(
                    receipt.wallet,
                    Some(WalletGrant {
                        delta_minor_units: 12345,
                        balance_before: 500_000,
                        balance_after: 512_345
                    })
                );
                Ok(Publication::new(publish))
            })
            .map_err(|_| Error::Invalid("wallet grant fixture failed"))?;
        assert_eq!(db.wallet_balance(created.character_id)?, 512_345);
        assert_eq!(counts.prepared.load(Ordering::Acquire), 1);
        assert_eq!(counts.committed.load(Ordering::Acquire), 0);
        applied.publication.unwrap().commit();
        let replay = db
            .execute_development_command::<Publication, _>(first.clone(), |_| {
                panic!("replay must not publish stale notifications")
            })
            .map_err(|_| Error::Invalid("wallet replay fixture failed"))?;
        assert!(replay.receipt.replayed);
        assert!(replay.publication.is_none());
        assert_eq!(db.wallet_balance(created.character_id)?, 512_345);
        let mut wrong = first.clone();
        wrong.kind = CommandKind::GrantIsk { minor_units: 12346 };
        assert!(
            db.execute_development_command::<Publication, _>(wrong, |_| panic!(
                "mismatched replay callback"
            ))
            .is_err()
        );
        let mut next = first;
        next.server_nonce = [2; 16];
        let publish = Arc::clone(&counts);
        let second = db
            .execute_development_command(next, move |_| Ok(Publication::new(publish)))
            .map_err(|_| Error::Invalid("second issuance failed"))?;
        second.publication.unwrap().commit();
        assert_eq!(db.wallet_balance(created.character_id)?, 524_690);
        let conn = Connection::open(&path)?;
        assert_eq!(
            conn.prepare_cached("SELECT count(*),sum(delta_minor_units) FROM development_wallet_entries")?.query_row([],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            )?,
            (2, 24690)
        );
        assert_eq!(counts.aborted.load(Ordering::Acquire), 0);
        db.shutdown()
    }
    #[test]
    fn real_hangar_items_and_ids_are_atomic_and_publication_failure_allocates_nothing()
    -> crate::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("items.sqlite");
        let db = fixture(&path)?;
        let created = db.create_character_transaction(creation(1, "Item Command", 1))?;
        let grant = command(
            created.character_id,
            3,
            CommandKind::GrantItems {
                items: vec![
                    ItemGrant {
                        type_id: 9854,
                        quantity: 1,
                        assembled: true,
                    },
                    ItemGrant {
                        type_id: 9858,
                        quantity: 1,
                        assembled: true,
                    },
                ],
            },
        );
        let before = db.character_state_snapshot(1, created.character_id)?;
        let next_before = db.call(|conn| {
            Ok(conn.prepare_cached("SELECT next_id FROM world_id_sequences WHERE namespace='item'")?.query_row([],
                |r| r.get::<_, i64>(0),
            )?)
        })?;
        assert!(matches!(
            db.execute_development_command::<Publication, _>(grant.clone(), |_| Err(
                CommandError::PublicationUnavailable
            )),
            Err(CommandError::PublicationUnavailable)
        ));
        assert_eq!(
            db.character_state_snapshot(1, created.character_id)?,
            before
        );
        assert_eq!(
            db.call(|conn| Ok(conn.prepare_cached("SELECT next_id FROM world_id_sequences WHERE namespace='item'")?.query_row([],
                |r| r.get::<_, i64>(0)
            )?))?,
            next_before
        );
        let counts = Arc::new(Counts::default());
        let publish = Arc::clone(&counts);
        let execution = db
            .execute_development_command(grant.clone(), move |receipt| {
                assert_eq!(receipt.new_items.len(), 2);
                assert!(receipt.new_items.iter().all(|item| item.flag_id == 4
                    && item.encoded_singleton == 1
                    && item.item.quantity == 1));
                Ok(Publication::new(publish))
            })
            .map_err(|_| Error::Invalid("inventory issuance fixture failed"))?;
        let items = execution.receipt.new_items;
        assert!(items[0].item.id < items[1].item.id);
        assert!(
            items
                .iter()
                .all(|item| item.item.owner_id == created.character_id
                    && Some(item.item.location_id) == before.station_id)
        );
        execution.publication.unwrap().commit();
        let current = db.character_state_snapshot(1, created.character_id)?;
        assert_eq!(current.context_revision, before.context_revision);
        assert!(current.data_revision > before.data_revision);
        let hangar = db.inventory_snapshot_docked(
            1,
            created.character_id,
            before.docked_station()?,
            created.ship_item_id,
            before.context_revision,
            10,
        )?;
        for item in &items {
            assert!(hangar.contains(item));
        }
        let replay = db
            .execute_development_command::<Publication, _>(grant, |_| {
                panic!("inventory replay notification")
            })
            .map_err(|_| Error::Invalid("inventory replay failed"))?;
        assert_eq!(replay.receipt.items_granted, 2);
        assert!(replay.receipt.new_items.is_empty());
        assert_eq!(
            db.inventory_snapshot_docked(
                1,
                created.character_id,
                before.docked_station()?,
                created.ship_item_id,
                before.context_revision,
                10
            )?,
            hangar
        );
        let conn = Connection::open(&path)?;
        assert_eq!(conn.prepare_cached("SELECT count(*) FROM development_item_grants g JOIN world_ids w ON w.id=g.item_id AND w.kind='item' JOIN item_custom_names n ON n.item_id=g.item_id WHERE n.custom_name IS NULL")?.query_row([],|r|r.get::<_,i64>(0))?,2);
        db.shutdown()
    }
    #[test]
    fn prepared_publication_aborts_when_deferred_commit_fails_and_all_sql_effects_rollback()
    -> crate::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("late-failure.sqlite");
        let db = fixture(&path)?;
        let created = db.create_character_transaction(creation(1, "Rollback Command", 1))?;
        db.call(|conn| {conn.execute_batch("CREATE TABLE fixture_parent(id INTEGER PRIMARY KEY); CREATE TABLE fixture_deferred(id INTEGER REFERENCES fixture_parent(id) DEFERRABLE INITIALLY DEFERRED);
            CREATE TRIGGER fixture_commit_failure AFTER INSERT ON development_command_receipts BEGIN INSERT INTO fixture_deferred VALUES(99); END;")?;Ok(())})?;
        let before = db.character_state_snapshot(1, created.character_id)?;
        let counts = Arc::new(Counts::default());
        let publish = Arc::clone(&counts);
        let result = db.execute_development_command(
            command(
                created.character_id,
                4,
                CommandKind::GrantIsk { minor_units: 100 },
            ),
            move |_| Ok(Publication::new(publish)),
        );
        assert!(result.is_err());
        assert_eq!(counts.prepared.load(Ordering::Acquire), 1);
        assert_eq!(counts.committed.load(Ordering::Acquire), 0);
        assert_eq!(counts.aborted.load(Ordering::Acquire), 1);
        assert_eq!(
            db.character_state_snapshot(1, created.character_id)?,
            before
        );
        let conn = Connection::open(&path)?;
        assert_eq!(
            conn.prepare_cached("SELECT count(*) FROM development_command_receipts")?.query_row([],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        assert_eq!(
            conn.prepare_cached("SELECT count(*) FROM development_wallet_entries")?.query_row([], |r| r
                .get::<_, i64>(0))?,
            0
        );
        db.shutdown()
    }
    #[test]
    fn ownership_role_context_source_and_publication_fences_precede_every_grant()
    -> crate::Result<()> {
        let temp = tempfile::tempdir()?;
        let db = fixture(&temp.path().join("guards.sqlite"))?;
        let created = db.create_character_transaction(creation(1, "Guarded Command", 1))?;
        let base = command(
            created.character_id,
            5,
            CommandKind::GrantIsk { minor_units: 100 },
        );
        let mut invalid = base.clone();
        invalid.account_id = 2;
        assert!(
            db.execute_development_command::<Publication, _>(invalid, |_| panic!(
                "foreign callback"
            ))
            .is_err()
        );
        let mut invalid = base.clone();
        invalid.actor_roles = RoleMask::NONE;
        assert!(
            db.execute_development_command::<Publication, _>(invalid, |_| panic!("role callback"))
                .is_err()
        );
        let mut invalid = base.clone();
        invalid.expected_context_revision += 1;
        assert!(
            db.execute_development_command::<Publication, _>(invalid, |_| panic!("stale callback"))
                .is_err()
        );
        let mut invalid = base.clone();
        invalid.catalog_manifest_sha256 = [0; 32];
        assert!(
            db.execute_development_command::<Publication, _>(invalid, |_| panic!(
                "source callback"
            ))
            .is_err()
        );
        let (_, guard) = db.reserve_character_publication(1, created.character_id)?;
        assert!(
            db.execute_development_command::<Publication, _>(base, |_| panic!("fenced callback"))
                .is_err()
        );
        assert_eq!(db.wallet_balance(created.character_id)?, 500_000);
        drop(guard);
        db.flush()?;
        db.shutdown()
    }
}
