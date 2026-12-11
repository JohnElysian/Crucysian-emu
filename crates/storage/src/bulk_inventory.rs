//! Resumable development issuance. One call commits at most 32 real items.
//! The caller yields the writer between calls and waits for actual publication.
use crate::{
    Error, Storage, characters,
    development_commands::{
        CommandError, CommandKind, CommandResult, DevelopmentCommand, DevelopmentExecution,
        DevelopmentReceipt, execute_in_transaction,
    },
    id,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub const CHUNK_LINES: usize = 32;
pub const MAX_BULK_LINES: usize = 65_536;

/// Prepare once off the SQLite writer. A restart/resume supplies the same
/// source-bound plan; only its fingerprint and committed progress are durable.
pub struct PreparedBulkGrant {
    command: DevelopmentCommand,
    fingerprint: [u8; 32],
    resume_fingerprint: [u8; 32],
    total_lines: u32,
    chunks: u32,
    reused_completed: bool,
}
impl PreparedBulkGrant {
    pub fn new(command: DevelopmentCommand) -> CommandResult<Self> {
        command.validate_with_limit(MAX_BULK_LINES)?;
        let CommandKind::GrantItems { items } = &command.kind else {
            return Err(Error::Invalid("bulk issuance requires inventory items").into());
        };
        let total_lines = items.len() as u32;
        let chunks = items.len().div_ceil(CHUNK_LINES) as u32;
        let mut digest = Sha256::new();
        digest.update(b"crucysian-bulk-inventory-resume-v1\0");
        digest.update(command.fingerprint());
        digest.update((CHUNK_LINES as u64).to_le_bytes());
        let resume_fingerprint: [u8; 32] = digest.finalize().into();
        let fingerprint = plan_fingerprint(&resume_fingerprint, command.effective_filetime);
        Ok(Self {
            command,
            fingerprint,
            resume_fingerprint,
            total_lines,
            chunks,
            reused_completed: false,
        })
    }
    pub fn total_lines(&self) -> u32 {
        self.total_lines
    }
    pub fn chunk_count(&self) -> u32 {
        self.chunks
    }
    pub fn operation_id(&self) -> [u8; 16] {
        self.command.server_nonce
    }
    pub fn reused_completed(&self) -> bool {
        self.reused_completed
    }
    fn child(&self, chunk: u32) -> CommandResult<DevelopmentCommand> {
        if chunk >= self.chunks {
            return Err(Error::Invalid("bulk chunk exceeds plan").into());
        }
        let CommandKind::GrantItems { items } = &self.command.kind else {
            unreachable!()
        };
        let first = chunk as usize * CHUNK_LINES;
        let end = (first + CHUNK_LINES).min(items.len());
        let mut digest = Sha256::new();
        digest.update(b"crucysian-bulk-inventory-child-v1\0");
        digest.update(self.command.server_nonce);
        digest.update(self.fingerprint);
        digest.update(chunk.to_le_bytes());
        let hash = digest.finalize();
        let mut nonce = [0; 16];
        nonce.copy_from_slice(&hash[..16]);
        let child = DevelopmentCommand {
            server_nonce: nonce,
            account_id: self.command.account_id,
            character_id: self.command.character_id,
            expected_context_revision: self.command.expected_context_revision,
            actor_roles: self.command.actor_roles,
            catalog_generation: self.command.catalog_generation,
            catalog_manifest_sha256: self.command.catalog_manifest_sha256,
            effective_filetime: self.command.effective_filetime,
            kind: CommandKind::GrantItems {
                items: items[first..end].to_vec(),
            },
        };
        child.validate_with_limit(CHUNK_LINES)?;
        Ok(child)
    }
}
fn plan_fingerprint(semantic: &[u8; 32], effective: u64) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"crucysian-bulk-inventory-v1\0");
    digest.update(semantic);
    digest.update(effective.to_le_bytes());
    digest.finalize().into()
}

pub struct BulkDevelopmentExecution<P> {
    pub execution: DevelopmentExecution<P>,
    pub total_lines: u32,
    pub completed_lines: u32,
    pub next_chunk: u32,
    pub complete: bool,
}

