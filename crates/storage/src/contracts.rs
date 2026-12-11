//! Contract login reads for the explicitly established, sealed new universe.
//! Migration creates authority tables; it never establishes legacy emptiness.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id, universe};
use rusqlite::Transaction;

pub const CONTRACT_LOGIN_POLICY_VERSION: u64 = 1;

/// Exact build-360229 constants, not a claim that their mutation rules exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ContractType {
    ItemExchange = 1,
    Auction = 2,
    Courier = 3,
    Loan = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ContractStatus {
    Outstanding = 0,
    InProgress = 1,
    FinishedIssuer = 2,
    FinishedContractor = 3,
    Finished = 4,
    Cancelled = 5,
    Rejected = 6,
    Failed = 7,
    Deleted = 8,
    Reversed = 9,
}

#[derive(Debug, Clone, Copy)]
pub struct ContractLoginRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
}

/// Fields actually read by target NeocomBlink. V1 returns these projections
/// only after proving that the canonical registry AND history contain no rows.
#[derive(Debug, Clone, Copy)]
pub struct AssignedContract {
    pub contract_id: u64,
    pub issuer_id: u64,
}
#[derive(Debug, Clone, Copy)]
pub struct AttentionContract {
    pub contract_id: u64,
}
#[derive(Debug, Clone, Copy)]
pub struct InProgressContract {
    pub contract_id: u64,
    pub start_station_id: u64,
    pub end_station_id: u64,
    pub expires_filetime: u64,
}
pub struct ContractLoginSnapshot {
    pub profile: CharacterStateSnapshot,
    pub policy_version: u64,
    pub assigned_to_me: Vec<AssignedContract>,
    pub needs_attention: Vec<AttentionContract>,
    pub in_progress: Vec<InProgressContract>,
}

/// No initialization insert, guessed legacy state or future mutation trigger.
/// All DML remains unavailable, including before the universe origin is sealed.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE contract_registry(
        contract_id INTEGER PRIMARY KEY CHECK(typeof(contract_id)='integer' AND contract_id>0),
        contract_type INTEGER NOT NULL CHECK(typeof(contract_type)='integer' AND contract_type BETWEEN 1 AND 4),
        status INTEGER NOT NULL CHECK(typeof(status)='integer' AND status BETWEEN 0 AND 9),
        issuer_id INTEGER NOT NULL CHECK(typeof(issuer_id)='integer' AND issuer_id>0),
        issuer_corporation_id INTEGER NOT NULL CHECK(typeof(issuer_corporation_id)='integer' AND issuer_corporation_id>0),
        for_corporation INTEGER NOT NULL CHECK(typeof(for_corporation)='integer' AND for_corporation IN(0,1)),
        assignee_id INTEGER CHECK(assignee_id IS NULL OR (typeof(assignee_id)='integer' AND assignee_id>0)),
        acceptor_id INTEGER CHECK(acceptor_id IS NULL OR (typeof(acceptor_id)='integer' AND acceptor_id>0)),
        accepted_for_corporation INTEGER NOT NULL CHECK(typeof(accepted_for_corporation)='integer' AND accepted_for_corporation IN(0,1)),
        start_station_id INTEGER NOT NULL CHECK(typeof(start_station_id)='integer' AND start_station_id>0),
        end_station_id INTEGER CHECK(end_station_id IS NULL OR (typeof(end_station_id)='integer' AND end_station_id>0)),
        issued_filetime INTEGER NOT NULL CHECK(typeof(issued_filetime)='integer' AND issued_filetime>0),
        expires_filetime INTEGER NOT NULL CHECK(typeof(expires_filetime)='integer' AND expires_filetime>=issued_filetime),
        accepted_filetime INTEGER CHECK(accepted_filetime IS NULL OR (typeof(accepted_filetime)='integer' AND accepted_filetime>=issued_filetime)),
        completion_deadline_filetime INTEGER CHECK(completion_deadline_filetime IS NULL OR (typeof(completion_deadline_filetime)='integer' AND completion_deadline_filetime>=issued_filetime))
      );
      CREATE TABLE contract_state_history(
        contract_id INTEGER NOT NULL REFERENCES contract_registry(contract_id),
        sequence INTEGER NOT NULL CHECK(typeof(sequence)='integer' AND sequence>0),
        status INTEGER NOT NULL CHECK(typeof(status)='integer' AND status BETWEEN 0 AND 9),
        actor_owner_id INTEGER NOT NULL CHECK(typeof(actor_owner_id)='integer' AND actor_owner_id>0),
        occurred_filetime INTEGER NOT NULL CHECK(typeof(occurred_filetime)='integer' AND occurred_filetime>0),
        PRIMARY KEY(contract_id,sequence)
      );
      CREATE TRIGGER contracts_registry_no_insert BEFORE INSERT ON contract_registry
        BEGIN SELECT RAISE(ABORT,'contract mutation unsupported by sealed universe policy'); END;
      CREATE TRIGGER contracts_registry_no_update BEFORE UPDATE ON contract_registry
        BEGIN SELECT RAISE(ABORT,'contract mutation unsupported by sealed universe policy'); END;
      CREATE TRIGGER contracts_registry_no_delete BEFORE DELETE ON contract_registry
        BEGIN SELECT RAISE(ABORT,'contract mutation unsupported by sealed universe policy'); END;
      CREATE TRIGGER contracts_history_no_insert BEFORE INSERT ON contract_state_history
        BEGIN SELECT RAISE(ABORT,'contract history mutation unsupported by sealed universe policy'); END;
      CREATE TRIGGER contracts_history_no_update BEFORE UPDATE ON contract_state_history
        BEGIN SELECT RAISE(ABORT,'contract history mutation unsupported by sealed universe policy'); END;
      CREATE TRIGGER contracts_history_no_delete BEFORE DELETE ON contract_state_history
        BEGIN SELECT RAISE(ABORT,'contract history mutation unsupported by sealed universe policy'); END;
    "#)?;
    Ok(())
}

pub(super) fn require_empty_registry(tx: &Transaction<'_>) -> Result<()> {
    let nonempty: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM contract_registry) OR EXISTS(SELECT 1 FROM contract_state_history)")?.query_row([], |row| row.get(0),
    )?;
    if nonempty {
        return Err(Error::Integrity(
            "sealed new-universe contract authority is not empty".into(),
        ));
    }
    Ok(())
}

impl Storage {
    /// Blocking read on the existing writer. The origin marker is required in
    /// the same transaction as the owned selected profile and registry proof.
    /// A nonempty domain requires a complete later contract policy; V1 cannot
    /// turn it into a misleading empty login response.
    pub fn contract_login_snapshot(
        &self,
        request: ContractLoginRequest,
    ) -> Result<ContractLoginSnapshot> {
        let account = id(request.account_id)?;
        let character = id(request.character_id)?;
        id(request.expected_context_revision)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != request.expected_context_revision {
                return Err(Error::Conflict("contract login selected context changed"));
            }
            universe::require_empty_new_universe(&tx)?;
            require_empty_registry(&tx)?;
            tx.commit()?;
            Ok(ContractLoginSnapshot {
                profile,
                policy_version: CONTRACT_LOGIN_POLICY_VERSION,
                assigned_to_me: Vec::new(),
                needs_attention: Vec::new(),
                in_progress: Vec::new(),
            })
        })
    }
}
