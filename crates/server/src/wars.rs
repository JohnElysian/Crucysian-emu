//! Who may shoot whom under a declared war, as the client decides it: a war is fought
//! from a day after it is declared until a day after it is retracted
//! (`util.IsWarInHostileState`, 00682:1848). Read from storage at startup and by each
//! maintenance sweep, so no shot waits for storage.
use crucysian_domain::{clock::FILETIME_DAY, ids};
use crucysian_storage::{Storage, alliances::StandingWar};
use std::{
    collections::HashMap,
    sync::{PoisonError, RwLock},
};

/// How long a war takes to become hostile, and stays so once retracted.
const NOTICE: u64 = FILETIME_DAY;

#[derive(Default)]
pub struct WarBook(RwLock<HashMap<(u64, u64), Vec<StandingWar>>>);

/// A pilot's owners, as wars see them.
#[derive(Clone, Copy)]
pub(crate) struct Side {
    pub corporation: u64,
    pub alliance: Option<u64>,
}

impl WarBook {
    /// Replace the book with the wars not yet over at `now`.
    pub(crate) fn refresh(&self, storage: &Storage, now: u64) -> crucysian_storage::Result<()> {
        self.set(storage.standing_wars(now.saturating_sub(NOTICE))?);
        Ok(())
    }
    pub(crate) fn set(&self, wars: Vec<StandingWar>) {
        let mut book = HashMap::<_, Vec<_>>::new();
        for war in wars {
            book.entry(pair(war.declared_by, war.against)).or_default().push(war);
        }
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = book;
    }
    /// Whether `shooter` may freely shoot `target` at `now` (00493:210-229). A pilot
    /// fights their alliance's wars, or their corporation's when it is in none.
    pub(crate) fn hostile(&self, shooter: Side, target: Side, now: u64) -> bool {
        let own = shooter.alliance.unwrap_or(shooter.corporation);
        if shooter.alliance.is_none() && !ids::is_player_corporation(own as i64) { return false; }
        let book = self.0.read().unwrap_or_else(PoisonError::into_inner);
        if book.is_empty() { return false; }
        [Some(target.corporation), target.alliance].into_iter().flatten()
            .filter_map(|owner| book.get(&pair(own, owner))).flatten()
            .any(|war| now.saturating_sub(war.declared) >= NOTICE && war.retracted.is_none_or(|at| now.saturating_sub(at) < NOTICE))
    }
}

fn pair(a: u64, b: u64) -> (u64, u64) {
    (a.min(b), a.max(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_war_is_fought_from_a_day_after_it_is_declared_to_a_day_after_it_is_retracted() {
        let (corporation, alliance, enemy, npc) = (98_000_001, 99_000_001, 98_000_002, 1_000_044);
        let side = |corporation, alliance| Side { corporation, alliance };
        let book = WarBook::default();
        let (ours, theirs) = (side(corporation, Some(alliance)), side(enemy, None));
        assert!(!book.hostile(ours, theirs, NOTICE * 9));
        let declared = NOTICE * 5;
        let war = |retracted| StandingWar { declared_by: enemy, against: alliance, declared, retracted };
        book.set(vec![war(None)]);
        assert!(!book.hostile(ours, theirs, declared + NOTICE - 1));
        for (a, b) in [(ours, theirs), (theirs, ours)] {
            assert!(book.hostile(a, b, declared + NOTICE), "both sides may shoot");
        }
        // Not the corporation outside its alliance, nor anyone else.
        assert!(!book.hostile(theirs, side(corporation, None), declared + NOTICE));
        assert!(!book.hostile(side(npc, None), ours, declared + NOTICE));
        book.set(vec![war(Some(declared + NOTICE * 3))]);
        assert!(book.hostile(ours, theirs, declared + NOTICE * 4 - 1));
        assert!(!book.hostile(ours, theirs, declared + NOTICE * 4));
    }
}
