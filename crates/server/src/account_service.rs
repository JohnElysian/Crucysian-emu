//! Bounded account identity decisions; no game session, role, or ACK creation.
use crate::gps::{AccountRequest, PasswordEvidence};
use anyhow::{Result, anyhow, ensure};
use crucysian_storage::{
    PepperKeyring, Storage,
    accounts::{Account, PasswordLogin},
};
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
};
use tokio::sync::oneshot;
use zeroize::Zeroizing;

/// Authentication denials are `Ok(None)`; operational failures remain distinct.
#[derive(Debug)]
pub enum AccountError {
    /// A new account name the client cannot send (`text::cp1252_encodable`).
    UnusableUsername,
    Busy,
    Stopped,
    WorkerFailed,
    Storage(crucysian_storage::Error),
}
impl std::fmt::Display for AccountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnusableUsername => f.write_str("username the client cannot send"),
            Self::Busy => f.write_str("account worker queue full"),
            Self::Stopped => f.write_str("account service stopped"),
            Self::WorkerFailed => f.write_str("account worker failed"),
            Self::Storage(e) => write!(f, "account storage: {e}"),
        }
    }
}
impl std::error::Error for AccountError {}
impl From<crucysian_storage::Error> for AccountError {
    fn from(e: crucysian_storage::Error) -> Self {
        Self::Storage(e)
    }
}
pub type AccountDecision = std::result::Result<Option<Account>, AccountError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountPolicy {
    Development,
    Password,
}
#[derive(Clone, Copy, Debug)]
pub struct AccountLimits {
    pub workers: usize,
    pub queue_capacity: usize,
}
impl AccountLimits {
    /// `[limits] password_workers` and `password_queue`: by default a password
    /// check per core at once (Argon2id is CPU work), and room in line for every
    /// player the server admits, so a call to arms queues instead of being refused.
    pub fn from_config(limits: &crucysian_tools::ServerLimits, sessions: usize) -> Self {
        Self {
            workers: limits.password_workers(),
            queue_capacity: limits.password_queue_for(sessions),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubscriptionPolicy {
    pub enforce_crucible_rules: bool,
    pub development_paid_days: u32,
    /// Game time a password account receives when its first login registers it.
    pub normal_trial_days: u32,
}
impl Default for SubscriptionPolicy {
    fn default() -> Self {
        // Existing isolated account-service users do not install profiles;
        // configured native composition supplies the explicit enforcement mode.
        Self {
            enforce_crucible_rules: false,
            development_paid_days:
                crucysian_storage::account_profile::DEFAULT_DEVELOPMENT_PAID_DAYS,
            normal_trial_days: DEFAULT_NORMAL_TRIAL_DAYS,
        }
    }
}

/// Trial days for a registered account when the configuration names none.
const DEFAULT_NORMAL_TRIAL_DAYS: u32 = 14;

enum Operation {
    Development {
        username: String,
        paid_days: u32,
    },
    Password {
        username: String,
        password: Zeroizing<String>,
        keyring: Arc<PepperKeyring>,
        trial_days: u32,
    },
    #[cfg(test)]
    Hold {
        ready: oneshot::Sender<()>,
        release: mpsc::Receiver<()>,
    },
}
struct Job {
    operation: Operation,
    result: oneshot::Sender<AccountDecision>,
}
type Admission = Arc<Mutex<Option<SyncSender<Job>>>>;

/// Cloneable nonblocking admission handle. Full queues reject immediately;
/// callers may retry or reject the connection rather than growing a backlog.
#[derive(Clone)]
pub struct AccountHandle {
    admission: Admission,
    policy: AccountPolicy,
    storage: Storage,
    subscription: SubscriptionPolicy,
    /// The password peppers (password policy only).
    keyring: Option<Arc<PepperKeyring>>,
    /// Set while the next password login should become the universe's first game
    /// master (`[accounts] first_login_game_master` and no GM yet).
    first_game_master: Arc<AtomicBool>,
}
/// Owns a fixed worker pool and its shutdown lifecycle. The owner should await
/// `shutdown` before stopping storage. Drop closes admission without joining.
pub struct AccountService {
    handle: AccountHandle,
    workers: Vec<JoinHandle<()>>,
}

fn valid_username(name: &str) -> bool {
    !name.is_empty() && name.len() <= 1024 && !name.as_bytes().contains(&0)
}
/// A new account needs a name the client can send in its web requests; an existing
/// account keeps the name it has.
fn new_name_usable(storage: &Storage, username: &str) -> std::result::Result<(), AccountError> {
    if crucysian_domain::text::cp1252_encodable(username)
        || storage.lookup_account(username.to_owned())?.is_some()
    {
        Ok(())
    } else {
        Err(AccountError::UnusableUsername)
    }
}
/// The first password login on a universe without a game master takes the full GM
/// roles, once; every later login sees the flag down and pays nothing.
fn claim_first_game_master(
    storage: &Storage,
    open: &AtomicBool,
    account: &Account,
) -> std::result::Result<(), AccountError> {
    if open.load(Ordering::Acquire) {
        let roles = crucysian_domain::roles::development_game_master().bits();
        if storage.claim_first_game_master(account.id, roles)? {
            eprintln!(
                "accounts: {} (account {}) is this universe's first game master",
                account.username, account.id
            );
        }
        open.store(false, Ordering::Release);
    }
    Ok(())
}
fn execute(storage: &Storage, first_game_master: &AtomicBool, operation: Operation) -> AccountDecision {
    match operation {
        Operation::Development {
            username,
            paid_days,
        } => Ok(Some({
            new_name_usable(storage, &username)?;
            storage.lookup_or_create_development_account_with_paid_days(username, paid_days)?
        })),
        Operation::Password {
            username,
            password,
            keyring,
            trial_days,
        } => Ok({
            new_name_usable(storage, &username)?;
            match storage.password_login(
                username,
                &password,
                &keyring,
                crucysian_storage::account_profile::NewAccountPolicy::TrialDays(trial_days),
            )? {
                PasswordLogin::Valid(account)
                | PasswordLogin::Registered(account)
                | PasswordLogin::Enrolled(account) => {
                    claim_first_game_master(storage, first_game_master, &account)?;
                    Some(account)
                }
                PasswordLogin::Refused => None,
            }
        }),
        #[cfg(test)]
        Operation::Hold { ready, release } => {
            let _ = ready.send(());
            let _ = release.recv();
            Ok(None)
        }
    }
}
impl AccountService {
    /// Development mode is accepted only for a loopback listen address.
    /// Usernames are compared exactly and case-sensitively until a different
    /// target account policy has been proven.
    pub fn new(
        storage: Storage,
        policy: AccountPolicy,
        listen: SocketAddr,
        limits: AccountLimits,
    ) -> Result<Self> {
        // Accounts made here live no longer than the process: a fresh pepper suffices.
        let keyring = (policy == AccountPolicy::Password)
            .then(|| PepperKeyring::generate().map(Arc::new))
            .transpose()?;
        Self::new_with_subscription(
            storage,
            policy,
            listen,
            limits,
            SubscriptionPolicy::default(),
            keyring,
        )
    }

    pub fn new_with_subscription(
        storage: Storage,
        policy: AccountPolicy,
        listen: SocketAddr,
        limits: AccountLimits,
        subscription: SubscriptionPolicy,
        keyring: Option<Arc<PepperKeyring>>,
    ) -> Result<Self> {
        crucysian_storage::account_profile::NewAccountPolicy::PaidDays(
            subscription.development_paid_days,
        )
        .validate()?;
        crucysian_storage::account_profile::NewAccountPolicy::TrialDays(
            subscription.normal_trial_days,
        )
        .validate()?;
        ensure!(
            policy != AccountPolicy::Password || keyring.is_some(),
            "password accounts need the server's password pepper"
        );
        ensure!(
            policy != AccountPolicy::Development || listen.ip().is_loopback(),
            "development accounts require a loopback listener"
        );
        ensure!(
            limits.workers > 0,
            "invalid account worker count"
        );
        ensure!(
            limits.queue_capacity > 0,
            "invalid account queue capacity"
        );
        let (sender, receiver) = mpsc::sync_channel::<Job>(limits.queue_capacity);
        let receiver = Arc::new(Mutex::new(receiver));
        let first_game_master = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::with_capacity(limits.workers);
        for i in 0..limits.workers {
            let receiver = receiver.clone();
            let storage = storage.clone();
            let first_game_master = Arc::clone(&first_game_master);
            workers.push(
                thread::Builder::new()
                    .name(format!("account-{i}"))
                    .spawn(move || {
                        loop {
                            let job = match receiver.lock() {
                                Ok(receiver) => receiver.recv(),
                                Err(_) => return,
                            };
                            let Ok(job) = job else {
                                return;
                            };
                            // A queued cancelled caller must not create or verify an account.
                            if job.result.is_closed() {
                                continue;
                            }
                            // After this point cancellation cannot stop an in-progress DB operation;
                            // a successful create may commit after the caller timed out.
                            let result = execute(&storage, &first_game_master, job.operation);
                            let _ = job.result.send(result);
                        }
                    })?,
            );
        }
        let admission = Arc::new(Mutex::new(Some(sender)));
        Ok(Self {
            handle: AccountHandle {
                admission,
                policy,
                storage,
                subscription,
                keyring,
                first_game_master,
            },
            workers,
        })
    }
    pub fn handle(&self) -> AccountHandle {
        self.handle.clone()
    }
    fn close(&self) {
        if let Ok(mut sender) = self.handle.admission.lock() {
            sender.take();
        }
    }
    /// Close admission, drain accepted jobs, and join all workers off the async
    /// runtime thread. A canceled shutdown still closes admission; its join
    /// task continues in the blocking pool if it has already been spawned.
    pub async fn shutdown(mut self) -> Result<()> {
        self.close();
        let workers = std::mem::take(&mut self.workers);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut failed = false;
            for worker in workers {
                failed |= worker.join().is_err();
            }
            if failed {
                return Err(anyhow!("account worker panicked"));
            }
            Ok(())
        })
        .await
        .map_err(|_| anyhow!("account worker join failed"))??;
        Ok(())
    }
}
impl Drop for AccountService {
    fn drop(&mut self) {
        self.close();
    }
}
impl AccountHandle {
    /// Exact authority used by the account workers for authentication.
    pub(crate) fn authority(&self) -> Storage {
        self.storage.clone()
    }
    pub fn policy(&self) -> AccountPolicy {
        self.policy
    }
    pub fn subscription_policy(&self) -> SubscriptionPolicy {
        self.subscription
    }
    /// `[accounts] first_login_game_master`: when the universe has no game master
    /// yet, the next password login becomes one. One read at startup, whatever the
    /// number of accounts; true when a login will claim it.
    pub fn open_first_game_master(&self) -> Result<bool> {
        let open = self.policy == AccountPolicy::Password && !self.storage.has_game_master()?;
        self.first_game_master.store(open, Ordering::Release);
        Ok(open)
    }

