//! Small, voluntary pilot-to-pilot transfers toward a quoted replacement.
//! This is a list of needs, never a pooled wallet. Only the recipients' own
//! wallet and hangar readings establish when they can actually buy and board.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
struct Need {
    system: i64,
    /// Lower bound on funds already observed or confirmed by GiveCash.
    /// Only used to limit donations. The buyer always queries its wallet.
    funded: f64,
    remaining: i64,
    opened: u64,
    refreshed: u64,
    started: bool,
    pending: Option<Gift>,
}
#[derive(Default)]
pub struct Rescue {
    needs: BTreeMap<i64, Need>,
    sequence: u64,
}

#[derive(Clone, Copy, Debug)]
struct Gift {
    id: u64,
    recipient: i64,
    amount: i64,
    sent: u64,
    before: f64,
}

/// Whole ISK needed to leave 12% in the buyer's wallet. Calculate in cents
/// to avoid a second gift for a rounding error at the affordability boundary.
fn shortfall(price: f64, wallet: f64) -> i64 {
    if !price.is_finite() || !wallet.is_finite() || price <= 0. || wallet < 0. {
        return 0;
    }
    let price = (price * 100.).round() as i64;
    let wallet = (wallet * 100.).round() as i64;
    let gap = (i128::from(price) * 100 - i128::from(wallet) * 88).max(0);
    let whole = (gap + 8799) / 8800;
    if whole <= 150_000 { whole as i64 } else { 0 }
}

fn contribution(wallet: f64) -> i64 {
    if !wallet.is_finite() || wallet < 3000. {
        return 0;
    }
    (wallet * 0.20).floor().min(40_000.) as i64
}

impl Rescue {
    pub fn clear(&mut self, who: i64) {
        // Disconnecting withdraws the request but cannot cancel a GiveCash
        // already sent by another pilot. Keep its reservation for a rejoin.
        if let Some(n) = self.needs.get_mut(&who)
            && let Some(gift) = n.pending
        {
            n.remaining = 0;
            n.refreshed = n.refreshed.max(gift.sent);
            return;
        }
        self.needs.remove(&who);
    }
    fn request(&mut self, at: u64, who: i64, system: i64, price: f64, wallet: f64) -> i64 {
        let gap = shortfall(price, wallet);
        if gap == 0 {
            self.clear(who);
            return 0;
        }
        if self.needs.get(&who).is_some_and(|n| {
            at.saturating_sub(n.refreshed) >= 150
                && n.pending.is_none_or(|g| at.saturating_sub(g.sent) >= 120)
        }) {
            self.needs.remove(&who);
        }
        let item = self.needs.entry(who).or_insert(Need {
            system,
            funded: wallet,
            remaining: gap,
            opened: at,
            refreshed: at,
            started: false,
            pending: None,
        });
        item.refreshed = at;
        item.system = system;
        item.funded = item.funded.max(wallet);
        // A lost reply is ambiguous. Only a new recipient wallet read after
        // the call has timed out may release that reservation.
        if item
            .pending
            .is_some_and(|g| at.saturating_sub(g.sent) >= 120)
        {
            item.pending = None;
        }
        let promised = item.pending.map_or(item.funded, |gift| {
            item.funded.max(gift.before + gift.amount as f64)
        });
        item.remaining = shortfall(price, promised);
        item.remaining
    }
    fn offer(&mut self, at: u64, from: i64, system: i64, amount: i64) -> Option<Gift> {
        if amount <= 0 {
            return None;
        }
        self.needs.retain(|_, n| {
            at.saturating_sub(n.refreshed) < 150
                || n.pending.is_some_and(|g| at.saturating_sub(g.sent) < 120)
        });
        // Finish funding a real replacement before starting another one.
        let (&id, n) = self
            .needs
            .iter_mut()
            .filter(|(id, n)| **id != from && n.remaining > 0 && n.pending.is_none())
            .min_by_key(|(id, n)| {
                (
                    !n.started,
                    n.system != system,
                    n.remaining > amount,
                    n.opened,
                    **id,
                )
            })?;
        self.sequence = self.sequence.wrapping_add(1);
        let gift = Gift {
            id: self.sequence,
            recipient: id,
            amount: amount.min(n.remaining),
            before: n.funded,
            sent: at,
        };
        n.remaining -= gift.amount;
        n.pending = Some(gift);
        Some(gift)
    }