pub(crate) fn migrate(tx: &Transaction<'_>) -> crate::Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE development_bulk_operations(
        parent_nonce BLOB PRIMARY KEY CHECK(typeof(parent_nonce)='blob' AND length(parent_nonce)=16),
        fingerprint BLOB NOT NULL CHECK(typeof(fingerprint)='blob' AND length(fingerprint)=32),
        resume_fingerprint BLOB NOT NULL CHECK(typeof(resume_fingerprint)='blob' AND length(resume_fingerprint)=32),
        account_id INTEGER NOT NULL REFERENCES accounts(id),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        context_revision INTEGER NOT NULL CHECK(context_revision>0),
        catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0),
        catalog_manifest_sha256 BLOB NOT NULL CHECK(length(catalog_manifest_sha256)=32),
        effective_filetime INTEGER NOT NULL CHECK(effective_filetime>0),
        total_lines INTEGER NOT NULL CHECK(total_lines BETWEEN 1 AND 65536),
        chunk_count INTEGER NOT NULL CHECK(chunk_count=(total_lines+31)/32),
        policy_version INTEGER NOT NULL CHECK(policy_version=1));
      CREATE INDEX development_bulk_pending ON development_bulk_operations(character_id,context_revision);
      CREATE TABLE development_bulk_chunks(
        parent_nonce BLOB NOT NULL REFERENCES development_bulk_operations(parent_nonce),
        chunk_index INTEGER NOT NULL CHECK(chunk_index BETWEEN 0 AND 2047),
        first_ordinal INTEGER NOT NULL CHECK(first_ordinal=chunk_index*32),
        line_count INTEGER NOT NULL CHECK(line_count BETWEEN 1 AND 32),
        child_nonce BLOB NOT NULL UNIQUE REFERENCES development_command_receipts(server_nonce),
        PRIMARY KEY(parent_nonce,chunk_index));
      CREATE TABLE development_bulk_confirmations(
        parent_nonce BLOB PRIMARY KEY REFERENCES development_bulk_operations(parent_nonce),
        confirmed_filetime INTEGER NOT NULL CHECK(typeof(confirmed_filetime)='integer' AND confirmed_filetime>0));
      CREATE TRIGGER development_bulk_confirmation_valid BEFORE INSERT ON development_bulk_confirmations
       WHEN EXISTS(SELECT 1 FROM development_bulk_confirmations WHERE parent_nonce=NEW.parent_nonce)
         OR NOT EXISTS(SELECT 1 FROM development_bulk_operations p WHERE p.parent_nonce=NEW.parent_nonce
              AND NEW.confirmed_filetime>=p.effective_filetime
              AND p.chunk_count=(SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)
              AND p.total_lines=(SELECT sum(line_count) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce))
       BEGIN SELECT RAISE(ABORT,'bulk confirmation requires complete issuance'); END;
      CREATE TRIGGER development_bulk_confirmation_revision AFTER INSERT ON development_bulk_confirmations
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=(SELECT character_id FROM development_bulk_operations WHERE parent_nonce=NEW.parent_nonce); END;
      CREATE TRIGGER development_bulk_parent_no_replace BEFORE INSERT ON development_bulk_operations
       WHEN EXISTS(SELECT 1 FROM development_bulk_operations WHERE parent_nonce=NEW.parent_nonce)
       BEGIN SELECT RAISE(ABORT,'bulk operation cannot be replaced'); END;
      CREATE TRIGGER development_bulk_parent_one_pending BEFORE INSERT ON development_bulk_operations
       WHEN EXISTS(SELECT 1 FROM development_bulk_operations p WHERE p.character_id=NEW.character_id
            AND p.context_revision=NEW.context_revision
            AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)<p.chunk_count)
       BEGIN SELECT RAISE(ABORT,'character already has pending bulk issuance'); END;
      CREATE TRIGGER development_bulk_chunk_sequence BEFORE INSERT ON development_bulk_chunks
       WHEN EXISTS(SELECT 1 FROM development_bulk_chunks WHERE child_nonce=NEW.child_nonce)
         OR NEW.chunk_index<>(SELECT count(*) FROM development_bulk_chunks WHERE parent_nonce=NEW.parent_nonce)
         OR NEW.first_ordinal<>coalesce((SELECT sum(line_count) FROM development_bulk_chunks WHERE parent_nonce=NEW.parent_nonce),0)
         OR NOT EXISTS(SELECT 1 FROM development_bulk_operations p JOIN development_command_receipts c ON c.server_nonce=NEW.child_nonce
              WHERE p.parent_nonce=NEW.parent_nonce AND c.account_id=p.account_id AND c.character_id=p.character_id
                AND c.context_revision=p.context_revision AND c.catalog_generation=p.catalog_generation
                AND c.catalog_manifest_sha256=p.catalog_manifest_sha256 AND c.effective_filetime=p.effective_filetime
                AND NEW.line_count=min(32,p.total_lines-NEW.first_ordinal))
         OR NEW.line_count<>(SELECT count(*) FROM development_item_grants WHERE server_nonce=NEW.child_nonce)
       BEGIN SELECT RAISE(ABORT,'bulk progress does not match issuance'); END;
      CREATE TRIGGER development_bulk_parent_revision AFTER INSERT ON development_bulk_operations
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER development_bulk_chunk_revision AFTER INSERT ON development_bulk_chunks
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=(SELECT character_id FROM development_bulk_operations WHERE parent_nonce=NEW.parent_nonce); END;
    "#)?;
    for table in [
        "development_bulk_operations",
        "development_bulk_chunks",
        "development_bulk_confirmations",
    ] {
        for action in ["UPDATE", "DELETE"] {
            tx.execute_batch(&format!("CREATE TRIGGER {table}_immutable_{action} BEFORE {action} ON {table} BEGIN SELECT RAISE(ABORT,'bulk issuance journal is immutable'); END;"))?;
        }
    }
    Ok(())
}

