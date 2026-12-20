//! Shared public market observations. There is no notification when a stranger
//! lists something. Sweep summaries once per region, prioritise changed volumes
//! as well as prices, then inspect actual station books including older offers.
use super::*;
use crate::wire::Node;
use std::collections::{BTreeMap, HashSet, VecDeque};

#[derive(Clone, Copy, Debug, Default)]
pub struct Order {
    pub id: i64,
    pub ty: i64,
    pub station: i64,
    pub system: i64,
    pub cents: i64,
    pub quantity: i64,
    pub min: i64,
    pub range: i64,
    pub date: i64,
    pub days: i64,
    pub bid: bool,
    // Only personal orders report escrow. A public quote never qualifies.
    pub(crate) funded_in_full: bool,
}
impl Order {
    fn issued_at(self) -> u64 {
        (self.date / 10_000_000 - 11_644_473_600).max(0) as u64
    }
    pub(crate) fn expires_at(self) -> u64 {
        self.issued_at()
            .saturating_add((self.days.max(0) as u64).saturating_mul(86_400))
    }
    pub(super) fn age(self, at: u64) -> u64 {
        at.saturating_sub(self.issued_at())
    }
    pub(crate) fn active(self, at: u64) -> bool {
        // The public service can still expose an open row during expiry
        // cleanup. Matching ignores it as soon as its duration elapses.
        self.stock() || (self.days > 0 && at < self.expires_at())
    }
    pub fn stock(self) -> bool {
        self.days > 90
    }
    pub fn price(self) -> f64 {
        self.cents as f64 / 100.
    }
    pub fn usable(self) -> bool {
        self.cents > 0 && self.quantity > 0 && self.min <= self.quantity && self.station > 0
    }
    pub fn count(self, want: i64) -> i64 {
        let n = want.min(self.quantity);
        if n < self.min { 0 } else { n }
    }
    /// Public books are regional. Range is measured from the station
    /// where the seller holds the goods, not from the pilot viewing them.
    pub(super) fn reaches(
        self,
        station: i64,
        system: i64,
        within: impl FnOnce(u8) -> bool,
    ) -> bool {
        self.station == station
            || self.range == 32767
            || (self.range >= 0 && self.system == system)
            || (self.range > 0 && self.range < 32767 && within(self.range.min(96) as u8))
    }
}
fn orders(items: Node<'_>, personal: bool) -> Vec<Order> {
    items
        .items()
        .filter_map(|n| {
            let r = n.row()?;
            let qty = r.int("volRemaining")?;
            let price = r.num("price")?;
            if !price.is_finite() {
                return None;
            }
            let bid = r.int("bid")? != 0;
            let o = Order {
                id: r.int("orderID")?,
                ty: r.int("typeID")?,
                station: r.int("stationID")?,
                system: r.int("solarSystemID")?,
                cents: (price * 100.).round() as i64,
                quantity: qty,
                // Only the buyer can require a minimum lot. Our immediate
                // purchases use a minimum of one.
                min: if bid {
                    r.int("minVolume")?.clamp(1, qty.max(1))
                } else {
                    1
                },
                range: r.int("range")?,
                date: r.int("issueDate")?,
                days: r.int("duration")?,
                bid,
                funded_in_full: personal
                    && bid
                    && super::supply::intact(
                        qty,
                        cents(price),
                        r.int("volEntered"),
                        r.num("escrow"),
                    ),
            };
            o.usable().then_some(o)
        })
        .collect()
}
#[derive(Default, Debug, Clone)]
pub struct Book {
    pub asks: Vec<Order>,
    pub bids: Vec<Order>,
}
impl Book {
    fn current(mut self, ty: i64, at: u64) -> Self {
        self.asks.retain(|o| o.ty == ty && !o.bid && o.active(at));
        self.bids.retain(|o| o.ty == ty && o.bid && o.active(at));
        self.asks
            .sort_unstable_by_key(|o| (o.cents, !o.stock(), o.date, o.id));
        self.bids
            .sort_unstable_by_key(|o| (-o.cents, !o.stock(), o.date, o.id));
        self
    }
    pub fn lowest(&self, station: i64) -> Option<Order> {
        self.asks.iter().find(|o| o.station == station).copied()
    }
    pub fn max_payment(&self, base: f64, history: Option<f64>) -> f64 {
        // A change in another listing cannot set its own reference price.
        // Prefer a visible seeded quote. Use historical turnover only within
        // a conservative band around an independent anchor when available.
        let stock = self
            .asks
            .iter()
            .filter(|o| o.stock())
            .map(|o| o.price())
            .min_by(f64::total_cmp);
        let reference = stock.or_else(|| (base.is_finite() && base > 0.).then_some(base));
        let raw = match (reference, history) {
            (Some(r), Some(h)) => h.clamp(r * 0.85, r * 1.15),
            (Some(r), None) => r,
            (None, Some(h)) => h.min(200_000.),
            (None, None) => self
                .bids
                .iter()
                .filter(|o| o.stock())
                .map(|o| o.price() * 0.93)
                .max_by(f64::total_cmp)
                .unwrap_or(0.),
        };
        if raw.is_finite() && raw > 0. {
            (raw * 108.).floor() / 100.
        } else {
            0.
        }
    }
}
pub async fn read(c: &mut Client, ty: i64) -> Result<Book> {
    let reply = c.service(MARKET, "GetOrders", vec![I(ty)]).await?;
    let book = Book {
        asks: orders(reply.root().index(0).context("No sell book")?, false),
        bids: orders(reply.root().index(1).context("No buy book")?, false),
    };
    Ok(book.current(ty, now()))
}
pub async fn own(c: &mut Client) -> Result<Vec<Order>> {
    Ok(orders(
        c.service(MARKET, "GetCharOrders", vec![]).await?.root(),
        true,
    ))
}
pub async fn history(c: &mut Client, ty: i64) -> Result<Option<f64>> {
    let reply = c.service(MARKET, "GetNewPriceHistory", vec![I(ty)]).await?;
    let mut prices: Vec<_> = reply
        .rows()
        .filter(|r| r.int("orders").unwrap_or(0) >= 2)
        .filter_map(|r| r.num("avgPrice"))
        .filter(|p| p.is_finite() && *p > 0.)
        .collect();
    if prices.len() < 2 {
        return Ok(None);
    }
    prices.sort_unstable_by(f64::total_cmp);
    Ok(prices.get(prices.len() / 2).copied())
}
type Quote = (i64, i64, i64);
type Summary = BTreeMap<i64, Quote>;
fn summary(data: Node<'_>) -> Summary {
    data.pairs()
        .filter_map(|(key, item)| {
            let r = item.row()?;
            let ty = key.integer()?;
            let cents = (r.num("price")? * 100.).round() as i64;
            Some((ty, (cents, r.int("volRemaining")?, r.int("stationID")?)))
        })
        .collect()
}

