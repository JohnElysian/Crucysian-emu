//! Development account lookup and creation. Authentication policy belongs to the host.
use super::{Error, Result, Storage, name_keys::NameKind, nonempty, passwords, passwords::PepperKeyring};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

// Not a password hash: development-created identities require explicit credential
// enrollment before they can authenticate outside development mode.
pub(crate) const DEVELOPMENT_PASSWORD_MARKER: &str = "!crucysian-development-only";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: u64,
    pub username: String,
}

/// What a password login found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasswordLogin {
    /// The password matched.
    Valid(Account),
    /// A new account was created with this username and password.
    Registered(Account),
    /// An account without a password (made before passwords) took this one.
    Enrolled(Account),
    /// Wrong password.
    Refused,
}
/// Logins race one another for the same new name at most this often before giving up.
const LOGIN_ATTEMPTS: usize = 3;

/// Whether an account may connect. Only a GM changes it; an account with no
/// `account_access` row is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountAccess {
    Active,
    Inactive,
    Banned,
}
const ACCESS_INACTIVE: i64 = 1;
const ACCESS_BANNED: i64 = 2;
/// The longest reason a GM can record for an access change.
pub const MAX_ACCESS_REASON: usize = 255;

/// Insert a genuinely new account with the next free id.
fn insert_account(
    tx: &rusqlite::Transaction<'_>,
    username: &str,
    password_hash: &str,
    policy: super::account_profile::NewAccountPolicy,
) -> Result<i64> {
    // Explicit IDs also work with positive-ID triggers on migrated v1 databases.
    let last: Option<i64> = tx.prepare_cached("SELECT MAX(id) FROM accounts")?.query_row([], |r| r.get(0))?;
    let next = last
        .unwrap_or(0)
        .checked_add(1)
        .filter(|id| *id > 0)
        .ok_or(Error::Invalid("account ID space exhausted"))?;
    tx.prepare_cached("INSERT INTO accounts(id,username,password_hash) VALUES(?1,?2,?3)")?.execute(params![next, username, password_hash],
    )?;
    if !super::name_keys::claim(tx, super::name_keys::NameKind::Account, username, next)? {
        return Err(Error::Conflict("account name already exists"));
    }
    super::account_profile::initialize_new_with_policy(tx, next, policy)?;
    Ok(next)
}