    fn finish(&mut self, gift: Gift, paid: bool) {
        let Some(n) = self.needs.get_mut(&gift.recipient) else {
            return;
        };
        if n.pending.is_none_or(|active| active.id != gift.id) {
            return;
        }
        n.pending = None;
        if paid {
            n.started = true;
            n.funded = n.funded.max(gift.before + gift.amount as f64);
        } else {
            // The server explicitly refused. Await the next wallet/quote
            // pair rather than assuming the old amount is still wanted.
            n.remaining = 0;
        }
    }
}

impl Pilot<'_> {
    pub fn clear_request(&self) {
        self.w
            .fleet
            .rescues
            .lock()
            .unwrap()
            .clear(self.c.session.character);
    }
    pub fn request_help(&self, quoted: f64) -> i64 {
        if !self.w.settings.cooperation
            || !self.w.settings.buys()
            || self.record.interrupted()
            || self.fit.ty != 670
            || self.c.session.station == 0
            || self.memory.end_shift
        {
            self.clear_request();
            return 0;
        }
        let wallet = self.cash();
        self.w.fleet.rescues.lock().unwrap().request(
            now(),
            self.c.session.character,
            self.c.session.system,
            quoted,
            wallet,
        )
    }
    pub async fn assist(&mut self) -> Result<()> {
        let at = now();
        if !self.w.settings.cooperation
            || !self.w.settings.buys()
            || self.memory.work.aid_after > at
            || self.record.interrupted()
            || self.fit.ty == 670
            || self.fit.damaged
            || self.memory.end_shift
        {
            return Ok(());
        }
        if contribution(self.cash()) == 0 {
            return Ok(());
        }
        self.memory.work.aid_after = at + 90;
        if !self
            .w
            .fleet
            .rescues
            .lock()
            .unwrap()
            .needs
            .values()
            .any(|n| n.remaining > 0 && n.pending.is_none() && at.saturating_sub(n.refreshed) < 150)
        {
            return Ok(());
        }
        let before = inventory::wallet(self.c, self.record).await?;
        if self.record.interrupted() {
            return Ok(());
        }
        let target = self.w.fleet.rescues.lock().unwrap().offer(
            now(),
            self.c.session.character,
            self.c.session.system,
            contribution(before),
        );
        let Some(gift) = target else {
            return Ok(());
        };
        self.memory.work.aid_after = at + 1200;
        use crate::wire::Arg::*;
        let result = self
            .c
            .service(
                "account",
                "GiveCash",
                vec![
                    I(gift.recipient),
                    I(gift.amount),
                    Text("Replacement ship".into()),
                ],
            )
            .await;
        if result.is_ok()
            || result
                .as_ref()
                .is_err_and(|e| e.downcast_ref::<Refused>().is_some())
        {
            self.w
                .fleet
                .rescues
                .lock()
                .unwrap()
                .finish(gift, result.is_ok());
        }
        result?;
        inventory::wallet(self.c, self.record).await?;
        self.record.event(format!(
            "Contributed {} ISK toward a replacement ship",
            gift.amount
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn contributions_share_one_shortfall_and_preserve_the_buyers_reserve() {
        let mut r = Rescue::default();
        assert_eq!(r.request(20, 6, 2, 5400., 500.), 5637);
        assert!(r.offer(21, 6, 2, 6000).is_none());
        let gift = r.offer(22, 7, 2, 2000).unwrap();
        assert_eq!((gift.recipient, gift.amount), (6, 2000));
        assert!(r.offer(22, 8, 2, 6000).is_none());
        assert_eq!(r.request(23, 6, 2, 5400., 500.), 3637);
        r.finish(gift, true);
        r.request(24, 1, 3, 5400., 100.);
        let rest = r.offer(25, 8, 3, 4000).unwrap();
        assert_eq!((rest.recipient, rest.amount), (6, 3637));
        r.finish(rest, true);
        let next = r.offer(26, 9, 3, 500).unwrap();
        assert_eq!((next.recipient, next.amount), (1, 500));
        assert_eq!(r.request(85, 6, 2, 5400., 500.), 0);
        assert_eq!(r.request(88, 6, 2, 5400., 6137.), 0);
        assert!(r.offer(175, 7, 3, 1000).is_none());
    }
    #[test]
    fn unconfirmed_help_is_retried_from_the_recipient_wallet_only() {
        let mut r = Rescue::default();
        assert_eq!(contribution(2900.), 0);
        assert_eq!(contribution(4000.), 800);
        assert_eq!(contribution(1e9), 40_000);
        assert_eq!(r.request(42, 3, 5, 880., 50.), 950);
        let unknown = r.offer(43, 5, 5, 4000).unwrap();
        assert_eq!(unknown.amount, 950);
        assert!(r.offer(44, 6, 5, 4000).is_none());
        assert_eq!(r.request(100, 3, 5, 880., 120.), 0);
        assert_eq!(r.request(165, 3, 5, 880., 120.), 880);
        let retry = r.offer(166, 5, 5, 4000).unwrap();
        assert_eq!(retry.amount, 880);
        r.finish(unknown, true);
        r.finish(retry, false);
        assert!(r.offer(167, 8, 5, 4000).is_none());
        assert_eq!(r.request(168, 3, 5, 880., 220.), 780);
        r.clear(3);
        assert!(r.offer(169, 8, 5, 4000).is_none());
    }

    #[test]
    fn disconnect_does_not_cancel_an_in_flight_transfer() {
        let mut r = Rescue::default();
        r.request(100, 3, 5, 880., 0.);
        let sent = r.offer(245, 4, 5, 700).unwrap();
        assert!(r.offer(251, 5, 5, 1000).is_none());
        r.clear(3);
        assert_eq!(r.request(256, 3, 5, 880., 0.), 300);
        assert!(r.offer(257, 5, 5, 1000).is_none());
        r.finish(sent, true);
        let rest = r.offer(258, 5, 5, 1000).unwrap();
        assert_eq!(rest.amount, 300);
        r.finish(rest, true);
        assert!(r.offer(259, 6, 5, 1000).is_none());
        // A later loss is a separate request based on the new wallet.
        assert_eq!(r.request(600, 3, 5, 880., 0.), 1000);
    }

    #[test]
    fn confirmed_gift_cannot_be_counted_twice_by_a_crossed_balance_update() {
        let mut r = Rescue::default();
        r.request(100, 3, 5, 880., 50.);
        let sent = r.offer(101, 4, 5, 600).unwrap();
        assert_eq!(r.request(103, 3, 5, 880., 650.), 350);
        r.finish(sent, true);
        assert_eq!(r.request(210, 3, 5, 880., 50.), 350);
        assert_eq!(r.offer(211, 5, 5, 800).unwrap().amount, 350);
    }

    #[test]
    fn shortfall_uses_market_cents_and_a_whole_isk_gift() {
        assert_eq!(shortfall(88., 100.), 0);
        assert_eq!(shortfall(88.01, 100.), 1);
        assert_eq!(shortfall(88., 98.99), 2);
        assert_eq!(shortfall(132_000., 0.), 150_000);
        assert_eq!(shortfall(132_000.01, 0.), 0);
        assert_eq!(shortfall(f64::NAN, 50.), 0);
    }
}