#[derive(Default)]
struct Scan {
    prices: Summary,
    shoppers: HashMap<i64, (i64, u64)>,
    check: VecDeque<i64>,
    urgent: VecDeque<i64>,
    queued: HashSet<i64>,
    offers: BTreeMap<i64, Vec<Order>>,
    materials: super::mining::Materials,
    shop_index: usize,
    next_shop: u64,
    cursor: i64,
    offset: usize,
    priority_run: u8,
    due: u64,
    observed: u64,
    next_read: u64,
}
impl Scan {
    /// Replace at most one ordinary scan every 75s in an active region.
    /// A region with no advertised print should incur no extra market calls.
    fn print_to_check(&mut self, at: u64) -> Option<i64> {
        const START: &[i64] = &[
            1074, 683, 684, 689, 936, 938, 939, 946, 955, 819, 834, 1112, 1130, 879, 785,
        ];
        if self.next_shop > at || self.observed == 0 || at.saturating_sub(self.observed) >= 90 {
            return None;
        }
        self.next_shop = at + 75;
        for _ in 0..START.len() {
            let ty = START[self.shop_index];
            self.shop_index = (self.shop_index + 1) % START.len();
            if self
                .prices
                .get(&ty)
                .is_some_and(|&(price, n, site)| price > 0 && n > 0 && site > 0)
            {
                return Some(ty);
            }
        }
        None
    }
    fn refresh(&mut self, prices: Summary) -> Vec<i64> {
        self.observed = now();
        let cold = self.prices.is_empty();
        let mut changed = Vec::new();
        for (&ty, &quote) in &prices {
            if !cold && self.prices.get(&ty) != Some(&quote) {
                changed.push(ty);
                self.offers.remove(&ty);
                if self.queued.insert(ty) {
                    self.urgent.push_back(ty);
                }
            }
        }
        changed.extend(
            self.prices
                .keys()
                .copied()
                .filter(|id| !prices.contains_key(id)),
        );
        self.offers.retain(|id, _| prices.contains_key(id));
        if cold {
            // An ordinary NPC seed uses fixed stock parcels. Odd totals often
            // reveal standing orders. Every type still gets its turn.
            let mut initial: Vec<_> = prices
                .iter()
                .map(|(&id, &(_, qty, _))| {
                    let priority = match id {
                        34..=40
                        | 1228..=1232
                        | 185
                        | 222
                        | 246
                        | 442
                        | 483
                        | 484
                        | 450
                        | 561..=563
                        | 25861 => 0,
                        // Seed asks come in parcels of 5,000. A 500-unit
                        // player listing is ordinary, even in a new region.
                        _ if qty % 5_000 != 0 => 1,
                        580..=610 | 672 | 11129 | 11132 | 11134 | 3300..=3500 => 2,
                        _ => 3,
                    };
                    (priority, id)
                })
                .collect();
            initial.sort_unstable();
            self.check = initial.into_iter().map(|(_, id)| id).collect();
        }
        self.prices = prices;
        changed
    }
    fn observe(&mut self, ty: i64, book: &Book, at: u64, listings: Vec<Order>) {
        self.materials.observe(ty, book, at);
        if listings.is_empty() {
            self.offers.remove(&ty);
        } else {
            self.offers.insert(ty, listings);
        }
    }
    fn next(&mut self) -> Option<i64> {
        // Save a third of each sweep for resting orders. A busy trading
        // hub must not starve smaller markets of a first observation.
        if self.priority_run < 2
            && let Some(id) = self.urgent.pop_front()
        {
            self.priority_run += 1;
            self.queued.remove(&id);
            return Some(id);
        }
        self.priority_run = 0;
        if self.check.is_empty() {
            self.check.extend(self.prices.keys());
        }
        self.check.pop_front().or_else(|| {
            let id = self.urgent.pop_front()?;
            self.queued.remove(&id);
            Some(id)
        })
    }
    fn opportunities(&mut self) -> Vec<Order> {
        use std::ops::Bound::{Excluded, Unbounded};
        if self.offers.is_empty() {
            return Vec::new();
        }
        let start = self.cursor;
        let mut batch = Vec::with_capacity(96);
        // Rotate both the type and station cursor. One heavily traded type
        // must neither starve distant stations nor balloon a pilot's scan.
        if self.offset > 0
            && let Some(orders) = self.offers.get(&start)
        {
            let first = self.offset.min(orders.len());
            let end = (first + 96).min(orders.len());
            batch.extend_from_slice(&orders[first..end]);
            if end < orders.len() {
                self.offset = end;
                return batch;
            }
        }
        let partial = self.offset != 0;
        self.offset = 0;
        for (&ty, orders) in self
            .offers
            .range((Excluded(start), Unbounded))
            .chain(self.offers.range(..=start))
        {
            if batch.len() >= 96 || partial && ty == start {
                break;
            }
            self.cursor = ty;
            let n = (96 - batch.len()).min(orders.len());
            batch.extend_from_slice(&orders[..n]);
            if n < orders.len() {
                self.offset = n;
                break;
            }
        }
        batch
    }
}
fn visible_offers(book: &Book, roster: &HashSet<i64>) -> Vec<Order> {
    let mut seen = HashSet::new();
    // NPC offers are useful for delivery only if an actual non-NPC bid
    // can pay the purchase price, tax and margin. A refreshed book and the
    // pilot's own wallet and route must still agree at purchase time.
    let ceiling = book
        .bids
        .iter()
        .find(|b| !b.stock() && !roster.contains(&b.id))
        .map_or(0, |o| o.cents);
    let mut offers = Vec::new();
    let mut supply = Vec::new();
    for &o in &book.asks {
        if !seen.insert(o.station) {
            continue;
        }
        if !o.stock() && !roster.contains(&o.id) {
            offers.push(o);
        } else if supply.len() < 4 && o.cents.saturating_mul(104) < ceiling.saturating_mul(100) {
            supply.push(o)
        }
    }
    offers.extend(supply);
    offers
}

const READERS: usize = 32;
const LIVE_SECONDS: u64 = 2;
type Key = (i64, i64);
fn stripe((region, ty): Key) -> usize {
    ((region as usize).wrapping_mul(31) ^ ty as usize) % READERS
}