impl Storage {
    /// Adopt an exact incomplete plan after a timeout/reconnect. Different work
    /// cannot silently overlap a partly committed grant in the same context.
    /// Hashing the full item plan has already happened outside this writer turn.
    pub fn adopt_or_resume_development_bulk(
        &self,
        mut plan: PreparedBulkGrant,
        repeat_completed: bool,
    ) -> CommandResult<Arc<PreparedBulkGrant>> {
        self.call(move|conn|Ok((||->CommandResult<_> {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            validate_context(&tx,&plan.command)?;
            let mut candidates=Vec::new();
            {
                let mut query=tx.prepare_cached("SELECT p.parent_nonce,p.fingerprint,p.resume_fingerprint,p.effective_filetime FROM development_bulk_operations p WHERE p.character_id=?1 AND p.context_revision=?2 AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)<p.chunk_count LIMIT 2")?;
                let mut rows=query.query(params![id(plan.command.character_id)?,id(plan.command.expected_context_revision)?])?;
                while let Some(row)=rows.next()? {candidates.push((row.get::<_,Vec<u8>>(0)?,row.get::<_,Vec<u8>>(1)?,row.get::<_,Vec<u8>>(2)?,row.get::<_,i64>(3)?));}
            }
            if candidates.len()>1 {return Err(Error::Integrity("multiple pending bulk operations".into()).into());}
            if candidates.is_empty() && !repeat_completed {
                let old=tx.prepare_cached("SELECT p.parent_nonce,p.fingerprint,p.resume_fingerprint,p.effective_filetime FROM development_bulk_operations p WHERE p.character_id=?1 AND p.context_revision=?2 AND p.resume_fingerprint=?3 AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)=p.chunk_count ORDER BY p.effective_filetime DESC,p.rowid DESC LIMIT 1")?.query_row(params![id(plan.command.character_id)?,id(plan.command.expected_context_revision)?,plan.resume_fingerprint.as_slice()],|row|Ok((row.get::<_,Vec<u8>>(0)?,row.get::<_,Vec<u8>>(1)?,row.get::<_,Vec<u8>>(2)?,row.get::<_,i64>(3)?))).optional()?;
                if let Some(old)=old {candidates.push(old);plan.reused_completed=true;}
            }
            if let Some((nonce,fingerprint,semantic,effective))=candidates.pop() {
                if semantic!=plan.resume_fingerprint {return Err(Error::Conflict("a different bulk grant is still pending").into());}
                let nonce:[u8;16]=nonce.try_into().map_err(|_|Error::Integrity("invalid bulk parent identity".into()))?;
                let effective=u64::try_from(effective).map_err(|_|Error::Integrity("invalid bulk parent time".into()))?;
                let expected=plan_fingerprint(&plan.resume_fingerprint,effective);
                if nonce==[0;16] || effective==0 || fingerprint!=expected {return Err(Error::Integrity("pending bulk fingerprint mismatch".into()).into());}
                plan.command.server_nonce=nonce;plan.command.effective_filetime=effective;plan.fingerprint=expected;
            }
            tx.commit()?;Ok(Arc::new(plan))
        })()))?
    }
    /// Records operation confirmation after the caller's required writes. This
    /// is not a client-read/application acknowledgement and never controls the
    /// default package deduplication, which also reuses SQL-complete operations.
    pub fn finish_development_bulk(&self, plan: Arc<PreparedBulkGrant>) -> CommandResult<()> {
        let now = crucysian_domain::clock::filetime_now()
            .map_err(|_| Error::Invalid("bulk confirmation clock"))?;
        self.call(move|conn|Ok((||->CommandResult<()> {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            validate_context(&tx,&plan.command)?;
            let fingerprint:Option<Vec<u8>>=tx.prepare_cached("SELECT fingerprint FROM development_bulk_operations WHERE parent_nonce=?1")?.query_row([plan.command.server_nonce.as_slice()],|row|row.get(0)).optional()?;
            if fingerprint.as_deref()!=Some(plan.fingerprint.as_slice()) {return Err(Error::Conflict("bulk confirmation plan mismatch").into());}
            let (chunks,lines):(i64,i64)=tx.prepare_cached("SELECT count(*),coalesce(sum(line_count),0) FROM development_bulk_chunks WHERE parent_nonce=?1")?.query_row([plan.command.server_nonce.as_slice()],|row|Ok((row.get(0)?,row.get(1)?)))?;
            if chunks!=i64::from(plan.chunks) || lines!=i64::from(plan.total_lines) {return Err(Error::Conflict("bulk issuance is incomplete").into());}
            let confirmed:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM development_bulk_confirmations WHERE parent_nonce=?1)")?.query_row([plan.command.server_nonce.as_slice()],|row|row.get(0))?;
            if !confirmed {
                if now<plan.command.effective_filetime {return Err(Error::Invalid("bulk confirmation predates operation").into());}
                tx.prepare_cached("INSERT INTO development_bulk_confirmations VALUES(?1,?2)")?.execute(params![plan.command.server_nonce.as_slice(),id(now)?])?;
            }
            tx.commit()?;Ok(())
        })()))?
    }
    /// One bounded writer turn. `prepare` reserves a hidden real notification;
    /// its token commits only after this method succeeds. Never loop here.
    pub fn execute_development_bulk_chunk<P, F>(
        &self,
        plan: Arc<PreparedBulkGrant>,
        chunk: u32,
        prepare: F,
    ) -> CommandResult<BulkDevelopmentExecution<P>>
    where
        P: Send + 'static,
        F: FnOnce(&DevelopmentReceipt) -> CommandResult<P> + Send + 'static,
    {
        let child = plan.child(chunk)?;
        self.call(move |conn| Ok(execute_chunk(conn, &plan, chunk, child, prepare)))?
    }
}

