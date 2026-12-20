//! A corporation sponsors one working yard. This board is only intent.
//! The authority for every payment and for restoring a project after a
//! restart is the CEO's ordinary division journal, never a local receipt.
use super::*;
use crate::{inventory, settings::Settings};
use std::collections::HashSet;

const KEEP: i64 = 300_000;
const LIMIT: i64 = 2_500_000;
const DAY: u64 = 86_400;
const DIVISION: i64 = corp::LAST_DIVISION;
pub(crate) const DESTROYERS: [i64; 4] = [16237, 16239, 16241, 16243];

pub(crate) fn enabled(s: &Settings) -> bool {
    s.pool_shipyards
        && s.cooperation
        && s.corporations
        && s.manufacturing
        && s.hauling
        && s.buys()
        && s.sells()
}

fn contribution(spare: f64) -> i64 {
    if !spare.is_finite() || spare <= KEEP as f64 {
        return 0;
    }
    ((spare as i64 - KEEP) / 5 * 2).min(LIMIT) / 1000 * 1000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Charter {
    pub builder: i64,
    pub blueprint: i64,
    pub source: i64,
    pub target: i64,
}
impl Charter {
    fn label(self) -> String {
        format!(
            "Shipyard {} {} {} {}",
            self.blueprint, self.builder, self.source, self.target
        )
    }
    fn parse(reason: &str) -> Option<Self> {
        let mut parts = reason.strip_prefix("Shipyard ")?.split(' ');
        let v = Self {
            blueprint: parts.next()?.parse().ok()?,
            builder: parts.next()?.parse().ok()?,
            source: parts.next()?.parse().ok()?,
            target: parts.next()?.parse().ok()?,
        };
        (DESTROYERS.contains(&v.blueprint)
            && v.builder > 0
            && v.source > 0
            && (7_000_000..=15_000_000).contains(&v.target)
            && reason == v.label())
        .then_some(v)
    }
}
#[derive(Clone, Copy)]
struct Bid {
    plan: Charter,
    region: i64,
    score: i64,
    max_yards: usize,
    until: u64,
}

#[derive(Default)]
pub(super) struct Yards {
    bids: HashMap<i64, Bid>,
    funds: HashMap<i64, Fund>,
    pledges: HashMap<i64, HashMap<i64, (i64, u64)>>,
}
#[derive(Default)]
struct Fund {
    plan: Option<Charter>,
    region: i64,
    checked_until: u64,
    balance: i64,
    // Count each requested contribution against the shortfall until a
    // subsequent journal reading. Do not retry a transfer on a lost reply.
    claims: HashMap<i64, (i64, u64)>,
    members: HashSet<i64>,
    paid: bool,
    blocked: bool,
    next_read: u64,
}
impl Fund {
    fn remaining(&self) -> i64 {
        self.plan.map_or(0, |p| {
            (p.target - self.balance - self.claims.values().map(|c| c.0).sum::<i64>()).max(0)
        })
    }
    fn claim(&mut self, character: i64, amount: i64, at: u64) -> Option<(Charter, i64)> {
        let p = self.plan?;
        if self.paid
            || self.blocked
            || at >= self.checked_until
            || !self.members.contains(&character)
            || character == p.builder
            || self.claims.contains_key(&character)
        {
            return None;
        }
        let accepted = amount.min(self.remaining()).min(LIMIT);
        if accepted <= 0 {
            return None;
        }
        self.claims.insert(character, (accepted, at));
        Some((p, accepted))
    }
}

impl Yards {
    fn choose(&self, corp: i64, at: u64, members: &HashSet<i64>) -> Option<Bid> {
        let pledges = self.pledges.get(&corp)?;
        let total: i64 = pledges
            .iter()
            .filter(|(id, (_, until))| members.contains(id) && *until > at)
            .map(|(_, v)| v.0)
            .sum();
        let mut winner = None;
        for (&id, b) in &self.bids {
            if b.until <= at
                || !members.contains(&id)
                || total - pledges.get(&id).map_or(0, |v| v.0) < b.plan.target
            {
                continue;
            }
            let count = self
                .funds
                .values()
                .filter(|f| {
                    !f.blocked
                        && f.region == b.region
                        && f.plan.is_some_and(|p| p.blueprint == b.plan.blueprint)
                })
                .count();
            if count >= b.max_yards {
                continue;
            }
            let score = b.score - count as i64 * 100;
            if winner.is_none_or(|(v, _)| score > v) {
                winner = Some((score, *b))
            }
        }
        winner.map(|(_, b)| b)
    }
}
impl Network {
    pub(crate) fn accepting(&self, corp: i64) -> bool {
        self.yards
            .lock()
            .unwrap()
            .funds
            .get(&corp)
            .is_none_or(|f| !f.blocked && f.plan.is_none())
    }
    pub(crate) fn nominate(&self, plan: Charter, region: i64, buyers: usize, score: i64, at: u64) {
        if buyers == 0 || Charter::parse(&plan.label()) != Some(plan) {
            return;
        }
        self.yards.lock().unwrap().bids.insert(
            plan.builder,
            Bid {
                plan,
                region,
                max_yards: buyers.div_ceil(3).clamp(1, 6),
                score,
                until: at + 1800,
            },
        );
    }
    pub(crate) fn funded(&self, corp: i64, character: i64) -> Option<Charter> {
        let y = self.yards.lock().unwrap();
        let f = y.funds.get(&corp)?;
        f.plan
            .filter(|p| p.builder == character && f.paid && !f.blocked)
    }
}

#[derive(Default, Debug)]
struct Books {
    plan: Option<Charter>,
    deposits: i64,
    paid: bool,
}
impl Books {
    fn line(
        &mut self,
        p: Charter,
        from: i64,
        to: i64,
        amount: f64,
        corp: i64,
        member: bool,
    ) -> bool {
        if !amount.is_finite() || amount.fract() != 0. || self.plan.is_some_and(|v| v != p) {
            return false;
        }
        self.plan = Some(p);
        if from == corp
            && to == p.builder
            && amount == -(p.target as f64)
            && !self.paid
            && self.deposits == 0
        {
            // Newest first. A withdrawal after the goal was reached closes
            // the campaign even if the client never received the answer.
            self.paid = true;
            return true;
        }
        if to != corp || !member || from == p.builder || !(1.0..=LIMIT as f64).contains(&amount) {
            return false;
        }
        self.deposits += amount as i64;
        self.deposits <= p.target
    }
    fn matches(&self, balance: f64) -> bool {
        if self.paid {
            self.plan
                .is_some_and(|p| self.deposits == p.target && balance == 0.)
        } else {
            balance == self.deposits as f64
        }
    }
}

impl Pilot<'_> {
    pub(super) async fn contribute(&mut self, me: &Session) -> Result<()> {
        let at = now();
        if self.memory.social.next_gift > at || !self.still_here(me) || self.fit.ty == 670 {
            return Ok(());
        }
        self.memory.social.next_gift = at + 150 + mix(me.character as u64 ^ at) % 90;
        if self.memory.factory.funded_project() {
            return Ok(());
        }
        let available = contribution(self.trading_cash(self.cash()));
        if available == 0 {
            return Ok(());
        }
        let board = &self.w.fleet.network.yards;
        {
            let mut y = board.lock().unwrap();
            y.pledges
                .entry(me.corp)
                .or_default()
                .insert(me.character, (available, at + 1200));
            if !y.funds.get(&me.corp).is_some_and(|f| {
                !f.blocked
                    && !f.paid
                    && f.checked_until > at
                    && f.remaining() > 0
                    && f.members.contains(&me.character)
                    && f.plan.is_some_and(|p| p.builder != me.character)
            }) {
                return Ok(());
            }
        }
        let cash = inventory::wallet(self.c, self.record).await?;
        if !self.still_here(me) {
            return Ok(());
        }
        let amount = contribution(self.trading_cash(cash));
        let Some((plan, gift)) = board
            .lock()
            .unwrap()
            .funds
            .get_mut(&me.corp)
            .and_then(|f| f.claim(me.character, amount, now()))
        else {
            return Ok(());
        };
        self.memory.social.next_gift = now() + DAY / 4;
        self.c
            .service(
                "account",
                "GiveCash",
                vec![I(me.corp), F(gift as f64), Text(plan.label()), I(DIVISION)],
            )
            .await?;
        inventory::wallet(self.c, self.record).await?;
        self.record.event(format!(
            "Contributed {gift} ISK to the corporation's {}",
            self.w.chart.name(plan.blueprint)
        ));
        Ok(())
    }

    async fn yard_books(&mut self, me: &Session, members: &HashSet<i64>) -> Result<Option<Books>> {
        let balance = self
            .c
            .service("account", "GetCashBalance", vec![B(true), I(DIVISION)])
            .await?
            .root()
            .float();
        let Some(balance) = balance.filter(|n| (0.0..=15_000_000.).contains(n)) else {
            return Ok(None);
        };
        let mut data = Books::default();
        let mut cursor = None;
        for _ in 0..16 {
            if !self.still_here(me) {
                return Ok(None);
            }
            let page = self
                .c
                .service(
                    "account",
                    "GetJournal",
                    vec![
                        I(DIVISION),
                        Nil,
                        Nil,
                        B(true),
                        cursor.map(I).unwrap_or(Nil),
                        B(true),
                    ],
                )
                .await?;
            let mut count = 0;
            for row in page.rows() {
                let (Some(id), Some(p), Some(from), Some(to), Some(amount)) = (
                    row.int("transactionID"),
                    row.text("description").and_then(Charter::parse),
                    row.int("ownerID1"),
                    row.int("ownerID2"),
                    row.num("amount"),
                ) else {
                    return Ok(None);
                };
                if cursor.is_some_and(|v| id >= v)
                    || !members.contains(&p.builder)
                    || !self.w.chart.station_system.contains_key(&p.source)
                    || !data.line(p, from, to, amount, me.corp, members.contains(&from))
                {
                    return Ok(None);
                }
                cursor = Some(id);
                count += 1;
            }
            if count < 25 {
                return Ok(data.matches(balance).then_some(data));
            }
        }
        Ok(None)
    }

    pub(super) async fn board_meeting(&mut self, me: &Session, company: Company) -> Result<()> {
        let at = now();
        if company.members < 2 || !self.still_here(me) || self.memory.social.founded != me.corp {
            return Ok(());
        }
        let board = &self.w.fleet.network.yards;
        {
            let mut y = board.lock().unwrap();
            let f = y.funds.entry(me.corp).or_default();
            if f.paid || f.next_read > at {
                return Ok(());
            }
            // Close new reservations while reading the ledger. Leave any
            // recently submitted deposits alone until their replies settle.
            if f.claims.values().any(|v| v.1 + 60 > at) {
                return Ok(());
            }
            f.checked_until = 0;
            f.next_read = at + 120;
        }
        let roster = self
            .c
            .bound(CORP, "GetMemberTrackingInfoSimple", vec![])
            .await?;
        let members = roster
            .rows()
            .filter(|r| r.int("corporationID") == Some(me.corp))
            .filter_map(|r| r.int("characterID"))
            .collect::<HashSet<_>>();
        let managed =
            members.len() == company.members as usize && members.contains(&me.character) && {
                let known = self.w.fleet.known.lock().unwrap();
                members.iter().all(|id| known.contains_key(id))
            };
        if !managed || !self.still_here(me) {
            return Ok(());
        }
        let Some(books) = self.yard_books(me, &members).await? else {
            let mut y = board.lock().unwrap();
            let f = y.funds.entry(me.corp).or_default();
            f.blocked = true;
            f.next_read = at + 900;
            return Ok(());
        };
        if !self.still_here(me) {
            return Ok(());
        }
        let plan = {
            let mut y = board.lock().unwrap();
            let bid = if books.plan.is_none() {
                y.choose(me.corp, at, &members)
            } else {
                None
            };
            let f = y.funds.entry(me.corp).or_default();
            f.blocked = false;
            if let Some(b) = bid {
                f.region = b.region;
                self.record.event(format!(
                    "Corporation saving {} ISK for {}",
                    b.plan.target,
                    self.w.chart.name(b.plan.blueprint)
                ));
            }
            f.plan = books.plan.or(bid.map(|b| b.plan));
            f.claims.clear();
            f.balance = books.deposits;
            f.members = members;
            f.paid = books.paid;
            f.checked_until = now() + 900;
            let Some(p) = f.plan else {
                f.next_read = now() + 480;
                return Ok(());
            };
            if let Some(system) = self
                .w
                .chart
                .station_system
                .get(&p.source)
                .and_then(|s| self.w.chart.systems.get(s))
            {
                f.region = system.region;
            }
            if f.paid || f.balance != p.target {
                return Ok(());
            }
            p
        };
        // Demand a fresh member row and an active, managed pilot before
        // paying the industrialist. The division may contain no other ISK.
        let member = self
            .c
            .bound(CORP, "GetMember", vec![I(plan.builder)])
            .await?;
        let active = self.w.fleet.online_character(plan.builder);
        if !active
            || !self.still_here(me)
            || organization::member_corp(member.root(), plan.builder) != Some(me.corp)
        {
            return Ok(());
        }
        self.c
            .service(
                "account",
                "GiveCashFromCorpAccount",
                vec![
                    I(plan.builder),
                    F(plan.target as f64),
                    I(DIVISION),
                    Nil,
                    Text(plan.label()),
                ],
            )
            .await?;
        // Only the following ledger observation can authorise production.
        self.memory.social.next_meeting = now() + 45;
        board
            .lock()
            .unwrap()
            .funds
            .entry(me.corp)
            .or_default()
            .next_read = 0;
        self.record.event(format!(
            "Corporation paid {} ISK for {} and supplies",
            plan.target,
            self.w.chart.name(plan.blueprint)
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plan() -> Charter {
        Charter {
            builder: 1,
            blueprint: 16239,
            source: 60000001,
            target: 10_000_000,
        }
    }
    #[test]
    fn a_preexisting_balance_mixed_money_or_a_second_withdrawal_is_never_available() {
        let p = plan();
        assert_eq!(Charter::parse(&p.label()), Some(p));
        assert!(Charter::parse("Shipyard 16239 1 60000001 10000000 forged").is_none());
        assert!(Charter::parse("Shipyard 16239 1 60000001 100000000").is_none());
        assert!(!Books::default().matches(1.));
        for (from, to, n, eligible) in [
            (2, 10, 1., false),
            (1, 10, 1., true),
            (2, 10, 1.5, true),
            (2, 11, 1., true),
            (10, 2, -10000000., true),
            (2, 10, 2500001., true),
        ] {
            assert!(!Books::default().line(p, from, to, n, 10, eligible));
        }
        let mut ledger = Books::default();
        assert!(ledger.line(p, 10, 1, -10000000., 10, true));
        assert!(!ledger.line(p, 10, 1, -10000000., 10, true));
        assert!(!ledger.matches(0.));
        for donor in 2..=5 {
            assert!(ledger.line(p, donor, 10, 2500000., 10, true));
        }
        assert!(ledger.matches(0.) && ledger.paid);
        assert!(!ledger.matches(1.));
        assert!(!ledger.line(Charter { builder: 7, ..p }, 2, 10, 100., 10, true));
    }
    #[test]
    fn reserve_and_shared_claims_include_unanswered_deposits() {
        assert_eq!(contribution(KEEP as f64), 0);
        assert_eq!(contribution(1_300_000.), 400_000);
        assert_eq!(contribution(30_000_000.), LIMIT);
        assert_eq!(contribution(f64::INFINITY), 0);
        let mut f = Fund {
            plan: Some(plan()),
            balance: 8_800_000,
            checked_until: 150,
            members: HashSet::from([1, 2, 3, 4]),
            ..Default::default()
        };
        assert!(f.claim(1, 1_000, 1).is_none());
        assert!(f.claim(2, 1_000, 151).is_none());
        assert!(f.claim(5, 1_000, 1).is_none());
        assert_eq!(f.claim(2, 900_000, 1), Some((plan(), 900_000)));
        assert!(f.claim(2, 100_000, 3).is_none());
        assert_eq!(f.claim(3, 900_000, 4), Some((plan(), 300_000)));
        assert!(f.claim(4, 1_000, 4).is_none());
        f.claims.clear();
        f.paid = true;
        assert!(f.claim(4, 1_000, 5).is_none());
    }
    #[test]
    fn only_funded_local_demand_and_fresh_discretionary_pledges_open_a_yard() {
        let mut y = Yards::default();
        let b = Bid {
            plan: plan(),
            region: 3,
            score: 50,
            max_yards: 1,
            until: 100,
        };
        y.bids.insert(1, b);
        let members = HashSet::from([1, 2, 3, 4, 5, 6]);
        for i in 1..=4 {
            y.pledges.entry(10).or_default().insert(i, (LIMIT, 50));
        }
        assert!(y.choose(10, 1, &members).is_none());
        y.pledges.get_mut(&10).unwrap().insert(5, (LIMIT, 50));
        assert_eq!(y.choose(10, 1, &members).unwrap().plan, plan());
        assert!(y.choose(10, 51, &members).is_none());
        y.funds.insert(
            11,
            Fund {
                plan: Some(plan()),
                region: 3,
                ..Default::default()
            },
        );
        assert!(y.choose(10, 1, &members).is_none());
    }
}