// One read per stripe at a time. An order change can invalidate that read
// while the server is preparing its response. Never republish the old quote.
#[derive(Default)]
struct Books {
    entries: HashMap<Key, (u64, Arc<Book>)>,
    pending: [Option<Key>; READERS],
    first_sellers: HashMap<Key, (i64, u64)>,
}
impl Books {
    // Several stations may see the same empty regional book. Give one
    // seller time to free a slot and recheck its actual hangar. This does
    // not reserve any player order or prevent an immediate sale.
    fn begin_supply(&mut self, key: Key, book: &Arc<Book>, pilot: i64, at: u64) -> bool {
        if self
            .get(key, at, LIVE_SECONDS)
            .is_none_or(|b| !Arc::ptr_eq(&b, book))
            || self
                .first_sellers
                .get(&key)
                .is_some_and(|&(owner, until)| owner != pilot && at < until)
        {
            return false;
        }
        self.first_sellers.retain(|_, (_, until)| *until > at);
        self.first_sellers
            .insert(key, (pilot, at.saturating_add(15)));
        true
    }
    fn get(&self, key: Key, at: u64, lifetime: u64) -> Option<Arc<Book>> {
        let (read, book) = self.entries.get(&key)?;
        (read.saturating_add(lifetime) > at).then(|| Arc::clone(book))
    }
    fn forget(&mut self, key: Key) {
        self.entries.remove(&key);
        if self.pending[stripe(key)] == Some(key) {
            self.pending[stripe(key)] = None;
        }
    }
    fn publish(&mut self, key: Key, at: u64, book: &Arc<Book>) -> bool {
        if self.pending[stripe(key)].take() != Some(key) {
            return false;
        }
        if self.entries.len() >= 512 {
            self.entries
                .retain(|_, (read, _)| read.saturating_add(15) > at);
            if self.entries.len() >= 512
                && let Some(&oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (t, _))| *t)
                    .map(|(k, _)| k)
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key, (at, Arc::clone(book)));
        true
    }
}
#[derive(Default)]
pub struct Exchange {
    pub(crate) suppliers: Mutex<crate::industry::Suppliers>,
    pub(super) tape: super::pricing::Tape,
    regions: Mutex<HashMap<i64, Scan>>,
    own: Mutex<Ownership>,
    claimed: Mutex<HashMap<i64, (i64, u64)>>,
    starting_bids: Mutex<HashMap<(i64, i64), u64>>,
    visits: Mutex<HashMap<i64, u64>>,
    books: Mutex<Books>,
    history: Mutex<HashMap<i64, (u64, Option<f64>)>>,
    readers: [tokio::sync::Mutex<()>; READERS],
}
#[derive(Default)]
struct Ownership {
    by_pilot: HashMap<i64, Vec<i64>>,
    orders: HashSet<i64>,
}
// A loaded ship often needs longer than 90 seconds to reach the next
// system's dock. Allow a station approach and a minute per gate. The
// bounded timeout covers interruptions, including a stopped worker.
fn journey_seconds(jumps: u8) -> u64 {
    120 + 60 * u64::from(jumps.min(24))
}
/// Prevent dispatching several pilots to the same lead. This never reserves
/// a server order or stops an independent player from taking the quote.
pub(crate) struct Claim<'a> {
    exchange: &'a Exchange,
    pilot: i64,
    ask: Option<i64>,
    bid: Option<i64>,
}
impl Claim<'_> {
    pub(super) fn delivery(
        mut self,
        plan: Option<Import>,
        filled: i64,
        pickup: u8,
    ) -> Option<Import> {
        let mut job = plan?;
        job.qty = job.bid.count(filled.min(job.qty));
        if self.bid != Some(job.bid.id) || job.qty <= 0 || !self.route(job.bid.id, pickup) {
            return None;
        }
        self.bid = None;
        Some(job)
    }
    pub(super) fn route(&mut self, id: i64, jumps: u8) -> bool {
        if !self
            .exchange
            .reserve(id, self.pilot, journey_seconds(jumps))
        {
            return false;
        }
        if let Some(old) = self.bid.replace(id)
            && old != id
        {
            self.exchange.release(old, self.pilot);
        }
        true
    }
    pub(super) fn depart(mut self) -> Option<i64> {
        self.bid.take()
    }
}
impl Drop for Claim<'_> {
    fn drop(&mut self) {
        for id in [self.ask, self.bid].into_iter().flatten() {
            self.exchange.release(id, self.pilot);
        }
    }
}
impl Exchange {
    /// A listing must pass the same independent valuation before a direct
    /// purchase or a purchase for delivery to another station.
    pub(super) fn purchase_limit(
        &self,
        book: &Book,
        ask: Order,
        owner: i64,
        base: f64,
        recent: Option<f64>,
    ) -> f64 {
        let prices = self.tape.rates(
            book,
            pricing::Valuation {
                ty: ask.ty,
                station: ask.station,
                base,
                owner,
                held: 0,
                exclude: 0,
            },
        );
        book.max_payment(base, recent)
            .max(prices.bid.min(prices.ceiling))
    }
    pub(super) fn loading(&self, pilot: i64, pickup: Option<Import>) -> Claim<'_> {
        Claim {
            exchange: self,
            pilot,
            ask: None,
            bid: pickup.map(|job| job.bid.id),
        }
    }
    pub(super) fn release(&self, id: i64, pilot: i64) {
        let mut claims = self.claimed.lock().unwrap();
        if claims.get(&id).is_some_and(|&(owner, _)| owner == pilot) {
            claims.remove(&id);
        }
    }
    /// Limit discretionary visits to one per station per second. Ship
    /// arrivals, purchases and changed orders always bypass this limit.
    pub(crate) fn visit(&self, station: i64, at: u64) -> bool {
        let mut visits = self.visits.lock().unwrap();
        if visits.get(&station) == Some(&at) {
            return false;
        }
        if visits.len() >= 1024 {
            visits.retain(|_, t| *t == at);
        }
        visits.insert(station, at);
        true
    }
    /// A whole group can see the same empty book before its first bid is
    /// published. Stagger those decisions for one quote lifetime, without
    /// treating an attempted order as a receipt or an actual standing bid.
    pub(super) fn begin_bid(&self, station: i64, ty: i64, at: u64) -> bool {
        let mut recent = self.starting_bids.lock().unwrap();
        let key = (station, ty);
        if recent.get(&key).is_some_and(|&until| until > at) {
            return false;
        }
        if recent.len() >= 4096 {
            recent.retain(|_, until| *until > at);
            if recent.len() >= 4096 {
                return false;
            }
        }
        recent.insert(key, at.saturating_add(15));
        true
    }
    pub fn track(&self, character: i64, open: &[Order]) {
        self.track_ids(character, open.iter().map(|o| o.id).collect());
    }
    pub(crate) fn track_ids(&self, character: i64, open: Vec<i64>) {
        let mut ids = self.own.lock().unwrap();
        if let Some(previous) = ids.by_pilot.remove(&character) {
            for id in previous {
                ids.orders.remove(&id);
            }
        }
        if !open.is_empty() {
            ids.orders.extend(open.iter().copied());
            ids.by_pilot.insert(character, open);
        }
    }
    pub fn known(&self, id: i64) -> bool {
        self.own.lock().unwrap().orders.contains(&id)
    }
    pub fn unavailable(&self, id: i64) -> bool {
        self.busy(id, 0)
    }
    pub fn busy(&self, id: i64, pilot: i64) -> bool {
        self.claimed
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|&(owner, until)| until > now() && (pilot == 0 || owner != pilot))
    }
    /// A concurrent fill can invalidate the quote while a pilot checks prices
    /// or waits for history. Never commit money against that old snapshot.
    pub(crate) fn claim_purchase(
        &self,
        region: i64,
        book: &Arc<Book>,
        pilot: i64,
        ask: Order,
        bid: Option<Order>,
    ) -> Option<Claim<'_>> {
        let at = now();
        let cache = self.books.lock().unwrap();
        let current = cache.get((region, ask.ty), at, LIVE_SECONDS)?;
        if !Arc::ptr_eq(&current, book)
            || !ask.active(at)
            || bid.is_some_and(|b| !b.active(at))
            || !self.reserve(ask.id, pilot, 30)
        {
            return None;
        }
        let mut claim = Claim {
            exchange: self,
            pilot,
            ask: Some(ask.id),
            bid: None,
        };
        if let Some(bid) = bid {
            if !self.reserve(bid.id, pilot, 150) {
                return None;
            }
            claim.bid = Some(bid.id);
        }
        Some(claim)
    }
    /// Retire a request without displacing a hauler already on the way.
    pub(super) fn claim_withdrawal(&self, id: i64, buyer: i64) -> Option<Claim<'_>> {
        if id <= 0 || buyer <= 0 || !self.reserve(id, buyer, 150) {
            return None;
        }
        Some(Claim {
            exchange: self,
            pilot: buyer,
            ask: None,
            bid: Some(id),
        })
    }
    /// Only the assigned hauler may renew the bid while collecting cargo.
    /// The actual buyer may cancel or fill at any time.
    pub fn reserve(&self, id: i64, pilot: i64, seconds: u64) -> bool {
        let mut m = self.claimed.lock().unwrap();
        let at = now();
        if m.get(&id)
            .is_some_and(|&(owner, until)| until > at && (pilot == 0 || owner != pilot))
        {
            return false;
        }
        if m.len() >= 8192 {
            m.retain(|_, (_, until)| *until > at);
            if m.len() >= 8192 && !m.contains_key(&id) {
                return false;
            }
        }
        m.insert(id, (pilot, at.saturating_add(seconds)));
        true
    }
    pub fn changed(&self, region: i64, ty: i64) {
        self.books.lock().unwrap().forget((region, ty));
        self.suppliers.lock().unwrap().remove((region, ty));
        if let Some(r) = self.regions.lock().unwrap().get_mut(&region) {
            if r.queued.insert(ty) {
                r.urgent.push_back(ty);
            }
            r.offers.remove(&ty);
            if r.shoppers.remove(&ty).is_some() || (582..=610).contains(&ty) {
                r.prices.remove(&ty);
            }
            r.materials.forget(ty);
        }
    }
    pub(super) fn begin_supply(&self, key: Key, book: &Arc<Book>, pilot: i64) -> bool {
        self.books
            .lock()
            .unwrap()
            .begin_supply(key, book, pilot, now())
    }
    pub async fn book(&self, c: &mut Client, ty: i64) -> Result<Arc<Book>> {
        self.quotes(c, ty, 15).await
    }
    /// Before committing money use a newly observed book. Simultaneous
    /// decisions at different stations may share a single regional result.
    pub async fn live_book(&self, c: &mut Client, ty: i64) -> Result<Arc<Book>> {
        self.quotes(c, ty, LIVE_SECONDS).await
    }
    async fn quotes(&self, c: &mut Client, ty: i64, lifetime: u64) -> Result<Arc<Book>> {
        let key = (c.session.region, ty);
        if let Some(book) = self.books.lock().unwrap().get(key, now(), lifetime) {
            return Ok(book);
        }
        // Coalesce simultaneous misses (for example a whole group docking
        // with Tritanium). Never hold the cache lock across network I/O.
        let _reader = self.readers[stripe(key)].lock().await;
        {
            let mut cache = self.books.lock().unwrap();
            if let Some(book) = cache.get(key, now(), lifetime) {
                return Ok(book);
            }
            cache.pending[stripe(key)] = Some(key);
        }
        let book = Arc::new(read(c, ty).await?);
        self.observe_book(key, &book);
        Ok(book)
    }
    fn observe_book(&self, key: Key, book: &Arc<Book>) {
        // Eliminate roster-only resale loops once per observation, before
        // hundreds of other pilots request live quotes for the same stock.
        let offers = visible_offers(book, &self.own.lock().unwrap().orders);
        let at = now();
        let mut cache = self.books.lock().unwrap();
        if cache.publish(key, at, book) {
            self.suppliers
                .lock()
                .unwrap()
                .observe(key.0, key.1, at, &book.asks);
            self.regions
                .lock()
                .unwrap()
                .entry(key.0)
                .or_default()
                .observe(key.1, book, at, offers);
        }
    }
    /// GetNewPriceHistory is a per-type series of daily aggregates. Cache
    /// empty series too; most types on a fresh host have no published trades.
    pub async fn history(&self, c: &mut Client, ty: i64) -> Result<Option<f64>> {
        let _reader = self.readers[stripe((0, ty))].lock().await;
        if let Some(&(until, p)) = self.history.lock().unwrap().get(&ty)
            && until > now()
        {
            return Ok(p);
        }
        let p = history(c, ty).await?;
        let at = now();
        let mut entries = self.history.lock().unwrap();
        if entries.len() >= 2048 {
            entries.retain(|_, (until, _)| *until > at);
        }
        if entries.len() < 2048 {
            entries.insert(ty, (at + 300, p));
        }
        Ok(p)
    }
    pub fn materials(&self, region: i64) -> Vec<Order> {
        self.regions
            .lock()
            .unwrap()
            .get(&region)
            .map(|s| s.materials.current(now()))
            .unwrap_or_default()
    }
    pub(crate) fn prospect(&self, region: i64, bid: i64, at: u64) -> bool {
        self.regions
            .lock()
            .unwrap()
            .get_mut(&region)
            .is_some_and(|s| s.materials.prospect(bid, at))
    }
    pub(super) fn assign_miner(&self, region: i64, id: i64, at: u64) -> bool {
        self.regions
            .lock()
            .unwrap()
            .get_mut(&region)
            .is_some_and(|s| s.materials.assign(id, at))
    }
    pub async fn sweep(&self, c: &mut Client, mining: bool, workshop: bool) -> Result<()> {
        let region = c.session.region;
        let at = now();
        let refresh = {
            let mut all = self.regions.lock().unwrap();
            let scan = all.entry(region).or_default();
            if scan.next_read > at {
                return Ok(());
            }
            scan.next_read = at + 2;
            let refresh = scan.due <= at;
            if refresh {
                scan.due = at + 18;
            }
            refresh
        };
        if refresh {
            let result = c.service(MARKET, "GetRegionBest", vec![]).await?;
            let prices = summary(result.root());
            let changed = self
                .regions
                .lock()
                .unwrap()
                .entry(region)
                .or_default()
                .refresh(prices);
            // A recently cached book can predate a change to the regional
            // summary. Do not spend the urgent slot observing the old book.
            if !changed.is_empty() {
                let mut cache = self.books.lock().unwrap();
                for ty in changed {
                    cache.forget((region, ty));
                }
            }
        }
        // These are public quotes. Each pilot sees only its current region.
        let mut visited = [0_i64; 3];
        for i in 0..3 {
            let Some(ty) = self
                .regions
                .lock()
                .unwrap()
                .get_mut(&region)
                .and_then(|scan| {
                    if i == 0
                        && mining
                        && let Some(ty) = scan.materials.probe(at)
                    {
                        return Some(ty);
                    }
                    if i == 1
                        && workshop
                        && let Some(ty) = scan.print_to_check(at)
                    {
                        return Some(ty);
                    }
                    scan.next()
                })
            else {
                break;
            };
            if visited[..i].contains(&ty) {
                continue;
            }
            visited[i] = ty;
            self.book(c, ty).await?;
        }
        Ok(())
    }
    pub fn opportunities(&self, region: i64) -> Vec<Order> {
        self.regions
            .lock()
            .unwrap()
            .get_mut(&region)
            .map(Scan::opportunities)
            .unwrap_or_default()
    }
    /// Pilots may share recent public price summaries across a region
    /// boundary. The destination is a lead only. Buying always requires
    /// entering the region and checking the actual station book.
    pub(crate) fn ship_leads(
        &self,
        here: i64,
        types: &[i64],
        at: u64,
    ) -> Vec<(i64, i64, i64, i64)> {
        let regions = self.regions.lock().unwrap();
        let mut results = Vec::new();
        for (&region, scan) in regions.iter() {
            if region == here || scan.observed == 0 || at.abs_diff(scan.observed) >= 90 {
                continue;
            }
            for &ty in types {
                if let Some(&(cents, n, station)) = scan.prices.get(&ty)
                    && cents > 0
                    && n > 0
                    && station > 0
                    && !scan
                        .shoppers
                        .get(&ty)
                        .is_some_and(|&(s, until)| s == station && until > at)
                {
                    results.push((region, ty, station, cents));
                }
            }
        }
        results
    }
    // Avoid a whole convoy chasing a single frigate. This only changes
    // travel advice, never the server order or a local buyer's choices.
    pub(crate) fn visit_ship(
        &self,
        region: i64,
        ty: i64,
        station: i64,
        max: i64,
        at: u64,
        jumps: u8,
    ) -> bool {
        let mut regions = self.regions.lock().unwrap();
        let Some(scan) = regions.get_mut(&region) else {
            return false;
        };
        if scan.observed == 0
            || at.abs_diff(scan.observed) >= 90
            || !scan
                .prices
                .get(&ty)
                .is_some_and(|&(c, n, s)| s == station && n > 0 && c > 0 && c <= max)
            || scan
                .shoppers
                .get(&ty)
                .is_some_and(|&(s, until)| s == station && until > at)
        {
            return false;
        }
        scan.shoppers
            .insert(ty, (station, at + 120 + u64::from(jumps) * 65));
        true
    }
    /// A price hint from the existing regional scan, never a tradeable
    /// quote. A real station book must confirm the offer before spending.
    pub(crate) fn advertised(&self, region: i64, types: &[i64], at: u64) -> Vec<(i64, f64)> {
        let regions = self.regions.lock().unwrap();
        let Some(scan) = regions.get(&region).filter(|s| {
            s.observed != 0 && (s.observed..s.observed.saturating_add(90)).contains(&at)
        }) else {
            return Vec::new();
        };
        types
            .iter()
            .filter_map(|ty| {
                let &(cents, qty, station) = scan.prices.get(ty)?;
                (cents > 0 && qty > 0 && station > 0).then_some((*ty, cents as f64 / 100.))
            })
            .collect()
    }
}
#[cfg(test)]
mod settlement;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_recent_frigate_sighting_sends_one_shopper_and_never_blocks_local_trade() {
        let market = Exchange::default();
        let mut scan = Scan {
            observed: 100,
            ..Default::default()
        };
        scan.prices.insert(599, (3_341_982, 1, 6012));
        market.regions.lock().unwrap().insert(12, scan);
        assert!(market.ship_leads(12, &[599], 101).is_empty());
        assert_eq!(
            market.ship_leads(7, &[599], 101),
            [(12, 599, 6012, 3_341_982)]
        );
        assert!(!market.visit_ship(12, 599, 6012, 3_000_000, 101, 3));
        assert!(market.visit_ship(12, 599, 6012, 3_341_982, 101, 3));
        assert!(!market.visit_ship(12, 599, 6012, 3_341_982, 102, 3));
        assert!(market.ship_leads(7, &[599], 102).is_empty());
        assert_eq!(market.advertised(12, &[599], 102), [(599, 33_419.82)]);
        market.changed(12, 599);
        assert!(!market.visit_ship(12, 599, 6012, 3_341_982, 103, 3));
    }
    #[test]
    fn a_workshop_tip_uses_one_existing_scan_and_fresh_advertised_stock() {
        let mut scan = Scan::default();
        scan.refresh(Summary::from([
            (1074, (1592000, 1, 6)),
            (819, (2000000, 0, 1)),
            (834, (1999900, 2, 3)),
        ]));
        let at = scan.observed;
        assert_eq!(scan.print_to_check(at), Some(1074));
        assert_eq!(scan.print_to_check(at + 74), None);
        assert_eq!(scan.print_to_check(at + 75), Some(834));
        assert_eq!(scan.print_to_check(at + 150), None);
    }
    #[test]
    fn saving_uses_recent_actual_regional_observations_only() {
        let exchange = Exchange::default();
        let mut scan = Scan::default();
        scan.refresh(Summary::from([
            (582, (2_500_000, 1, 91)),
            (583, (0, 1, 91)),
            (584, (2_000, 0, 91)),
            (585, (1_000, 1, 0)),
            (3363, (3_000_001, 10, 93)),
        ]));
        scan.observed = 100;
        // A failed refresh can move the retry deadline. It cannot make a
        // stale quote safe to plan against.
        scan.due = 1000;
        exchange.regions.lock().unwrap().insert(50, scan);
        let types = [3363, 582, 583, 584, 585, 9999];
        assert_eq!(
            exchange.advertised(50, &types, 130),
            [(3363, 30_000.01), (582, 25_000.)]
        );
        assert!(exchange.advertised(51, &types, 130).is_empty());
        assert!(exchange.advertised(50, &types, 190).is_empty());
    }
    #[test]
    fn idle_visits_are_staggered_locally_and_independent_of_live_deliveries() {
        let exchange = Exchange::default();
        assert!(exchange.visit(10, 20));
        assert!(!exchange.visit(10, 20));
        assert!(exchange.visit(20, 20));
        assert!(exchange.visit(10, 21));
        assert!(exchange.begin_bid(10, 34, 21));
        assert!(exchange.reserve(10, 1, 30));
    }
    #[test]
    fn a_region_rechecks_scarce_stock_before_another_seller_withdraws_an_order() {
        let mut cache = Books::default();
        let key = (10, 36);
        let a = Arc::new(Book::default());
        let b = Arc::new(Book::default());
        cache.entries.insert(key, (100, a.clone()));
        assert!(cache.begin_supply(key, &a, 1, 100));
        assert!(cache.begin_supply(key, &a, 1, 101));
        assert!(!cache.begin_supply(key, &a, 2, 101));
        assert!(!cache.begin_supply(key, &a, 1, 102));
        cache.forget(key);
        assert!(!cache.begin_supply(key, &a, 1, 101));
        cache.entries.insert(key, (115, b.clone()));
        assert!(!cache.begin_supply(key, &b, 2, 115));
        assert!(!cache.begin_supply(key, &a, 2, 116));
        assert!(cache.begin_supply(key, &b, 2, 116));
    }
    #[test]
    fn simultaneous_starters_can_cover_other_supplies_and_retry_after_a_quote_refresh() {
        let exchange = Exchange::default();
        assert!(exchange.begin_bid(100, 34, 10));
        assert!(!exchange.begin_bid(100, 34, 10));
        assert!(exchange.begin_bid(101, 34, 10));
        assert!(exchange.begin_bid(100, 1230, 10));
        assert!(!exchange.begin_bid(100, 34, 24));
        assert!(exchange.begin_bid(100, 34, 25));
        assert!(exchange.opportunities(1).is_empty());
    }
    #[test]
    fn funded_pilot_can_buy_a_fair_outside_listing_with_no_seeded_trades() {
        let human = Order {
            id: 90,
            station: 31,
            ty: 34,
            quantity: 100,
            min: 1,
            days: 3,
            cents: 200,
            ..Order::default()
        };
        let kind = Kind {
            group: 18,
            category: 4,
            fair: 2.,
            market: true,
            ..Kind::default()
        };
        let book = Book {
            asks: vec![human],
            ..Book::default()
        };
        let mut scan = Scan::default();
        scan.refresh(Summary::from([(34, (200, 100, 31))]));
        scan.observe(34, &book, 1, visible_offers(&book, &HashSet::new()));
        let candidate = scan.opportunities()[0];
        let best = book.lowest(candidate.station).unwrap();
        let fair = book.max_payment(kind.fair, None);
        let (_, qty) = purchase_lot(best, &kind, 4000. * 0.12, fair, true, None, 0);
        let purchase = Offer::buy(best, qty);
        assert_eq!(qty, 100);
        assert_eq!(purchase.required_cash(), 200.);
        assert_eq!(purchase.confirmed(&[]), 0);
        assert_eq!(purchase_lot(best, &kind, 0., fair, true, None, 0).1, 0);
        assert_eq!(purchase_lot(best, &kind, 480., fair, false, None, 0).1, 0);
        assert_eq!(
            purchase_lot(best, &kind, 480., fair, true, Some(45), 0).1,
            45
        );
        assert_eq!(
            purchase_lot(
                Order { cents: 500, ..best },
                &kind,
                480.,
                fair,
                true,
                None,
                0
            )
            .1,
            0
        );
        assert_eq!(
            purchase_lot(
                Order { days: 3650, ..best },
                &kind,
                480.,
                fair,
                true,
                None,
                0
            )
            .1,
            0
        );
        let starter = Kind {
            name: "Civilian Miner".into(),
            category: 7,
            market: true,
            ..Kind::default()
        };
        assert_eq!(
            purchase_lot(best, &starter, 480., fair, true, None, 0),
            (0, 0)
        );
    }
    #[test]
    fn a_capsule_can_sell_stored_stock_to_a_bid_covering_its_hangar() {
        let bid = Order {
            station: 10,
            system: 5,
            range: -1,
            bid: true,
            ..Order::default()
        };
        assert!(bid.reaches(10, 5, |_| false));
        assert!(!bid.reaches(11, 5, |_| true));
        let system = Order { range: 0, ..bid };
        assert!(system.reaches(11, 5, |_| false));
        assert!(!system.reaches(12, 6, |_| true));
        let jumps = Order { range: 3, ..bid };
        assert!(jumps.reaches(12, 6, |max| max == 3));
        assert!(!jumps.reaches(12, 6, |_| false));
        assert!(
            Order {
                range: 32767,
                ..bid
            }
            .reaches(12, 6, |_| false)
        );
    }
    #[test]
    fn expired_player_rows_cannot_mask_a_real_offer_at_the_same_station() {
        let player = Order {
            days: 3,
            date: (11_644_473_600 + 500) * 10_000_000,
            ..Order::default()
        };
        let end = 500 + 3 * 86_400;
        assert!(player.active(end - 1));
        assert!(!player.active(end));
        assert!(
            !Order {
                bid: true,
                ..player
            }
            .active(end + 1)
        );
        assert!(
            Order {
                days: 3650,
                ..player
            }
            .active(500 + 4000 * 86_400)
        );
    }
    #[test]
    fn a_fill_during_a_public_read_prevents_stale_republication() {
        let key = (7, 34);
        let mut cache = Books::default();
        let book = Arc::new(Book::default());
        cache.pending[stripe(key)] = Some(key);
        assert!(cache.publish(key, 100, &book));
        assert!(Arc::ptr_eq(&cache.get(key, 101, 2).unwrap(), &book));
        assert!(cache.get(key, 102, 2).is_none());
        assert!(cache.get(key, 114, 15).is_some());
        assert!(cache.get(key, 115, 15).is_none());
        cache.pending[stripe(key)] = Some(key);
        cache.forget(key);
        assert!(!cache.publish(key, 102, &book));
        assert!(cache.get(key, 103, 15).is_none());
    }
    #[test]
    fn only_the_assigned_carrier_can_renew_the_buyers_bid() {
        let e = Exchange::default();
        assert!(e.reserve(17, 91, 150));
        assert!(e.unavailable(17));
        assert!(!e.busy(17, 91));
        assert!(e.busy(17, 92));
        assert!(!e.reserve(17, 92, 90));
        assert!(e.reserve(17, 91, 90));
        assert!(e.reserve(18, 0, 30));
        assert!(!e.reserve(18, 0, 30));
        assert!(!e.reserve(18, 91, 90));
    }
    #[test]
    fn a_miner_cannot_reclaim_the_bid_as_an_existing_hauler_arrives() {
        let exchange = Exchange::default();
        assert!(exchange.reserve(8, 2, 180));
        assert!(exchange.claim_withdrawal(8, 3).is_none());
        exchange.release(8, 2);
        let ticket = exchange.claim_withdrawal(8, 3).unwrap();
        assert!(!exchange.reserve(8, 2, 180));
        drop(ticket);
        assert!(exchange.reserve(8, 2, 180));
    }
    #[test]
    fn a_haul_claim_follows_its_carrier_and_releases_failed_or_abandoned_routes() {
        let e = Exchange::default();
        let at = now();
        let mut load = e.loading(18, None);
        assert!(load.route(22, 4));
        assert!(e.claimed.lock().unwrap()[&22].1 >= at + 360);
        e.release(22, 7);
        assert!(e.busy(22, 7));
        let job = Import {
            source: 8,
            bid: Order {
                id: 22,
                ..Default::default()
            },
            qty: 15,
        };
        assert_eq!(load.depart(), Some(22));
        assert!(e.busy(22, 7));
        {
            let mut pickup = e.loading(18, Some(job));
            assert!(pickup.route(24, 1));
            assert!(!e.unavailable(22));
            assert!(e.busy(24, 7));
        } // Cargo could not be loaded.
        assert!(!e.unavailable(24));
        assert!(e.reserve(22, 7, 90));
        {
            let mut stale = e.loading(18, Some(job));
            assert!(!stale.route(22, 1));
        }
        assert!(e.busy(22, 18));
        e.release(22, 7);
        assert!(!e.unavailable(22));
        assert_eq!(journey_seconds(u8::MAX), journey_seconds(24));
    }
    #[test]
    fn failed_purchases_free_both_orders_and_only_deliverable_fills_keep_the_bid() {
        let exchange = Exchange::default();
        let ask = Order {
            id: 10,
            ty: 34,
            station: 91,
            min: 1,
            days: 3,
            date: (11_644_473_600 + now() as i64) * 10_000_000,
            quantity: 100,
            cents: 250,
            ..Order::default()
        };
        let bid = Order {
            id: 11,
            bid: true,
            station: 92,
            min: 40,
            cents: 390,
            ..ask
        };
        let plan = Some(Import {
            source: ask.station,
            bid,
            qty: 80,
        });
        let book = Arc::new(Book {
            asks: vec![ask],
            bids: vec![bid],
        });
        let key = (7, ask.ty);
        exchange
            .books
            .lock()
            .unwrap()
            .entries
            .insert(key, (now(), book.clone()));
        let take = |pilot| exchange.claim_purchase(7, &book, pilot, ask, Some(bid));
        // A supply bid with an incoming haul must not be cancelled to
        // take another ask. The failed attempt must leave that ask free.
        assert!(exchange.reserve(bid.id, 42, 150));
        assert!(take(1).is_none());
        assert!(!exchange.unavailable(ask.id));
        assert!(exchange.busy(bid.id, 1));
        exchange.release(bid.id, 42);
        {
            let _first = take(1).unwrap();
            assert!(take(2).is_none());
        } // simulated refusal
        assert!(!exchange.unavailable(ask.id));
        assert!(!exchange.unavailable(bid.id));
        assert!(take(2).unwrap().delivery(plan, 39, 4).is_none());
        assert!(!exchange.unavailable(bid.id));
        let at = now();
        let delivery = take(3).unwrap().delivery(plan, 42, 4).unwrap();
        assert!(exchange.claimed.lock().unwrap()[&bid.id].1 >= at + 360);
        assert_eq!(delivery.qty, 42);
        assert!(!exchange.busy(bid.id, 3));
        assert!(exchange.busy(bid.id, 2));
        assert!(take(2).is_none());
        assert!(!exchange.unavailable(ask.id));
        assert!(exchange.busy(bid.id, 2));
        exchange.changed(7, ask.ty);
        assert!(exchange.claim_purchase(7, &book, 2, ask, None).is_none());
    }
    #[test]
    fn only_live_local_demand_reduces_the_outside_purchase_target() {
        let ask = Order {
            id: 10,
            station: 91,
            ty: 34,
            min: 1,
            days: 3,
            date: (11_644_473_600 + 500_000) * 10_000_000,
            quantity: 5000,
            cents: 200,
            ..Order::default()
        };
        let kind = Kind {
            category: 4,
            market: true,
            ..Kind::default()
        };
        let bid = Order {
            id: 11,
            bid: true,
            range: -1,
            quantity: 30,
            ..ask
        };
        let mut trader = Portfolio::default();
        trader.open.push(Order { station: 92, ..bid });
        trader.open.push(Order { date: 0, ..bid });
        let lot = |pilot: &Portfolio, cash| {
            let committed = pilot.committed_units(ask, 501_000, |o| o.reaches(91, 6, |_| false));
            purchase_lot(
                ask,
                &kind,
                purchase_budget(cash, true),
                2.,
                true,
                Some(50),
                committed,
            )
        };
        assert_eq!(lot(&trader, 5000.), (50, 50));
        trader.open.push(bid);
        assert_eq!(lot(&trader, 5000.), (50, 20));
        assert_eq!(lot(&trader, 320.), (10, 0));
        assert_eq!(lot(&trader, f64::NAN), (0, 0));
        trader.open.push(Order { bid: false, ..bid });
        assert_eq!(lot(&trader, 5000.), (50, 0));
        trader.inspected(ask, 2_000);
        assert!(trader.recently_inspected(ask, 2_001));
        assert!(!trader.recently_inspected(Order { cents: 190, ..ask }, 2_001));
        assert!(!trader.recently_inspected(ask, 2_045));
        assert!(!Portfolio::default().recently_inspected(ask, 2_001));
    }
    #[test]
    fn a_live_book_read_retires_vanished_offers_without_a_second_sweep() {
        let mut s = Scan::default();
        s.refresh(Summary::from([(12, (100, 5000, 4)), (20, (100, 500, 5))]));
        assert_eq!(s.next(), Some(20));
        let order = Order {
            ty: 20,
            id: 7,
            station: 5,
            ..Order::default()
        };
        let book = Book {
            asks: vec![order],
            ..Book::default()
        };
        s.observe(20, &book, 2, visible_offers(&book, &HashSet::new()));
        assert_eq!(s.opportunities()[0].id, 7);
        s.observe(20, &Book::default(), 3, Vec::new());
        assert!(s.opportunities().is_empty());
    }
    #[test]
    fn no_unanchored_windfalls_and_no_overbuy() {
        let book = Book::default();
        assert_eq!(book.max_payment(0., None), 0.);
        assert_eq!(book.max_payment(100., None), 108.);
        assert!(book.max_payment(100., Some(900000.)) <= 125.);
        let o = Order {
            quantity: 43,
            min: 3,
            ..Default::default()
        };
        assert_eq!((o.count(2), o.count(12), o.count(100)), (0, 12, 43));
    }
    #[test]
    fn noncheapest_new_listings_are_rechecked() {
        let mut s = Scan::default();
        s.refresh(Summary::from([(1, (2, 500, 4)), (2, (3, 500, 5))]));
        assert_eq!(
            s.refresh(Summary::from([(1, (2, 500, 4)), (2, (3, 501, 5))])),
            vec![2]
        );
        assert_eq!(s.next(), Some(2));
        assert_eq!(s.refresh(Summary::from([(1, (2, 500, 4))])), vec![2]);
        assert!(!s.prices.contains_key(&2));
    }
    #[test]
    fn quiet_markets_and_late_pages_still_get_a_turn() {
        let mut s = Scan::default();
        for ty in 1..=1700 {
            s.offers.insert(
                ty,
                vec![Order {
                    ty,
                    ..Default::default()
                }],
            );
        }
        let mut visited = HashSet::new();
        for _ in 0..18 {
            visited.extend(s.opportunities().into_iter().map(|o| o.ty));
        }
        assert_eq!(visited.len(), 1700);
        s.urgent.extend([1, 2, 3]);
        s.check.push_back(10);
        assert_eq!([s.next(), s.next(), s.next()], [Some(1), Some(2), Some(10)]);
    }
    #[test]
    fn all_stations_get_a_turn_even_if_one_type_fills_several_pages() {
        let book = Book {
            asks: (0..305)
                .map(|x| Order {
                    ty: 34,
                    station: x + 100,
                    days: 7,
                    cents: 200,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let mut s = Scan::default();
        s.offers.insert(34, visible_offers(&book, &HashSet::new()));
        s.offers.insert(
            35,
            vec![Order {
                ty: 35,
                station: 11,
                ..Default::default()
            }],
        );
        let mut visited = HashSet::new();
        for _ in 0..4 {
            let batch = s.opportunities();
            assert!(batch.len() <= 96);
            visited.extend(batch.into_iter().map(|o| o.station));
        }
        assert_eq!(visited.len(), 306);
        assert_eq!(s.opportunities()[0].station, 100);
        s.offers.remove(&34);
        assert_eq!(s.opportunities()[0].station, 11);
    }
    #[test]
    fn seeded_supply_requires_a_real_market_for_the_cargo() {
        let mut b = Book {
            asks: vec![
                Order {
                    station: 1,
                    days: 3650,
                    cents: 100,
                    ..Default::default()
                },
                Order {
                    station: 2,
                    cents: 120,
                    ..Default::default()
                },
            ],
            bids: vec![Order {
                station: 3,
                days: 3650,
                cents: 200,
                ..Default::default()
            }],
        };
        let roster = HashSet::new();
        assert_eq!(visible_offers(&b, &roster).len(), 1);
        b.bids.push(Order {
            station: 4,
            cents: 108,
            ..Default::default()
        });
        assert_eq!(visible_offers(&b, &roster).len(), 2);
        b.bids[1].cents = 102;
        assert_eq!(visible_offers(&b, &roster).len(), 1);
    }
    #[test]
    fn shared_sweeps_exclude_roster_only_resales_but_keep_independent_demand() {
        let ask = Order {
            id: 8,
            station: 1,
            cents: 100,
            ..Order::default()
        };
        let bid = Order {
            id: 9,
            station: 2,
            cents: 120,
            bid: true,
            ..Order::default()
        };
        let book = Book {
            asks: vec![ask],
            bids: vec![bid],
        };
        assert!(visible_offers(&book, &HashSet::from([8, 9])).is_empty());
        assert_eq!(visible_offers(&book, &HashSet::from([8]))[0].id, 8);
        assert_eq!(visible_offers(&book, &HashSet::from([9]))[0].id, 8);
    }
    #[test]
    fn order_ownership_is_retired_one_pilot_at_a_time() {
        let e = Exchange::default();
        e.track(
            91,
            &[Order {
                id: 11,
                ..Default::default()
            }],
        );
        e.track(
            92,
            &[Order {
                id: 12,
                ..Default::default()
            }],
        );
        assert!(e.known(11) && e.known(12));
        e.track(91, &[]);
        assert!(!e.known(11) && e.known(12));
    }
}
