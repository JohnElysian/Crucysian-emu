//! Actual account origin and explicit local entitlement policy.
//! Legacy accounts remain unknown until an evidence-backed import supplies them.
use super::{Error, Result, Storage, id};
use rusqlite::{OptionalExtension, Transaction, params};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountProfile {
    pub account_id: u64,
    pub created_filetime: u64,
    pub account_key: u64,
    pub user_type: i32,
    pub expires_filetime: Option<u64>,
}

pub const USER_TYPE_PAID: i32 = 21;
pub const USER_TYPE_TRIAL: i32 = 23;
pub const FILETIME_DAY: u64 = crucysian_domain::clock::FILETIME_DAY;
pub const DEFAULT_DEVELOPMENT_PAID_DAYS: u32 = 3650;
pub const DEFAULT_TRIAL_DAYS: u32 = 14;
pub const MAX_ENTITLEMENT_DAYS: u32 = 36_500;

/// Explicit creation policy; never applied to an already existing account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewAccountPolicy {
    /// Compatibility for callers that explicitly create a nonexpiring local account.
    LocalNonexpiring,
    PaidDays(u32),
    TrialDays(u32),
}
impl NewAccountPolicy {
    pub fn validate(self) -> Result<()> {
        match self {
            Self::LocalNonexpiring => Ok(()),
            Self::PaidDays(days) | Self::TrialDays(days)
                if (1..=MAX_ENTITLEMENT_DAYS).contains(&days) =>
            {
                Ok(())
            }
            _ => Err(Error::Invalid("invalid account entitlement duration")),
        }
    }
    fn apply(self, created: u64) -> Result<(i32, Option<i64>)> {
        self.validate()?;
        let (kind, days) = match self {
            Self::LocalNonexpiring => return Ok((USER_TYPE_PAID, None)),
            Self::PaidDays(d) => (USER_TYPE_PAID, d),
            Self::TrialDays(d) => (USER_TYPE_TRIAL, d),
        };
        let expires = created
            .checked_add(
                u64::from(days)
                    .checked_mul(FILETIME_DAY)
                    .ok_or(Error::Invalid("account expiry overflow"))?,
            )
            .and_then(|v| i64::try_from(v).ok())
            .ok_or(Error::Invalid("account expiry overflow"))?;
        Ok((kind, Some(expires)))
    }
}
impl AccountProfile {
    pub fn expired_at(&self, now_filetime: u64) -> bool {
        self.expires_filetime
            .is_some_and(|expiry| expiry <= now_filetime)
    }
    /// Unrestricted is explicit effective session policy; this does not mutate
    /// the stored type or assert an external payment occurred.
    pub fn effective_user_type(&self, enforce_crucible_rules: bool) -> i32 {
        if enforce_crucible_rules {
            self.user_type
        } else {
            USER_TYPE_PAID
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionAction {
    Paid,
    Trial,
    Expire,
}
#[derive(Debug, Clone)]
pub struct SubscriptionChange {
    pub operation: String,
    pub actor_account_id: u64,
    pub account_id: u64,
    pub action: SubscriptionAction,
    /// Zero for Expire, otherwise the desired number of days from `at_filetime`.
    pub days: u32,
    pub at_filetime: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionReceipt {
    pub account_id: u64,
    pub user_type: i32,
    pub expires_filetime: Option<u64>,
    pub applied_filetime: u64,
}

/// This audit table supplements the existing profile; it is not a second state authority.
pub(super) fn migrate_subscription(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE account_subscription_events(
        account_id INTEGER NOT NULL REFERENCES account_profiles(account_id),
        operation TEXT NOT NULL CHECK(length(operation) BETWEEN 1 AND 64),
        actor_account_id INTEGER NOT NULL REFERENCES accounts(id),
        action INTEGER NOT NULL CHECK(action IN (1,2,3)),
        days INTEGER NOT NULL CHECK(days BETWEEN 0 AND 36500),
        before_user_type INTEGER NOT NULL,
        before_expires_filetime INTEGER,
        after_user_type INTEGER NOT NULL,
        after_expires_filetime INTEGER,
        applied_filetime INTEGER NOT NULL CHECK(applied_filetime>0),
        PRIMARY KEY(account_id,operation)
      );
      CREATE TRIGGER account_subscription_events_no_update BEFORE UPDATE ON account_subscription_events
        BEGIN SELECT RAISE(ABORT,'subscription audit is immutable'); END;
      CREATE TRIGGER account_subscription_events_no_delete BEFORE DELETE ON account_subscription_events
        BEGIN SELECT RAISE(ABORT,'subscription audit is immutable'); END;
      CREATE TRIGGER account_subscription_events_no_replace BEFORE INSERT ON account_subscription_events
        WHEN EXISTS(SELECT 1 FROM account_subscription_events WHERE account_id=NEW.account_id AND operation=NEW.operation)
        BEGIN SELECT RAISE(ABORT,'subscription audit cannot be replaced'); END;
    "#)?;
    Ok(())
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
        CREATE TABLE account_profiles(
            account_id INTEGER PRIMARY KEY REFERENCES accounts(id),
            created_filetime INTEGER NOT NULL CHECK(typeof(created_filetime)='integer' AND created_filetime>0),
            account_key INTEGER NOT NULL UNIQUE CHECK(typeof(account_key)='integer' AND account_key>0),
            user_type INTEGER NOT NULL CHECK(typeof(user_type)='integer' AND user_type>0),
            expires_filetime INTEGER CHECK(expires_filetime IS NULL OR (typeof(expires_filetime)='integer' AND expires_filetime>0))
        );
        CREATE TRIGGER account_profile_no_replace BEFORE INSERT ON account_profiles
          WHEN EXISTS(SELECT 1 FROM account_profiles WHERE account_id=NEW.account_id OR account_key=NEW.account_key)
          BEGIN SELECT RAISE(ABORT,'account origin cannot be replaced'); END;
        CREATE TRIGGER account_profile_origin_immutable BEFORE UPDATE ON account_profiles
          WHEN NEW.account_id<>OLD.account_id OR NEW.account_key<>OLD.account_key OR NEW.created_filetime<>OLD.created_filetime
          BEGIN SELECT RAISE(ABORT,'account origin is immutable'); END;
        CREATE TRIGGER account_profile_no_delete BEFORE DELETE ON account_profiles
          BEGIN SELECT RAISE(ABORT,'account origin cannot be deleted'); END;
        CREATE TRIGGER account_profile_account_no_delete BEFORE DELETE ON accounts
          WHEN EXISTS(SELECT 1 FROM account_profiles WHERE account_id=OLD.id)
          BEGIN SELECT RAISE(ABORT,'account owns origin facts'); END;
        CREATE TRIGGER account_profile_entitlement_update AFTER UPDATE OF user_type,expires_filetime ON account_profiles
          WHEN NEW.user_type<>OLD.user_type OR NEW.expires_filetime IS NOT OLD.expires_filetime
          BEGIN UPDATE character_runtime SET data_revision=data_revision+1
            WHERE character_id IN (SELECT id FROM characters WHERE account_id=OLD.account_id); END;
    "#)?;
    Ok(())
}

/// Only a genuinely new account's creation transaction may call this initializer.
/// Type 21/nonexpiring access is local-server policy, not a claim of CCP billing.
#[cfg(test)]
pub(super) fn initialize_new(tx: &Transaction<'_>, account: i64) -> Result<()> {
    initialize_new_with_policy(tx, account, NewAccountPolicy::LocalNonexpiring)
}

pub(super) fn initialize_new_with_policy(
    tx: &Transaction<'_>,
    account: i64,
    policy: NewAccountPolicy,
) -> Result<()> {
    let created = crucysian_domain::clock::filetime_now()
        .map_err(|_| Error::Invalid("account creation clock unavailable"))?;
    let mut bytes = [0u8; 8];
    for _ in 0..16 {
        getrandom::fill(&mut bytes)
            .map_err(|_| Error::Invalid("account key randomness unavailable"))?;
        let key = i64::from_le_bytes(bytes) & i64::MAX;
        if key == 0 {
            continue;
        }
        let exists: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM account_profiles WHERE account_key=?1)")?.query_row([key],
            |row| row.get(0),
        )?;
        if exists {
            continue;
        }
        let (user_type, expires) = policy.apply(created)?;
        tx.prepare_cached("INSERT INTO account_profiles(account_id,created_filetime,account_key,user_type,expires_filetime) VALUES(?1,?2,?3,?4,?5)")?.execute(params![account,created as i64,key,user_type,expires])?;
        super::character_services::initialize_account(tx, account)?;
        super::redeem::initialize_new_account(tx, account, created as i64)?;
        return Ok(());
    }
    Err(Error::Conflict("account key allocation exhausted"))
}

pub(super) fn read(tx: &Transaction<'_>, account: i64) -> Result<AccountProfile> {
    let value: Option<(i64,i64,i32,Option<i64>)> = tx.prepare_cached("SELECT created_filetime,account_key,user_type,expires_filetime FROM account_profiles WHERE account_id=?1")?.query_row([account], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).optional()?;
    let (created, key, user_type, expires) = value.ok_or(Error::IncompleteAccountProfile)?;
    if created <= 0 || key <= 0 || user_type <= 0 || expires.is_some_and(|value| value <= 0) {
        return Err(Error::Integrity("invalid account profile".into()));
    }
    Ok(AccountProfile {
        account_id: account as u64,
        created_filetime: created as u64,
        account_key: key as u64,
        user_type,
        expires_filetime: expires.map(|value| value as u64),
    })
}

impl Storage {
    /// Apply one explicit administrative change and its immutable audit record
    /// in a single transaction. Exact operation retries return the prior receipt.
    pub fn change_subscription(&self, change: SubscriptionChange) -> Result<SubscriptionReceipt> {
        self.change_subscription_inner(change, None)
    }

    /// Change entitlement and settle/pause a running queue atomically. The
    /// supplied rules and simulation clock must be the active host's authorities.
    pub fn change_subscription_with_skills(
        &self,
        change: SubscriptionChange,
        rules: Arc<crucysian_domain::skills::SkillRules>,
        sim_time: i64,
    ) -> Result<SubscriptionReceipt> {
        if sim_time <= 0 {
            return Err(Error::Invalid("invalid subscription simulation time"));
        }
        let evaluator = self.dogma_transition_evaluator()?;
        self.change_subscription_inner(change, Some((rules, sim_time, evaluator)))
    }
    fn change_subscription_inner(
        &self,
        change: SubscriptionChange,
        skill_context: Option<(
            Arc<crucysian_domain::skills::SkillRules>,
            i64,
            Option<Arc<dyn super::dogma::DogmaTransitionEvaluator>>,
        )>,
    ) -> Result<SubscriptionReceipt> {
        if change.operation.is_empty()
            || change.operation.len() > 64
            || !change
                .operation
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::Invalid("invalid subscription operation ID"));
        }
        let action = match change.action {
            SubscriptionAction::Paid => 1i64,
            SubscriptionAction::Trial => 2,
            SubscriptionAction::Expire => 3,
        };
        if (action == 3 && change.days != 0)
            || (action != 3 && !(1..=MAX_ENTITLEMENT_DAYS).contains(&change.days))
        {
            return Err(Error::Invalid("invalid subscription change duration"));
        }
        let account = id(change.account_id)?;
        let actor = id(change.actor_account_id)?;
        let now = id(change.at_filetime)?;
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let prior:Option<(i64,i64,i64,i32,Option<i64>,i64)>=tx.prepare_cached("SELECT actor_account_id,action,days,after_user_type,after_expires_filetime,applied_filetime FROM account_subscription_events WHERE account_id=?1 AND operation=?2")?.query_row(params![account,change.operation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?;
            if let Some((old_actor,old_action,old_days,user_type,expires,applied))=prior {
                if old_actor!=actor || old_action!=action || old_days!=i64::from(change.days) {return Err(Error::Conflict("subscription operation retry differs"));}
                if user_type<=0 || expires.is_some_and(|v|v<=0) || applied<=0 {return Err(Error::Integrity("invalid subscription receipt".into()));}
                tx.commit()?;
                return Ok(SubscriptionReceipt{account_id:change.account_id,user_type,expires_filetime:expires.map(|v|v as u64),applied_filetime:applied as u64});
            }
            let profile=read(&tx,account)?;
            // Settle with the old entitlement and pause before updating it;
            // the compatibility API without a skill context must reject instead.
            let active:Option<i64>=tx.prepare_cached("SELECT character_id FROM active_skill_training WHERE account_id=?1")?.query_row([account],|r|r.get(0)).optional()?;
            let skill_transition=match (active,&skill_context) {
                (Some(character),Some((rules,sim,evaluator)))=>Some(super::skills::prepare_subscription_transition(&tx,change.account_id,character as u64,change.at_filetime,*sim,rules,evaluator.clone())?),
                (Some(_),None)=>return Err(crucysian_domain::skills::SkillRejection::AccountAlreadyTraining.into()),
                (None,_)=>None,
            };
            let (user_type,expires)=match change.action {
                SubscriptionAction::Paid=>NewAccountPolicy::PaidDays(change.days).apply(change.at_filetime)?,
                SubscriptionAction::Trial=>NewAccountPolicy::TrialDays(change.days).apply(change.at_filetime)?,
                SubscriptionAction::Expire=> (profile.user_type,Some(now.checked_sub(1).filter(|v|*v>0).ok_or(Error::Invalid("invalid expiration time"))?)),
            };
            tx.prepare_cached("UPDATE account_profiles SET user_type=?2,expires_filetime=?3 WHERE account_id=?1")?.execute(params![account,user_type,expires])?;
            tx.prepare_cached("INSERT INTO account_subscription_events VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)")?.execute(params![account,change.operation,actor,action,i64::from(change.days),profile.user_type,profile.expires_filetime.map(|v|v as i64),user_type,expires,now])?;
            if let Some(transition)=skill_transition {super::skills::finish_subscription_transition(&tx,transition)?;}
            tx.commit()?;
            Ok(SubscriptionReceipt{account_id:change.account_id,user_type,expires_filetime:expires.map(|v|v as u64),applied_filetime:change.at_filetime})
        })
    }

