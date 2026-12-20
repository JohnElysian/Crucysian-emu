//! Work due at persisted wall-clock deadlines, never a world tick and never inside a
//! client's call: office billing and expiry, accepted alliance applications taking
//! effect, market orders expiring, the wars being fought, and corporation vote cases closing (Tranquility did both on a schedule, so
//! a read never carries the change).
use crate::{
    blocking_work::BlockingWork,
    outbound::{OutboundHub, SelectedEvent},
    wire::Out,
};
use crucysian_protocol::Limits;
use crucysian_storage::Storage;
use std::sync::Arc;
use tokio::sync::Notify;

/// The longest the clock sleeps between scans, so a deadline written by another path
/// (an accepted application, a new vote case, or a development edit of the database)
/// is seen promptly.
const RESCAN: std::time::Duration = std::time::Duration::from_secs(60);

pub(crate) struct MaintenanceClock {
    storage: Storage,
    work: BlockingWork,
    hub: Arc<OutboundHub>,
    limits: Limits,
    changed: Arc<Notify>,
    logins: crate::login::LoginRegistry,
    market: Option<ItemEvents>,
    wars: Arc<crate::wars::WarBook>,
}
/// What telling pilots of items an expired market order returned takes; `None` without a
/// market.
pub(crate) type ItemEvents = (
    Arc<crate::inventory_descriptor::InventoryDescriptorService>,
    Arc<crate::static_catalog::InventoryTypeCatalog>,
);
pub(crate) struct MaintenanceTask(tokio::task::JoinHandle<()>);
impl MaintenanceTask {
    pub(crate) fn spawn(job: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(tokio::spawn(job))
    }
}
impl Drop for MaintenanceTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}
impl MaintenanceClock {
    pub(crate) fn new(
        storage: Storage,
        work: BlockingWork,
        hub: Arc<OutboundHub>,
        limits: Limits,
        logins: crate::login::LoginRegistry,
        market: Option<ItemEvents>,
        wars: Arc<crate::wars::WarBook>,
    ) -> Self {
        Self {
            storage,
            work,
            hub,
            limits,
            logins,
            market,
            wars,
            changed: Arc::new(Notify::new()),
        }
    }
    pub(crate) fn wake(&self) -> Arc<Notify> {
        Arc::clone(&self.changed)
    }
    pub(crate) fn start(self: &Arc<Self>) -> MaintenanceTask {
        let clock = Arc::clone(self);
        MaintenanceTask::spawn(async move {
            if let Err(error) = clock.run().await {
                eprintln!("maintenance clock stopped: {error:#}");
            }
        })
    }
    async fn run(&self) -> anyhow::Result<()> {
        loop {
            // Register before querying, so a newly rented office cannot lose its wake.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let db = self.storage.clone();
            let hub = Arc::clone(&self.hub);
            let limits = self.limits;
            let logins = self.logins.clone();
            let market = self.market.clone();
            let wars = Arc::clone(&self.wars);
            let next = self
                .work
                .submit_when_available(move || -> anyhow::Result<Option<i64>> {
                    let now = crucysian_domain::clock::filetime_now()? as i64;
                    if let Err(error) = wars.refresh(&db, now as u64) {
                        eprintln!("reading wars: {error:#}");
                    }
                    // One order that can't be settled must not stop everything else.
                    if let Some((descriptor, types)) = &market
                        && let Err(error) =
                            crate::market_service::expire_orders(&db, &hub, descriptor, types, limits)
                    {
                        eprintln!("expiring market orders: {error:#}");
                    }
                    let out = db.settle_office_rent(now)?;
                    let members = |owner: i64| -> anyhow::Result<Vec<u64>> {
                        Ok(db
                            .read_rows(
                                crucysian_storage::player_corporations::queries::MEMBER_IDS,
                                vec![rusqlite::types::Value::Integer(owner)],
                            )?
                            .iter()
                            .filter_map(|r| {
                                if let rusqlite::types::Value::Integer(id) = r[0] {
                                    Some(id as u64)
                                } else {
                                    None
                                }
                            })
                            .collect())
                    };
                    for owner in out.bills {
                        let event = Arc::new(SelectedEvent {
                            name: "OnBillReceived",
                            arguments: Arc::new(Out::Tuple(vec![]).graph(limits)?),
                        });
                        hub.notify_online(&members(owner)?, &event);
                    }
                    for (owner, station, office) in out.expired {
                        for (character, event) in crate::corporation_domain::office_row_events(
                            &db, &logins, owner, office, station, false, limits,
                        )? {
                            hub.notify_online(&[character], &event);
                        }
                        let event = Arc::new(SelectedEvent {
                            name: "OnOfficeRentalChanged",
                            arguments: Arc::new(
                                Out::Tuple(vec![owner.into(), Out::None, Out::None])
                                    .graph(limits)?,
                            ),
                        });
                        hub.notify_online(&members(owner)?, &event);
                    }
                    for (owner, key, balance) in out.paid {
                        let name = crucysian_domain::ids::cash_balance_name(key).ok_or_else(
                            || anyhow::anyhow!("autopay from non-cash account key {key}"),
                        )?;
                        let event = Arc::new(SelectedEvent {
                            name: "OnAccountChange",
                            arguments: Arc::new(
                                Out::Tuple(vec![
                                    name.into(),
                                    owner.into(),
                                    Out::Float(balance as f64 / 100.0),
                                ])
                                .graph(limits)?,
                            ),
                        });
                        hub.notify_online(&members(owner)?, &event);
                    }
                    for (alliance, corporation) in db.settle_alliance_applications(now as u64)? {
                        let changes: Vec<crate::character_session_notification::AttributeChange> =
                            vec![(b"allianceid", None, Some(alliance))];
                        for member in members(corporation)? {
                            hub.change_context(member, &changes);
                        }
                        let event = Arc::new(SelectedEvent {
                            name: "OnAllianceMemberChanged",
                            arguments: Arc::new(
                                crate::alliance_domain::member_joined(alliance, corporation)
                                    .graph(limits)?,
                            ),
                        });
                        let allied: Vec<u64> = db
                            .read_rows(
                                crucysian_storage::alliances::queries::ALLIANCE_ONLINE_CORPORATION_MEMBERS,
                                vec![rusqlite::types::Value::Integer(alliance)],
                            )?
                            .iter()
                            .filter_map(|r| match r[0] {
                                rusqlite::types::Value::Integer(id) => Some(id as u64),
                                _ => None,
                            })
                            .collect();
                        hub.notify_online(&allied, &event);
                    }
                    for elected in db.settle_vote_cases(now)? {
                        let (event, sessions) =
                            crate::corporation_domain::election_notices(&elected, limits)?;
                        hub.notify_online(&members(elected.corporation)?, &event);
                        for (character, changes) in sessions {
                            hub.change_context(character, &changes);
                        }
                    }
                    Ok([
                        db.next_office_deadline()?,
                        db.next_alliance_deadline()?,
                        db.next_vote_deadline()?,
                    ]
                    .into_iter()
                    .flatten()
                    .min())
                })
                .await?
                .await??;
            let delay = match next {
                None => RESCAN,
                Some(due) => {
                    let now = crucysian_domain::clock::filetime_now()? as i64;
                    std::time::Duration::from_nanos(
                        (due.saturating_sub(now).max(0) as u64).saturating_mul(100),
                    )
                    .min(RESCAN)
                }
            };
            #[cfg(feature = "day-test")]
            let timer = crate::space::exercise::wait(delay);
            #[cfg(not(feature = "day-test"))]
            let timer = tokio::time::sleep(delay);
            tokio::select! { _=changed => {}, _=timer => {} }
        }
    }
}