    /// The caller must reconcile a timeout with storage: a job that started
    /// before cancellation can still commit. Unstarted canceled jobs are skipped.
    pub async fn authenticate(&self, peer: SocketAddr, request: AccountRequest) -> AccountDecision {
        if self.policy == AccountPolicy::Development && !peer.ip().is_loopback() {
            return Ok(None);
        }
        if !valid_username(&request.username) {
            return Ok(None);
        }
        let AccountRequest {
            username, password, ..
        } = request;
        let operation = match (self.policy, password) {
            (AccountPolicy::Development, evidence) => {
                drop(evidence);
                Operation::Development {
                    username,
                    paid_days: self.subscription.development_paid_days,
                }
            }
            (AccountPolicy::Password, PasswordEvidence::Plaintext(password)) => {
                if password.len() > 4096 {
                    return Ok(None);
                }
                let Some(keyring) = self.keyring.clone() else {
                    return Ok(None);
                };
                Operation::Password {
                    username,
                    password,
                    keyring,
                    trial_days: self.subscription.normal_trial_days,
                }
            }
            (AccountPolicy::Password, PasswordEvidence::LegacyHash(evidence)) => {
                drop(evidence);
                return Ok(None);
            }
        };
        let (result, reply) = oneshot::channel();
        let job = Job { operation, result };
        {
            let sender = self.admission.lock().map_err(|_| AccountError::Stopped)?;
            let sender = sender.as_ref().ok_or(AccountError::Stopped)?;
            match sender.try_send(job) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => return Err(AccountError::Busy),
                Err(TrySendError::Disconnected(_)) => return Err(AccountError::Stopped),
            }
        }
        reply.await.map_err(|_| AccountError::WorkerFailed)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    struct Fixture {
        /// A uniquely named folder, removed even when a test fails. (A name
        /// built from the process ID collided with a folder left by an earlier
        /// run once Windows reused that ID.)
        dir: tempfile::TempDir,
        storage: Storage,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::Builder::new()
                .prefix("crucysian-account-service-")
                .tempdir()
                .unwrap();
            let storage = Storage::open(dir.path().join("authority.sqlite"), 8).unwrap();
            Self { dir, storage }
        }
        async fn close(self) {
            let Self { dir, storage } = self;
            tokio::task::spawn_blocking(move || {
                storage.shutdown().unwrap();
                dir.close().unwrap();
            })
            .await
            .unwrap();
        }
    }
    fn address() -> SocketAddr {
        "127.0.0.1:26000".parse().unwrap()
    }
    fn limits() -> AccountLimits {
        AccountLimits {
            workers: 2,
            queue_capacity: 8,
        }
    }
    fn request(username: &str, password: PasswordEvidence) -> AccountRequest {
        AccountRequest {
            username: username.into(),
            was_unicode: true,
            raw_username: None,
            password,
            language: "EN".into(),
            affiliate_id: 0,
        }
    }
    fn plain(username: &str, password: &str) -> AccountRequest {
        request(
            username,
            PasswordEvidence::Plaintext(Zeroizing::new(password.into())),
        )
    }
    #[tokio::test]
    async fn a_new_username_must_be_one_the_client_can_send() {
        let fixture = Fixture::new();
        let storage = fixture.storage.clone();
        let keyring = Arc::new(PepperKeyring::generate().unwrap());
        let peppers = Arc::clone(&keyring);
        // An account that already has such a name keeps it.
        tokio::task::spawn_blocking(move || {
            storage.create_account(100, "пилот".into(), "test1".into(), &peppers)
        })
        .await
        .unwrap()
        .unwrap();
        let service = AccountService::new_with_subscription(
            fixture.storage.clone(),
            AccountPolicy::Password,
            address(),
            limits(),
            SubscriptionPolicy::default(),
            Some(keyring),
        )
        .unwrap();
        let handle = service.handle();
        assert!(matches!(
            handle.authenticate(address(), plain("Иван", "test1")).await,
            Err(AccountError::UnusableUsername)
        ));
        assert!(matches!(
            handle.authenticate(address(), plain("李明", "test1")).await,
            Err(AccountError::UnusableUsername)
        ));
        assert_eq!(
            handle
                .authenticate(address(), plain("ПИЛОТ", "test1"))
                .await
                .unwrap()
                .unwrap()
                .id,
            100
        );
        assert!(
            handle
                .authenticate(address(), plain("José", "test1"))
                .await
                .unwrap()
                .is_some()
        );
        service.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn development_and_production_credentials_are_separate_across_restart() {
        let fixture = Fixture::new();
        let storage = fixture.storage.clone();
        let keyring = Arc::new(PepperKeyring::generate().unwrap());
        let peppers = Arc::clone(&keyring);
        tokio::task::spawn_blocking(move || {
            storage.create_account(100, "existing".into(), "real-password".into(), &peppers)
        })
        .await
        .unwrap()
        .unwrap();
        assert!(
            AccountService::new(
                fixture.storage.clone(),
                AccountPolicy::Development,
                "0.0.0.0:26000".parse().unwrap(),
                limits()
            )
            .is_err()
        );
        let service = AccountService::new(
            fixture.storage.clone(),
            AccountPolicy::Development,
            address(),
            limits(),
        )
        .unwrap();
        let handle = service.handle();
        let legacy = PasswordEvidence::LegacyHash(Zeroizing::new([42; 20]));
        let account = handle
            .authenticate(address(), request("pilot", legacy))
            .await
            .unwrap()
            .unwrap();
        assert!(account.id > 0);
        assert_eq!(
            handle
                .authenticate(address(), plain("existing", "wrong"))
                .await
                .unwrap()
                .unwrap()
                .id,
            100
        );
        assert!(
            handle
                .authenticate("192.0.2.1:4".parse().unwrap(), plain("remote", "x"))
                .await
                .unwrap()
                .is_none()
        );
        for name in ["", "bad\0name", &"x".repeat(1025)] {
            assert!(
                handle
                    .authenticate(address(), plain(name, "x"))
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let h = handle.clone();
            tasks.push(tokio::spawn(async move {
                h.authenticate(address(), plain("simultaneous", "x"))
                    .await
                    .unwrap()
                    .unwrap()
                    .id
            }));
        }
        let mut ids = Vec::new();
        for task in tasks {
            ids.push(task.await.unwrap());
        }
        assert!(ids.iter().all(|id| *id == ids[0]));
        service.shutdown().await.unwrap();
        assert!(matches!(
            handle.authenticate(address(), plain("later", "x")).await,
            Err(AccountError::Stopped)
        ));
        let storage = fixture.storage.clone();
        tokio::task::spawn_blocking(move || storage.shutdown())
            .await
            .unwrap()
            .unwrap();
        let storage = Storage::open(fixture.dir.path().join("authority.sqlite"), 8).unwrap();
        let prod = AccountService::new_with_subscription(
            storage.clone(),
            AccountPolicy::Password,
            "0.0.0.0:26000".parse().unwrap(),
            limits(),
            SubscriptionPolicy::default(),
            Some(keyring),
        )
        .unwrap();
        let handle = prod.handle();
        // A development account has no password yet: its first login sets it.
        assert!(
            handle
                .authenticate(address(), plain("pilot", "anything"))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            handle
                .authenticate(address(), plain("pilot", "other"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            handle
                .authenticate(address(), plain("existing", "wrong"))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            handle
                .authenticate(address(), plain("existing", "real-password"))
                .await
                .unwrap()
                .unwrap()
                .id,
            100
        );
        assert!(
            handle
                .authenticate(
                    address(),
                    request(
                        "existing",
                        PasswordEvidence::LegacyHash(Zeroizing::new([0; 20]))
                    )
                )
                .await
                .unwrap()
                .is_none()
        );
        // The same account in any letter case.
        assert_eq!(
            handle
                .authenticate(address(), plain("EXISTING", "real-password"))
                .await
                .unwrap()
                .unwrap()
                .id,
            100
        );
        // A new name registers with its first password, and keeps it.
        let registered = handle
            .authenticate(address(), plain("new-production", "x"))
            .await
            .unwrap()
            .unwrap();
        assert!(
            handle
                .authenticate(address(), plain("new-production", "y"))
                .await
                .unwrap()
                .is_none()
        );
        prod.shutdown().await.unwrap();
        let check = storage.clone();
        tokio::task::spawn_blocking(move || {
            assert_eq!(
                check
                    .lookup_account("new-production".into())
                    .unwrap()
                    .map(|account| account.id),
                Some(registered.id)
            );
            check.shutdown().unwrap();
        })
        .await
        .unwrap();
        fixture.dir.close().unwrap();
    }
    #[tokio::test]
    async fn only_one_first_login_becomes_the_game_master() {
        let fixture = Fixture::new();
        let service = AccountService::new(
            fixture.storage.clone(),
            AccountPolicy::Password,
            address(),
            limits(),
        )
        .unwrap();
        let handle = service.handle();
        let opener = handle.clone();
        assert!(tokio::task::spawn_blocking(move || opener.open_first_game_master()).await.unwrap().unwrap());
        // Logins racing for the first claim: exactly one wins.
        let mut tasks = Vec::new();
        for name in ["owner-a", "owner-b", "owner-c", "owner-d"] {
            let h = handle.clone();
            tasks.push(tokio::spawn(async move {
                h.authenticate(address(), plain(name, "x")).await.unwrap().unwrap().id
            }));
        }
        let mut ids = Vec::new();
        for task in tasks {
            ids.push(task.await.unwrap());
        }
        let opener = handle.clone();
        assert!(!tokio::task::spawn_blocking(move || opener.open_first_game_master()).await.unwrap().unwrap());
        service.shutdown().await.unwrap();
        let storage = fixture.storage.clone();
        let masters = tokio::task::spawn_blocking(move || {
            ids.iter().filter(|id| storage.account_roles(**id).unwrap().is_some()).count()
        })
        .await
        .unwrap();
        assert_eq!(masters, 1);
        fixture.close().await;
    }
    #[tokio::test(flavor = "current_thread")]
    async fn full_queue_is_bounded_and_canceled_queued_job_does_not_create() {
        let fixture = Fixture::new();
        let service = AccountService::new(
            fixture.storage.clone(),
            AccountPolicy::Development,
            address(),
            AccountLimits {
                workers: 1,
                queue_capacity: 1,
            },
        )
        .unwrap();
        let handle = service.handle();
        let (ready, started) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        let (done, _held) = oneshot::channel();
        handle
            .admission
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .try_send(Job {
                operation: Operation::Hold {
                    ready,
                    release: wait,
                },
                result: done,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), started)
            .await
            .unwrap()
            .unwrap();
        // Once the worker has started, canceling its caller must not make the
        // occupied worker available to another account operation.
        drop(_held);
        let (answer, canceled) = oneshot::channel();
        handle
            .admission
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .try_send(Job {
                operation: Operation::Development {
                    username: "canceled".into(),
                    paid_days: crucysian_storage::account_profile::DEFAULT_DEVELOPMENT_PAID_DAYS,
                },
                result: answer,
            })
            .unwrap();
        drop(canceled);
        assert!(matches!(
            handle.authenticate(address(), plain("overflow", "x")).await,
            Err(AccountError::Busy)
        ));
        // A current-thread runtime still runs timers while the dedicated worker is blocked.
        tokio::time::timeout(
            Duration::from_millis(200),
            tokio::time::sleep(Duration::from_millis(10)),
        )
        .await
        .unwrap();
        let shutdown = tokio::spawn(service.shutdown());
        tokio::task::yield_now().await;
        assert!(!shutdown.is_finished());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), shutdown)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let storage = fixture.storage.clone();
        tokio::task::spawn_blocking(move || {
            assert!(storage.lookup_account("canceled".into()).unwrap().is_none())
        })
        .await
        .unwrap();
        fixture.close().await;
    }
}