fn execute_chunk<P, F>(
    conn: &mut Connection,
    plan: &PreparedBulkGrant,
    chunk: u32,
    child: DevelopmentCommand,
    prepare: F,
) -> CommandResult<BulkDevelopmentExecution<P>>
where
    F: FnOnce(&DevelopmentReceipt) -> CommandResult<P>,
{
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let command = &plan.command;
    validate_context(&tx, command)?;
    let old: Option<Vec<u8>> = tx
        .prepare_cached("SELECT fingerprint FROM development_bulk_operations WHERE parent_nonce=?1")?.query_row([command.server_nonce.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(old) = old {
        if old != plan.fingerprint {
            return Err(Error::Conflict("bulk operation reused with different plan").into());
        }
    } else {
        if chunk != 0 {
            return Err(Error::Conflict("bulk operation must start at first chunk").into());
        }
        let pending:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM development_bulk_operations p WHERE p.character_id=?1 AND p.context_revision=?2 AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)<p.chunk_count)")?.query_row(params![id(command.character_id)?,id(command.expected_context_revision)?],|r|r.get(0))?;
        if pending {
            return Err(Error::Conflict("character already has pending bulk issuance").into());
        }
        tx.prepare_cached("INSERT INTO development_bulk_operations VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,1)")?.execute(params![
                command.server_nonce.as_slice(),
                plan.fingerprint.as_slice(),
                plan.resume_fingerprint.as_slice(),
                id(command.account_id)?,
                id(command.character_id)?,
                id(command.expected_context_revision)?,
                id(command.catalog_generation)?,
                command.catalog_manifest_sha256.as_slice(),
                id(command.effective_filetime)?,
                plan.total_lines,
                plan.chunks
            ],
        )?;
    }
    execute_validated_chunk(tx, plan, chunk, child, prepare)
}

