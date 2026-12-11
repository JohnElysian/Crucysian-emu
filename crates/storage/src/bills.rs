//! Bills between owners. A bill is money one owner has agreed to pay another by a date,
//! and the wallet window lists and pays them. Office rent is what raises them today:
//! alliances and sovereignty add their own kinds when those arrive.
use super::{
    Error, Result, Storage,
    player_corporations::{
        LedgerEntry, Party, character_party, division_party, ledger_move, sink_party,
    },
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

/// The auto-pay setting that names a division rather than a bill type, which are small
/// positive numbers.
pub const AUTOPAY_DIVISION: i64 = 0;
const BILL_TYPE_RENTAL: i64 = 2;
const DAY: i64 = crucysian_domain::clock::FILETIME_DAY as i64;
/// Target const.rentalPeriodOffice, in days.
const RENT_PERIOD_DAYS: i64 = 30;
use crucysian_domain::ids::OFFICE_FOLDER_TYPE_ID as TYPE_OFFICE_FOLDER;
const REF_OFFICE_RENTAL: i64 = 13;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "
      CREATE TABLE owner_bills(
        bill_id INTEGER PRIMARY KEY AUTOINCREMENT,
        bill_type INTEGER NOT NULL,
        debtor_id INTEGER NOT NULL, creditor_id INTEGER NOT NULL,
        amount_minor INTEGER NOT NULL, interest REAL NOT NULL DEFAULT 0,
        due_filetime INTEGER NOT NULL,
        external_id INTEGER NOT NULL DEFAULT -1, external_id2 INTEGER NOT NULL DEFAULT -1,
        paid_filetime INTEGER, cancelled_filetime INTEGER,
        office_id INTEGER);
      CREATE INDEX owner_bills_debtor ON owner_bills(debtor_id,paid_filetime);
      CREATE INDEX owner_bills_creditor ON owner_bills(creditor_id,paid_filetime);
      CREATE TABLE office_rent_periods(
        office_id INTEGER PRIMARY KEY, paid_through_filetime INTEGER NOT NULL,
        monthly_minor INTEGER NOT NULL, bill_at_filetime INTEGER NOT NULL DEFAULT 0);
      CREATE TABLE owner_autopay_settings(
        owner_id INTEGER NOT NULL, setting INTEGER NOT NULL, value INTEGER NOT NULL,
        PRIMARY KEY(owner_id,setting));",
    )?;
    Ok(())
}
/// Recorded when an office is let, so the next month's bill knows when and how much.
pub(crate) fn start_rent(
    tx: &Transaction<'_>,
    office: i64,
    now: i64,
    monthly_minor: i64,
) -> Result<()> {
    tx.prepare_cached("INSERT INTO office_rent_periods VALUES(?1,?2,?3,?2)")?.execute(params![office, now + RENT_PERIOD_DAYS * DAY, monthly_minor],
    )?;
    issue_rent(tx, office, now + RENT_PERIOD_DAYS * DAY, monthly_minor)?;
    Ok(())
}
fn issue_rent(tx: &Transaction<'_>, office: i64, due: i64, amount: i64) -> Result<()> {
    tx.prepare_cached("INSERT INTO owner_bills(bill_type,debtor_id,creditor_id,amount_minor,due_filetime,external_id,external_id2,office_id)
        SELECT ?1,l.corporation_id,s.ownerID,?2,?3,?4,l.station_id,l.office_id
        FROM station_office_leases l JOIN static_npcStations s ON s.stationID=l.station_id WHERE l.office_id=?5")?.execute(params![BILL_TYPE_RENTAL,amount,due,TYPE_OFFICE_FOLDER,office])?;
    Ok(())
}
#[derive(Default)]
pub struct RentOutcome {
    pub bills: Vec<i64>,
    pub expired: Vec<(i64, i64, i64)>,
    pub paid: Vec<(i64, i64, i64)>,
}
pub struct BillPaid {
    pub debtor: i64,
    pub creditor: i64,
    pub debtor_after: i64,
    pub creditor_after: i64,
}
impl Storage {
    fn bill_edit<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let out = work(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }
    /// Wall-clock deadlines, not simulation ticks. A restart catches up from
    /// persisted billing dates; at most 256 leases change in one writer turn.
    pub fn settle_office_rent(&self, now: i64) -> Result<RentOutcome> {
        self.bill_edit(move |tx| {
            let due: Vec<(i64,i64,i64,i64,i64,i64)> = {
                let mut q = tx.prepare_cached("SELECT r.office_id,r.paid_through_filetime,r.monthly_minor,r.bill_at_filetime,l.station_id,l.corporation_id FROM office_rent_periods r JOIN station_office_leases l USING(office_id) WHERE MIN(r.paid_through_filetime,r.bill_at_filetime)<=?1 ORDER BY r.office_id LIMIT 256")?;
                q.query_map([now], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)))?.collect::<rusqlite::Result<_>>()?
            };
            let mut out = RentOutcome::default();
            for (office,mut through,monthly,bill_at,station,corporation) in due {
                let autopay: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM owner_autopay_settings WHERE owner_id=?1 AND setting=?2 AND value=1)")?.query_row(params![corporation,BILL_TYPE_RENTAL], |r| r.get(0))?;
                if autopay {
                    let key: i64 = tx.prepare_cached("SELECT value FROM owner_autopay_settings WHERE owner_id=?1 AND setting=0")?.query_row([corporation], |r| r.get(0)).optional()?.unwrap_or(1000);
                    let bills: Vec<i64> = {
                        let mut q=tx.prepare_cached("SELECT bill_id FROM owner_bills WHERE office_id=?1 AND paid_filetime IS NULL AND cancelled_filetime IS NULL ORDER BY due_filetime")?;
                        q.query_map([office],|r| r.get(0))?.collect::<rusqlite::Result<_>>()?
                    };
                    for bill in bills {
                        match settle(tx,bill,corporation,division_party(tx,corporation,key)?,corporation,now) {
                            Ok(paid) => out.paid.push((corporation,key,paid.debtor_after)),
                            Err(Error::InsufficientIsk { .. }) => break,
                            Err(error) => return Err(error),
                        }
                    }
                    through=tx.prepare_cached("SELECT paid_through_filetime FROM office_rent_periods WHERE office_id=?1")?.query_row([office],|r|r.get(0))?;
                }
                let unpaid: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM owner_bills WHERE office_id=?1 AND due_filetime<=?2 AND paid_filetime IS NULL AND cancelled_filetime IS NULL)")?.query_row(params![office,now],|r|r.get(0))?;
                if through<=now && unpaid {
                    super::player_corporations::end_office_lease(tx,corporation,station,office)?;
                    out.expired.push((corporation,station,office));
                } else if bill_at<=now {
                    issue_rent(tx,office,bill_at+RENT_PERIOD_DAYS*DAY,monthly)?;
                    tx.prepare_cached("UPDATE office_rent_periods SET bill_at_filetime=bill_at_filetime+?2 WHERE office_id=?1")?.execute(params![office,RENT_PERIOD_DAYS*DAY])?;
                    out.bills.push(corporation);
                }
            }
            Ok(out)
        })
    }
    pub fn next_office_deadline(&self) -> Result<Option<i64>> {
        self.read(|conn| {
            Ok(conn.prepare_cached("SELECT MIN(MIN(paid_through_filetime,bill_at_filetime)) FROM office_rent_periods")?.query_row([],
                |r| r.get(0),
            )?)
        })
    }
    pub fn pay_character_bill(&self, character: i64, bill: i64, now: i64) -> Result<BillPaid> {
        self.bill_edit(move |tx| {
            let from = character_party(tx, character)?;
            settle(tx, bill, character, from, character, now)
        })
    }
    pub fn pay_corporation_bill(
        &self,
        character: i64,
        corporation: i64,
        debtor: i64,
        bill: i64,
        key: i64,
        now: i64,
    ) -> Result<BillPaid> {
        self.bill_edit(move |tx| {
            let who = super::player_corporations::standing(tx, character)?;
            if who.corporation != corporation || debtor != corporation {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            super::player_corporations::require_role(
                &who,
                super::player_corporations::ROLE_ACCOUNTANT,
                "CrpAccessDenied",
            )?;
            let from = division_party(tx, corporation, key)?;
            settle(tx, bill, debtor, from, character, now)
        })
    }
    /// One owner's wishes for paying bills automatically, as the wallet window shows them.
    pub fn set_autopay(&self, character: i64, owner: i64, settings: Vec<(i64, i64)>) -> Result<()> {
        self.bill_edit(move |tx| {
            if owner != character {
                let who = super::player_corporations::standing(tx, character)?;
                if who.corporation != owner {
                    return Err(Error::Refused("CrpAccessDenied"));
                }
                super::player_corporations::require_role(
                    &who,
                    super::player_corporations::ROLE_ACCOUNTANT,
                    "CrpAccessDenied",
                )?;
            }
            if settings.iter().any(|&(setting, value)| {
                if setting == AUTOPAY_DIVISION {
                    !(1000..=1006).contains(&value)
                } else {
                    !(0..=1).contains(&value) || !(1..=6).contains(&setting)
                }
            }) {
                return Err(Error::Invalid("automatic payment settings"));
            }
            tx.prepare_cached("DELETE FROM owner_autopay_settings WHERE owner_id=?1")?.execute([owner],
            )?;
            for (setting, value) in settings {
                tx.prepare_cached("INSERT INTO owner_autopay_settings VALUES(?1,?2,?3)")?.execute(params![owner, setting, value],
                )?;
            }
            Ok(())
        })
    }
}
fn settle(
    tx: &Transaction<'_>,
    bill: i64,
    debtor: i64,
    from: Party,
    actor: i64,
    now: i64,
) -> Result<BillPaid> {
    let row: Option<(i64, i64, i64, Option<i64>)> = tx
        .prepare_cached("SELECT debtor_id,creditor_id,amount_minor,paid_filetime FROM owner_bills WHERE bill_id=?1 AND cancelled_filetime IS NULL")?.query_row([bill],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (owed_by, creditor, amount, paid) = row.ok_or(Error::NotFound)?;
    if owed_by != debtor || paid.is_some() {
        return Err(Error::NotFound);
    }
    let to = if (1_000_000..2_000_000).contains(&creditor) {
        sink_party(creditor)
    } else if crucysian_domain::ids::is_player_organisation(creditor) {
        division_party(tx, creditor, crucysian_domain::ids::MASTER_ACCOUNT_KEY)?
    } else {
        character_party(tx, creditor)?
    };
    let (debtor_after, creditor_after) = ledger_move(
        tx,
        from,
        to,
        LedgerEntry {
            ref_type: REF_OFFICE_RENTAL,
            amount_minor: amount,
            reference: Some(bill),
            reason: None,
            actor,
            now,
        },
    )?;
    tx.prepare_cached("UPDATE owner_bills SET paid_filetime=?2 WHERE bill_id=?1 AND cancelled_filetime IS NULL")?.execute(params![bill, now],
    )?;
    Ok(BillPaid {
        debtor,
        creditor,
        debtor_after,
        creditor_after,
    })
}

/// One statement per read. Column order matches the server's wire column lists.
pub mod queries {
    pub const BILLS_OWED: &str = "SELECT bill_id,bill_type,amount_minor/100.0,due_filetime,debtor_id,creditor_id,interest,external_id,external_id2 FROM owner_bills WHERE debtor_id=?1 AND paid_filetime IS NULL AND cancelled_filetime IS NULL ORDER BY due_filetime";
    pub const BILLS_RECEIVABLE: &str = "SELECT bill_id,bill_type,amount_minor/100.0,due_filetime,debtor_id,creditor_id,interest,external_id,external_id2 FROM owner_bills WHERE creditor_id=?1 AND paid_filetime IS NULL AND cancelled_filetime IS NULL ORDER BY due_filetime";
    pub const BILL_AMOUNT: &str = "SELECT amount_minor/100.0 FROM owner_bills WHERE bill_id=?1";
    pub const AUTOPAY: &str = "SELECT setting,value FROM owner_autopay_settings WHERE owner_id=?1";
}