    pub fn account_profile(&self, account_id: u64) -> Result<AccountProfile> {
        let account = id(account_id)?;
        // Reads only: a reader, never the writer's queue (once per login).
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = read(&tx, account)?;
            tx.commit()?;
            Ok(profile)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_subscription_change_is_audited_and_idempotent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&dir.path().join("subscriptions.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            initialize_new(&tx, 1)?;
            tx.commit()?;
            Ok(())
        })?;
        let change = SubscriptionChange {
            operation: "upgrade-1".into(),
            actor_account_id: 1,
            account_id: 1,
            action: SubscriptionAction::Paid,
            days: 3650,
            at_filetime: 12345,
        };
        let first = db.change_subscription(change.clone())?;
        assert_eq!(first.expires_filetime, Some(12345 + 3650 * FILETIME_DAY));
        let mut retry = change.clone();
        retry.at_filetime += FILETIME_DAY;
        assert_eq!(db.change_subscription(retry)?, first);
        let mut altered = change;
        altered.days = 1;
        assert!(matches!(
            db.change_subscription(altered),
            Err(Error::Conflict(_))
        ));
        assert_eq!(
            db.account_profile(1)?.expires_filetime,
            first.expires_filetime
        );
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn renewing_expired_active_training_preserves_earned_progress_and_queue() -> Result<()> {
        use crate::skills::{QueueEntry, QueueUpdate, SkillRequest};
        use crucysian_domain::skills::{FILETIME_MINUTE, SkillRules};
        let dir = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&dir.path().join("renewal.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            initialize_new(&tx, 1)?;
            tx.commit()?;
            Ok(())
        })?;
        let character = db
            .create_character_transaction(crate::characters::tests::command(1, "Renewal Pilot", 1))?
            .character_id;
        let original = Arc::clone(crate::characters::tests::skill_manifest().rules());
        let rules = Arc::new(
            SkillRules::new(
                original.generation(),
                *original.manifest_sha256(),
                original
                    .type_ids()
                    .map(|ty| original.get(ty).unwrap().clone())
                    .collect(),
            )
            .unwrap()
            .with_trial_policy(Default::default())
            .unwrap(),
        );
        let request = |now| SkillRequest {
            account_id: 1,
            character_id: character,
            now_filetime: now,
            at_sim_time: now as i64,
            expected_context_revision: None,
        };
        let expiry = 1 + 10 * FILETIME_MINUTE;
        db.call(move |conn| {
            conn.prepare_cached("UPDATE account_profiles SET expires_filetime=?1 WHERE account_id=1")?.execute([expiry as i64],
            )?;
            Ok(())
        })?;
        let initial = db.skills_snapshot(request(1), Arc::clone(&rules))?;
        db.replace_skill_queue(
            QueueUpdate {
                request: request(1),
                expected_revision: initial.revision,
                queue: vec![QueueEntry {
                    type_id: 3300,
                    target_level: 2,
                }],
            },
            Arc::clone(&rules),
        )?;
        let now = expiry + 10 * FILETIME_MINUTE;
        db.change_subscription_with_skills(
            SubscriptionChange {
                operation: "renew".into(),
                actor_account_id: 1,
                account_id: 1,
                action: SubscriptionAction::Paid,
                days: 3650,
                at_filetime: now,
            },
            Arc::clone(&rules),
            now as i64,
        )?;
        let after = db.skills_snapshot(request(now), rules)?;
        assert_eq!(after.skills[0].skill_points, 550.0);
        assert!(after.training.is_none());
        assert_eq!(after.queue.len(), 1);
        db.shutdown()?;
        Ok(())
    }
}
