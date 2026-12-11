//! The bounty sweep. Pilots whose NPC bounties fell due are paid on the writer,
//! and each one online is sent their new balance (`OnAccountChange`).
use super::SpaceService;
use crucysian_storage::npc_bounties::BountyPaid;
use std::{sync::Arc, time::Duration};

/// How often due payouts are looked for. Looking is a read, so an idle sweep
/// never takes the writer.
const SWEEP: Duration = Duration::from_secs(15);

/// Sweep while the space service lives.
pub(super) fn spawn_payouts(space: &Arc<SpaceService>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    let space = Arc::downgrade(space);
    runtime.spawn(async move {
        let mut clock = tokio::time::interval(SWEEP);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            clock.tick().await;
            let Some(space) = space.upgrade() else { return };
            if let Err(error) = sweep(&space).await {
                eprintln!("space: bounty payout failed: {error:#}");
            }
        }
    });
}

async fn sweep(space: &SpaceService) -> anyhow::Result<()> {
    let now = i64::try_from(crucysian_domain::clock::filetime_now()?)?;
    let storage = space.storage.clone();
    let paid = space
        .work
        .submit(move || -> crucysian_storage::Result<Vec<BountyPaid>> {
            if !storage.npc_bounties_due(now)? {
                return Ok(Vec::new());
            }
            storage.pay_due_npc_bounties(now)
        })?
        .await??;
    for payout in paid {
        let event = crate::slash_service::cash_change_event(payout.character_id, payout.balance_after_minor)?;
        space.hub.notify_online(&[payout.character_id], &event);
    }
    Ok(())
}