fn validate_context(tx: &Transaction<'_>, command: &DevelopmentCommand) -> CommandResult<()> {
    let profile = characters::snapshot_in_transaction(
        tx,
        id(command.account_id)?,
        id(command.character_id)?,
    )?;
    if profile.delete_prepare_time.is_some_and(|time| time > 0)
        || profile.context_revision != command.expected_context_revision
        || profile.catalog_generation != command.catalog_generation
        || profile.catalog_manifest_sha256 != command.catalog_manifest_sha256
    {
        return Err(Error::Conflict("bulk issuance context or publication changed").into());
    }
    // Check even on receipt replay: an old plan cannot bypass a source cutover.
    let actual: Option<(i64, String)> = tx
        .prepare_cached("SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let hash = command
        .catalog_manifest_sha256
        .iter()
        .map(|n| format!("{n:02x}"))
        .collect::<String>();
    if actual != Some((id(command.catalog_generation)?, hash)) {
        return Err(Error::Conflict("bulk issuance source publication changed").into());
    }
    Ok(())
}
fn execute_validated_chunk<P, F>(
    tx: Transaction<'_>,
    plan: &PreparedBulkGrant,
    chunk: u32,
    child: DevelopmentCommand,
    prepare: F,
) -> CommandResult<BulkDevelopmentExecution<P>>
where
    F: FnOnce(&DevelopmentReceipt) -> CommandResult<P>,
{
    let command = &plan.command;
    let (completed_chunks,completed_lines):(i64,i64)=tx.prepare_cached("SELECT count(*),coalesce(sum(line_count),0) FROM development_bulk_chunks WHERE parent_nonce=?1")?.query_row([command.server_nonce.as_slice()],|r|Ok((r.get(0)?,r.get(1)?)))?;
    if i64::from(chunk) > completed_chunks {
        return Err(Error::Conflict("bulk chunk would skip earlier work").into());
    }
    let replay = i64::from(chunk) < completed_chunks;
    let child_nonce = child.server_nonce;
    let line_count = match &child.kind {
        CommandKind::GrantItems { items } => items.len() as u32,
        _ => unreachable!(),
    };
    if replay {
        let recorded:Vec<u8>=tx.prepare_cached("SELECT child_nonce FROM development_bulk_chunks WHERE parent_nonce=?1 AND chunk_index=?2")?.query_row(params![command.server_nonce.as_slice(),chunk],|r|r.get(0))?;
        if recorded != child_nonce {
            return Err(Error::Integrity("bulk child receipt identity mismatch".into()).into());
        }
    }
    let execution = execute_in_transaction(&tx, child, prepare)?;
    if replay != execution.receipt.replayed {
        return Err(CommandError::Storage(Error::Integrity(
            "bulk progress/child receipt mismatch".into(),
        )));
    }
    if !replay {
        tx.prepare_cached("INSERT INTO development_bulk_chunks VALUES(?1,?2,?3,?4,?5)")?.execute(params![
                command.server_nonce.as_slice(),
                chunk,
                chunk * CHUNK_LINES as u32,
                line_count,
                child_nonce.as_slice()
            ],
        )?;
    }
    let next_chunk = u32::try_from(completed_chunks)
        .map_err(|_| Error::Integrity("bulk progress overflow".into()))?
        + u32::from(!replay);
    let completed_lines = u32::try_from(completed_lines)
        .map_err(|_| Error::Integrity("bulk progress overflow".into()))?
        + if replay { 0 } else { line_count };
    if next_chunk > plan.chunks
        || completed_lines > plan.total_lines
        || (next_chunk == plan.chunks) != (completed_lines == plan.total_lines)
    {
        return Err(Error::Integrity("bulk progress is inconsistent".into()).into());
    }
    tx.commit()?;
    Ok(BulkDevelopmentExecution {
        execution,
        total_lines: plan.total_lines,
        completed_lines,
        next_chunk,
        complete: next_chunk == plan.chunks,
    })
}