impl Storage {
    /// Log in with a password. A new username registers with it; an account made
    /// before passwords takes it as its first. The memory-hard hashing runs on the
    /// caller's thread (the account workers), never on the writer.
    pub fn password_login(
        &self,
        username: String,
        password: &str,
        keyring: &PepperKeyring,
        new_account: super::account_profile::NewAccountPolicy,
    ) -> Result<PasswordLogin> {
        nonempty(&username)?;
        new_account.validate()?;
        if password.is_empty() {
            return Ok(PasswordLogin::Refused);
        }
        // Usernames are case-insensitive in every script, as the client treats them:
        // "Pilot" and "pilot" are one account, under its first spelling.
        let key = crucysian_domain::text::name_key(&username);
        for _ in 0..LOGIN_ATTEMPTS {
            let lookup = key.clone();
            let stored: Option<(i64, String, String)> = self.read(move |c| {
                Ok(c.prepare_cached("SELECT a.id,a.username,a.password_hash FROM name_keys k JOIN accounts a ON a.id=k.owner_id WHERE k.kind=?1 AND k.name_key=?2")?.query_row(params![NameKind::Account as i64, lookup],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?)
            })?;
            match stored {
                None => {
                    let hash = passwords::hash(keyring, &username, password)?;
                    let name = username.clone();
                    let created = self.call(move |c| {
                        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        if super::name_keys::owner(&tx, NameKind::Account, &name)?.is_some() {
                            return Ok(None);
                        }
                        let id = insert_account(&tx, &name, &hash, new_account)?;
                        tx.commit()?;
                        Ok(Some(id))
                    })?;
                    if let Some(id) = created {
                        return Ok(PasswordLogin::Registered(Account {
                            id: id as u64,
                            username: username.clone(),
                        }));
                    }
                    // Someone registered this name meanwhile: log in to it.
                }
                Some((id, name, current)) if current == DEVELOPMENT_PASSWORD_MARKER => {
                    let hash = passwords::hash(keyring, &name, password)?;
                    if self.replace_password_hash(id, current, hash)? {
                        return Ok(PasswordLogin::Enrolled(Account {
                            id: id as u64,
                            username: name,
                        }));
                    }
                }
                Some((id, name, current)) => {
                    return match passwords::verify(keyring, &name, &current, password) {
                        passwords::Verified::Invalid => Ok(PasswordLogin::Refused),
                        passwords::Verified::Valid { rehash } => {
                            if rehash {
                                // Best effort: a concurrent change keeps its own hash.
                                let renewed = passwords::hash(keyring, &name, password)?;
                                self.replace_password_hash(id, current, renewed)?;
                            }
                            Ok(PasswordLogin::Valid(Account {
                                id: id as u64,
                                username: name,
                            }))
                        }
                    };
                }
            }
        }
        Err(Error::Conflict("account changed during login"))
    }
    /// Accounts holding a password (not ones still waiting for their first).
    pub fn password_accounts(&self) -> Result<u64> {
        self.read(|c| {
            Ok(c.prepare_cached("SELECT count(*) FROM accounts WHERE password_hash<>?1")?.query_row([DEVELOPMENT_PASSWORD_MARKER],
                |r| r.get::<_, i64>(0),
            )? as u64)
        })
    }
    /// Wipe every password: each account sets its password again at its next login.
    /// Only for a lost pepper, on the operator's explicit request.
    pub fn reset_passwords(&self) -> Result<u64> {
        self.call(|c| {
            Ok(c.prepare_cached("UPDATE accounts SET password_hash=?1 WHERE password_hash<>?1")?.execute([DEVELOPMENT_PASSWORD_MARKER],
            )? as u64)
        })
    }
    /// Replace exactly the hash that was read; false when it changed meanwhile.
    fn replace_password_hash(&self, account: i64, current: String, next: String) -> Result<bool> {
        self.call(move |c| {
            Ok(c.prepare_cached("UPDATE accounts SET password_hash=?3 WHERE id=?1 AND password_hash=?2")?.execute(params![account, current, next],
            )? == 1)
        })
    }
    /// The roles an account holds; `None` for an ordinary player.
    pub fn account_roles(&self, account_id: u64) -> Result<Option<u64>> {
        let account = super::id(account_id)?;
        self.read(move |c| {
            Ok(c.prepare_cached("SELECT roles FROM account_roles WHERE account_id=?1")?.query_row([account],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map(|roles| roles as u64))
        })
    }
    /// Whether any account holds roles (a game master).
    pub fn has_game_master(&self) -> Result<bool> {
        self.read(|c| {
            Ok(c.prepare_cached("SELECT EXISTS(SELECT 1 FROM account_roles)")?.query_row([], |r| r.get(0))?)
        })
    }
    /// Give an account these roles only while no account holds any; true when it did.
    /// Racing logins cannot both win: the writer runs one at a time.
    pub fn claim_first_game_master(&self, account_id: u64, roles: u64) -> Result<bool> {
        let account = super::id(account_id)?;
        let roles = i64::try_from(roles)
            .ok()
            .filter(|roles| *roles > 0)
            .ok_or(Error::Invalid("game master roles"))?;
        self.call(move |c| {
            Ok(c.prepare_cached("INSERT INTO account_roles(account_id,roles) SELECT ?1,?2 WHERE NOT EXISTS(SELECT 1 FROM account_roles)")?.execute(params![account, roles])? == 1)
        })
    }
    pub fn account_access(&self, account_id: u64) -> Result<AccountAccess> {
        let account = super::id(account_id)?;
        self.read(move |c| {
            let access: Option<i64> = c
                .prepare_cached("SELECT access FROM account_access WHERE account_id=?1")?.query_row([account],
                    |r| r.get(0),
                )
                .optional()?;
            match access {
                None => Ok(AccountAccess::Active),
                Some(ACCESS_INACTIVE) => Ok(AccountAccess::Inactive),
                Some(ACCESS_BANNED) => Ok(AccountAccess::Banned),
                Some(_) => Err(Error::Integrity("unknown account access".into())),
            }
        })
    }

    /// A GM sets the access of the account with this exact username; returns its ID.
    pub fn set_account_access(
        &self,
        actor_account_id: u64,
        username: String,
        access: AccountAccess,
        reason: String,
        at_filetime: u64,
    ) -> Result<u64> {
        nonempty(&username)?;
        if reason.chars().count() > MAX_ACCESS_REASON {
            return Err(Error::Invalid("account access reason too long"));
        }
        let (actor, at) = (super::id(actor_account_id)?, super::id(at_filetime)?);
        self.call(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let account: i64 = tx
                .prepare_cached("SELECT owner_id FROM name_keys WHERE kind=?1 AND name_key=?2")?.query_row(params![NameKind::Account as i64, crucysian_domain::text::name_key(&username)],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or(Error::Conflict("no such account"))?;
            let code = match access {
                AccountAccess::Active => None,
                AccountAccess::Inactive => Some(ACCESS_INACTIVE),
                AccountAccess::Banned => Some(ACCESS_BANNED),
            };
            match code {
                None => {
                    tx.prepare_cached("DELETE FROM account_access WHERE account_id=?1")?.execute([account])?;
                }
                Some(code) => {
                    tx.prepare_cached("INSERT INTO account_access VALUES(?1,?2,?3,?4,?5) ON CONFLICT(account_id) DO UPDATE
                         SET access=excluded.access,reason=excluded.reason,changed_filetime=excluded.changed_filetime,actor_account_id=excluded.actor_account_id")?.execute(params![account, code, reason, at, actor],
                    )?;
                }
            }
            tx.commit()?;
            Ok(account as u64)
        })
    }

    /// The account answering to this username in any letter case or script. This
    /// does not authenticate.
    pub fn lookup_account(&self, username: String) -> Result<Option<Account>> {
        nonempty(&username)?;
        self.read(move |c| {
            Ok(c.prepare_cached("SELECT a.id,a.username FROM name_keys k JOIN accounts a ON a.id=k.owner_id WHERE k.kind=?1 AND k.name_key=?2")?.query_row(params![NameKind::Account as i64, crucysian_domain::text::name_key(&username)],
                |r| {
                    Ok(Account {
                        id: r.get::<_, i64>(0)? as u64,
                        username: r.get(1)?,
                    })
                },
            )
            .optional()?)
        })
    }

    /// Find or create a development account; the caller must enforce development-only access.
    ///
    /// This deliberately does not accept or retain a development password. Fresh
    /// development identities have disabled production credentials. Existing identities
    /// keep their credentials unchanged; the host owns the development-only bypass.
    pub fn lookup_or_create_development_account(&self, username: String) -> Result<Account> {
        self.lookup_or_create_development_account_with_paid_days(
            username,
            super::account_profile::DEFAULT_DEVELOPMENT_PAID_DAYS,
        )
    }

    pub fn lookup_or_create_development_account_with_paid_days(
        &self,
        username: String,
        paid_days: u32,
    ) -> Result<Account> {
        nonempty(&username)?;
        let policy = super::account_profile::NewAccountPolicy::PaidDays(paid_days);
        policy.validate()?;
        if let Some(account) = self.lookup_account(username.clone())? {
            return Ok(account);
        }
        self.call(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = tx
                .prepare_cached("SELECT a.id,a.username FROM name_keys k JOIN accounts a ON a.id=k.owner_id WHERE k.kind=?1 AND k.name_key=?2")?.query_row(params![NameKind::Account as i64, crucysian_domain::text::name_key(&username)],
                    |r| {
                        Ok(Account {
                            id: r.get::<_, i64>(0)? as u64,
                            username: r.get(1)?,
                        })
                    },
                )
                .optional()?;
            let account = if let Some(account) = existing {
                account
            } else {
                let next = insert_account(&tx, &username, DEVELOPMENT_PASSWORD_MARKER, policy)?;
                Account {
                    id: next as u64,
                    username,
                }
            };
            tx.commit()?;
            Ok(account)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, Barrier},
        thread,
    };

    #[test]
    fn concurrent_development_lookup_creates_one_account_and_survives_restart() -> Result<()> {
        let keyring = crate::PepperKeyring::generate()?;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("accounts.sqlite");
        let db = Storage::open(&path, 8)?;
        let barrier = Arc::new(Barrier::new(4));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let db = db.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    db.lookup_or_create_development_account("pilot".into())
                })
            })
            .collect();
        let accounts: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().expect("worker panicked"))
            .collect::<Result<_>>()?;
        assert!(accounts.iter().all(|a| a == &accounts[0] && a.id > 0));
        assert!(!db.verify_password("pilot".into(), "initial password".into(), &keyring)?);
        assert!(!db.verify_password("pilot".into(), "different".into(), &keyring)?);
        assert!(matches!(
            db.lookup_or_create_development_account("".into()),
            Err(Error::Invalid(_))
        ));
        db.shutdown()?;
        let db = Storage::open(&path, 4)?;
        let again = db.lookup_or_create_development_account("pilot".into())?;
        assert_eq!(again, accounts[0]);
        assert_eq!(db.lookup_account("pilot".into())?, Some(again.clone()));
        // One account answers to its name in any letter case.
        assert_eq!(db.lookup_account("PILOT".into())?, Some(again.clone()));
        assert_eq!(db.lookup_or_create_development_account("Pilot".into())?, again);
        assert!(!db.verify_password("pilot".into(), "initial password".into(), &keyring)?);
        assert!(!db.verify_password("pilot".into(), "different".into(), &keyring)?);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn password_logins_register_enroll_refuse_and_rehash() -> Result<()> {
        use crate::account_profile::NewAccountPolicy;
        let dir = tempfile::tempdir()?;
        let db = Storage::open(dir.path().join("accounts.sqlite"), 2)?;
        let keyring = crate::PepperKeyring::generate()?;
        let trial = NewAccountPolicy::TrialDays(14);
        // A new name registers with its first password; only that password works after.
        let PasswordLogin::Registered(pilot) = db.password_login("pilot".into(), "test1", &keyring, trial)? else {
            panic!("expected registration")
        };
        assert_eq!(db.password_login("pilot".into(), "test1", &keyring, trial)?, PasswordLogin::Valid(pilot.clone()));
        assert_eq!(db.password_login("pilot".into(), "wrong", &keyring, trial)?, PasswordLogin::Refused);
        assert_eq!(db.password_login("pilot".into(), "", &keyring, trial)?, PasswordLogin::Refused);
        // One account per name in any letter case or script, under its first spelling.
        assert_eq!(db.password_login("PILOT".into(), "test1", &keyring, trial)?, PasswordLogin::Valid(pilot.clone()));
        let PasswordLogin::Registered(ivan) = db.password_login("Иван".into(), "пароль", &keyring, trial)? else {
            panic!("expected registration")
        };
        assert_eq!(db.password_login("иван".into(), "пароль", &keyring, trial)?, PasswordLogin::Valid(ivan.clone()));
        assert_eq!(db.password_login("ИВАН".into(), "wrong", &keyring, trial)?, PasswordLogin::Refused);
        assert_eq!(ivan.username, "Иван");
        // An account from before passwords takes its first password.
        let old = db.lookup_or_create_development_account("veteran".into())?;
        assert_eq!(db.password_login("veteran".into(), "test1", &keyring, trial)?, PasswordLogin::Enrolled(old.clone()));
        assert_eq!(db.password_login("veteran".into(), "other", &keyring, trial)?, PasswordLogin::Refused);
        // The stored hash is peppered, so a copied database is useless without the pepper.
        let other = crate::PepperKeyring::generate()?;
        assert_eq!(db.password_login("veteran".into(), "test1", &other, trial)?, PasswordLogin::Refused);
        // A rotated pepper still logs in, and the hash moves to the new key.
        let mut json: serde_json::Value = serde_json::from_str(&keyring.to_json())?;
        let fresh: serde_json::Value = serde_json::from_str(&other.to_json())?;
        json["keys"]["k2"] = fresh["keys"]["k1"].clone();
        json["active"] = "k2".into();
        let rotated = crate::PepperKeyring::from_json(&json.to_string())?;
        assert_eq!(db.password_login("veteran".into(), "test1", &rotated, trial)?, PasswordLogin::Valid(old.clone()));
        // The hash now names the new key: the rotated keyring logs in, the old key alone does not.
        assert_eq!(db.password_login("veteran".into(), "test1", &rotated, trial)?, PasswordLogin::Valid(old));
        assert_eq!(db.password_login("veteran".into(), "test1", &keyring, trial)?, PasswordLogin::Refused);
        assert_eq!(db.account_roles(pilot.id)?, None);
        // Only the first claim on a universe without a game master wins.
        assert!(!db.has_game_master()?);
        assert!(db.claim_first_game_master(ivan.id, 7)?);
        assert!(!db.claim_first_game_master(pilot.id, 7)?);
        assert!(db.has_game_master()?);
        assert_eq!((db.account_roles(ivan.id)?, db.account_roles(pilot.id)?), (Some(7), None));
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn development_lookup_preserves_existing_production_credentials() -> Result<()> {
        let keyring = crate::PepperKeyring::generate()?;
        let dir = tempfile::tempdir()?;
        let db = Storage::open(dir.path().join("accounts.sqlite"), 2)?;
        db.create_account(1, "pilot".into(), "original".into(), &keyring)?;
        let account = db.lookup_or_create_development_account("pilot".into())?;
        assert_eq!(account.id, 1);
        assert!(db.verify_password("pilot".into(), "original".into(), &keyring)?);
        assert!(!db.verify_password("pilot".into(), "different".into(), &keyring)?);
        db.lookup_or_create_development_account("development".into())?;
        assert!(!db.verify_password("development".into(), "".into(), &keyring)?);
        assert!(matches!(
            db.create_account(2, "other".into(), "".into(), &keyring),
            Err(Error::Invalid(_))
        ));
        db.shutdown()
    }

}
