//! The bounty sweep. Pilots whose NPC bounties fell due are paid on the writer,
//! and each one online is sent their new balance (`OnAccountChange`).
use crate::{
    blocking_work::BlockingWork, docked_maintenance::MaintenanceTask, outbound::OutboundHub,
};
use crucysian_storage::{Storage, npc_bounties::BountyPaid};
use std::{sync::Arc, time::Duration};

/// How often due payouts are looked for. Looking is a read, so an idle sweep
/// never takes the writer.
const SWEEP: Duration = Duration::from_secs(15);

/// Prepared with the other services. Consuming this value when the host
/// starts prevents lost or duplicate clocks, even after a long shutdown.
pub(crate) struct Payouts {
    storage: Storage,
    work: BlockingWork,
    hub: Arc<OutboundHub>,
    space: std::sync::Weak<super::SpaceService>,
}

impl Payouts {
    pub(crate) fn new(storage: Storage, work: BlockingWork, hub: Arc<OutboundHub>) -> Self {
        Self { storage, work, hub, space: std::sync::Weak::new() }
    }

    pub(crate) fn with_missions(mut self,space:&Arc<super::SpaceService>)->Self{
        self.space=Arc::downgrade(space);
        self
    }

    pub(crate) fn start(self) -> MaintenanceTask {
        MaintenanceTask::spawn(self.run())
    }

    async fn run(self) {
        #[cfg(not(feature = "day-test"))]
        let mut clock = tokio::time::interval(SWEEP);
        #[cfg(not(feature = "day-test"))]
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        #[cfg(feature = "day-test")]
        let mut delay = Duration::ZERO;
        loop {
            #[cfg(not(feature = "day-test"))]
            clock.tick().await;
            #[cfg(feature = "day-test")]
            {
                super::exercise::wait(delay).await;
                delay = SWEEP;
            }
            if let Err(error) = self.sweep().await {
                eprintln!("space: bounty payout failed: {error:#}");
            }
        }
    }

    async fn sweep(&self) -> anyhow::Result<()> {
        let now = i64::try_from(crucysian_domain::clock::filetime_now()?)?;
        if let Some(space)=self.space.upgrade(){
            let storage=self.storage.clone();
            let due=self.work.submit(move||storage.expire_assignments(now))?.await??;
            for (mission,changes) in due {
                space.close_encounter(mission.agent.system,mission.id);
                for s in changes{
                    self.hub.notify_online(&[mission.pilot],&crate::missions::standing(mission.pilot,s));
                }
                let kind=if mission.accepted{"failed"}else{"offer_expired"};
                self.hub.notify_online(&[mission.pilot],&crate::missions::changed(mission.agent.id,kind,space.limits)?);
            }
        }
        let storage = self.storage.clone();
        let paid = self
            .work
            .submit(move || -> crucysian_storage::Result<Vec<BountyPaid>> {
                if !storage.npc_bounties_due(now)? {
                    return Ok(Vec::new());
                }
                storage.pay_due_npc_bounties(now)
            })?
            .await??;
        for payout in paid {
            let event = crate::slash_service::cash_change_event(
                payout.character_id,
                payout.balance_after_minor,
            )?;
            self.hub.notify_online(&[payout.character_id], &event);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_synchronously_prepared_host_sweeps_overdue_entries_on_start() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Storage::open(dir.path().join("test.sqlite"), 4)?;
        // Empty batches exercise the real persisted due queue without
        // creating characters. Storage separately tests the ledger entries.
        db.execute_on_writer(
            "INSERT INTO npc_bounty_due VALUES(1,1),(2,9223372036854775807)",
            vec![],
        )?;
        let payments = Payouts::new(
            db.clone(),
            BlockingWork::new(1)?,
            OutboundHub::new(42, 1, Arc::from([]), crucysian_protocol::Limits::default())?,
        );
        assert!(tokio::runtime::Handle::try_current().is_err());
        assert!(db.npc_bounties_due(1)?);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let _worker = payments.start();
            tokio::time::timeout(Duration::from_secs(3), async {
                while db.npc_bounties_due(1)? {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            assert!(db.npc_bounties_due(i64::MAX)?);
            Ok::<_, anyhow::Error>(())
        })?;
        drop(runtime);
        db.shutdown()?;
        Ok(())
    }
}
