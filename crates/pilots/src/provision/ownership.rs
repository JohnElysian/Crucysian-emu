//! Recognise our own sellers before the first pilot can act on a public offer.
//! This index contains no market data beyond IDs. Live quotes, stock and
//! personal orders still come from the ordinary game services.
use super::{Roster, account};
use crate::pilot::Fleet;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(super) struct Owner {
    slot: usize,
    character: i64,
    orders: Vec<i64>,
}

pub(super) fn snapshot(
    db: &Connection,
    accounts: &[i64],
    seed: &[u8],
    namespace: &[u8; 32],
) -> Result<Vec<Owner>> {
    // Share a single SQLite read transaction across the whole roster.
    let db = db.unchecked_transaction()?;
    let mut previous = db.prepare("SELECT id FROM accounts WHERE username=?1")?;
    // Match the one selectable character requirement at sign-in. A retired
    // character, a slot awaiting deletion or a privileged account is ineligible.
    let mut pilot = db.prepare(
        "SELECT min(c.id) FROM characters c
         WHERE c.account_id=?1
           AND NOT EXISTS (SELECT 1 FROM account_roles WHERE account_id=?1)
           AND NOT EXISTS (SELECT 1 FROM character_terminations WHERE character_id=c.id)
         HAVING count(*)=1 AND max(coalesce(c.delete_prepare_time,0))=0",
    )?;
    let mut open = db.prepare(
        "SELECT order_id FROM market_orders
         WHERE owner_id=?1 AND is_corp=0 AND state='open' AND source='player'",
    )?;
    let mut owners = Vec::with_capacity(accounts.len());
    for slot in 1..=9999 {
        let id = match accounts.get(slot - 1) {
            Some(&id) => id,
            None => {
                // Enrolment is contiguous. A smaller run still recognises
                // earlier slots, without creating or signing into any of them.
                let (name, _) = account(seed, namespace, slot);
                let Some(id) = previous.query_row([name], |r| r.get(0)).optional()? else {
                    break;
                };
                id
            }
        };
        let Some(character) = pilot.query_row([id], |r| r.get(0)).optional()? else {
            continue;
        };
        if !crucysian_domain::ids::is_player_character(character) {
            continue;
        }
        let orders = open
            .query_map([character], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        owners.push(Owner {
            slot,
            character,
            orders,
        });
    }
    Ok(owners)
}

impl Roster {
    pub(crate) fn starting_fleet(&mut self) -> Fleet {
        let mut fleet = Fleet::default();
        let known = fleet.known.get_mut().unwrap();
        for owner in std::mem::take(&mut self.owned) {
            known.insert(owner.character, owner.slot);
            fleet.exchange.track_ids(owner.character, owner.orders);
        }
        fleet
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::book::Order;

    const KEY: [u8; 32] = [37; 32];
    const NAMESPACE: [u8; 32] = [91; 32];

    #[test]
    fn fully_trained_merchants_fit_even_at_the_maximum_population() -> Result<()> {
        // Measure the largest possible row once instead of allocating and
        // hashing millions of order IDs for a size-bound regression test.
        let slots = 9999;
        let merchant = Owner {
            slot: slots,
            character: i64::MAX,
            orders: vec![i64::MAX; 5 + 5 * (4 + 8 + 16 + 32)],
        };
        let row = serde_json::to_vec(&merchant)?.len();
        let widest = serde_json::to_vec(&i64::MAX)?.len();
        let framing = Roster {
            namespace: [u8::MAX; 32],
            accounts: vec![],
            owned: vec![],
        }
        .encode(&KEY)?
        .len();
        // Allow a comma per element of both arrays and the original tag.
        assert!(framing + slots * (widest + row + 2) <= super::super::MAX_ROSTER_BYTES);
        Ok(())
    }

    #[test]
    fn full_population_with_five_orders_each_fits_the_signed_roster() -> Result<()> {
        let roster = Roster {
            accounts: (1..=9999).map(|id| i64::MAX - id).collect(),
            namespace: NAMESPACE,
            owned: (1..=9999)
                .map(|slot| Owner {
                    slot,
                    character: 90_000_000 + slot as i64,
                    orders: (0..5).map(|i| i64::MAX - (5 * slot as i64 + i)).collect(),
                })
                .collect(),
        };
        let bytes = roster.encode(&KEY)?;
        let mut loaded = Roster::decode(&KEY, &bytes)?;
        let fleet = loaded.starting_fleet();
        assert_eq!(fleet.known.lock().unwrap().len(), 9999);
        assert!(fleet.exchange.known(i64::MAX - 49_999));
        Ok(())
    }

    #[test]
    fn restart_recognises_its_own_absent_sellers_before_any_login() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE accounts(id INTEGER PRIMARY KEY,username TEXT UNIQUE);
             CREATE TABLE account_roles(account_id INTEGER PRIMARY KEY);
             CREATE TABLE characters(id INTEGER PRIMARY KEY,account_id INTEGER,delete_prepare_time INTEGER);
             CREATE TABLE character_terminations(character_id INTEGER PRIMARY KEY);
             CREATE TABLE market_orders(order_id INTEGER PRIMARY KEY,owner_id INTEGER,
               is_corp INTEGER,state TEXT,source TEXT);
             INSERT INTO accounts VALUES(99,'independent player');
             INSERT INTO characters VALUES
               (90000001,1,NULL), (90000002,2,NULL), (90000003,3,NULL),
               (90000005,5,NULL), (90000006,6,NULL), (90000007,6,NULL),
               (90000008,7,24), (90000009,8,NULL), (90000099,99,NULL);
             INSERT INTO account_roles VALUES(5);
             INSERT INTO character_terminations VALUES(90000009);
             INSERT INTO market_orders VALUES
               (11,90000001,0,'open','player'), (21,90000002,0,'open','player'),
               (22,90000002,0,'open','player'), (31,90000003,0,'open','player'),
               (32,90000003,1,'open','player'), (33,90000003,0,'expired','player'),
               (34,90000003,0,'open','seed'), (51,90000005,0,'open','player'),
               (61,90000006,0,'open','player'), (71,90000008,0,'open','player'),
               (81,90000009,0,'open','player'), (99,90000099,0,'open','player');",
        )?;
        for slot in 1..=8 {
            let (name, _) = account(&KEY, &NAMESPACE, slot);
            db.execute("INSERT INTO accounts VALUES(?1,?2)", (slot, name))?;
        }
        db.pragma_update(None, "query_only", true)?;
        let accounts = vec![1, 2]; // slot 2 is late, slot 3 no longer scheduled
        let owned = snapshot(&db, &accounts, &KEY, &NAMESPACE)?;
        let roster = Roster {
            accounts,
            namespace: NAMESPACE,
            owned,
        };
        let mut bytes = roster.encode(&KEY)?;
        let mut loaded = Roster::decode(&KEY, &bytes)?;
        assert_eq!(loaded.accounts, [1, 2]);
        let fleet = loaded.starting_fleet();
        assert_eq!(fleet.visited(), 0);
        let known = fleet.known.lock().unwrap();
        assert_eq!(known.len(), 3);
        assert_eq!(known.get(&90000002), Some(&2));
        assert_eq!(known.get(&90000003), Some(&3));
        drop(known);
        let e = &fleet.exchange;
        for id in [11, 21, 22, 31] {
            assert!(e.known(id));
        }
        for id in [32, 33, 34, 51, 61, 71, 81, 99] {
            assert!(!e.known(id));
        }
        e.track(
            90000002,
            &[Order {
                id: 22,
                ..Order::default()
            }],
        );
        assert!(!e.known(21));
        assert!(e.known(11) && e.known(22) && e.known(31));
        let index = bytes.windows(4).position(|part| part == b"[11]").unwrap();
        bytes[index + 1] = b'4';
        assert!(Roster::decode(&KEY, &bytes).is_err());
        Ok(())
    }
}
