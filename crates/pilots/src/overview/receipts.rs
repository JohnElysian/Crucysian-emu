//! The owner sees the same confirmed transactions as each pilot. IDs are
//! ordered across accounts. A trade between two pilots has a buy receipt
//! and a sale receipt, so report pilot fills instead of market-wide volume.
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

const LIMIT: usize = 128;
const MARKETS: usize = 512;
const SHOWN: usize = 32;
const POINTS: usize = 24;
type Key = (i64, i64, bool);
#[derive(Clone, Serialize, Default)]
pub struct Receipt {
    pub time: u64,
    pub slot: usize,
    pub buy: bool,
    pub quantity: i64,
    pub price: f64,
    pub counterparty: &'static str,
    pub system: String,
    pub item: String,
    pub delta: Option<f64>,
    #[serde(skip)]
    pub station: i64,
    #[serde(skip)]
    pub ty: i64,
}
impl Receipt {
    fn key(&self) -> Key {
        (self.station, self.ty, self.buy)
    }
}
#[derive(Clone, Serialize)]
pub struct PriceSeries {
    station: String,
    system: String,
    item: String,
    buy: bool,
    time: u64,
    quantity: i64,
    prices: Vec<f64>,
}
struct Point {
    id: i64,
    time: u64,
    price: f64,
    quantity: i64,
}
struct History {
    // If an evicted market returns, old replayed IDs below the eviction
    // boundary can no longer be distinguished from unseen transactions.
    after: i64,
    station: String,
    system: String,
    item: String,
    points: VecDeque<Point>,
}
#[derive(Default)]
pub struct Receipts {
    started: u64,
    feed: BTreeMap<i64, Receipt>,
    series: HashMap<Key, History>,
    latest: BTreeMap<i64, Key>,
    seen: HashSet<i64>,
}
impl Receipts {
    pub fn since(started: u64) -> Self {
        Self {
            started,
            ..Self::default()
        }
    }
    pub fn confirmed(&mut self, id: i64, station_name: Option<&str>, line: Receipt) {
        if id <= 0
            || self.seen.contains(&id)
            || line.slot == 0
            || line.station <= 0
            || line.ty <= 0
            || line.time < self.started.max(1)
            || line.time > super::now()
            || !(1..=i64::from(u32::MAX)).contains(&line.quantity)
            || !line.price.is_finite()
            || line.price < 0.01
            || line.price > i64::MAX as f64 / 100.
        {
            return;
        }
        let key = line.key();
        let mut after = 0;
        if self.series.len() == MARKETS && !self.series.contains_key(&key) {
            // Old journal pages must never evict a more recent market.
            let (&oldest, &retire) = self.latest.first_key_value().unwrap();
            if id <= oldest {
                return;
            }
            after = oldest;
            self.latest.pop_first();
            // All 511 other markets have newer receipts, so none of these
            // points are visible in the 128-row feed.
            for point in self.series.remove(&retire).unwrap().points {
                self.seen.remove(&point.id);
            }
        }
        let series = self.series.entry(key).or_insert_with(|| History {
            after,
            station: station_name
                .filter(|name| !name.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Station {}", line.station)),
            system: line.system.clone(),
            item: line.item.clone(),
            points: VecDeque::new(),
        });
        if id <= series.after {
            return;
        }
        let points = &mut series.points;
        let index = points.partition_point(|p| p.id < id);
        if index == points.len() {
            if let Some(old) = points.back() {
                self.latest.remove(&old.id);
            }
            self.latest.insert(id, key);
        }
        self.seen.insert(id);
        points.insert(
            index,
            Point {
                id,
                time: line.time,
                price: line.price,
                quantity: line.quantity,
            },
        );
        self.feed.insert(id, line);
        if self.feed.len() > LIMIT {
            let (_, retired) = self.feed.pop_first().unwrap();
            let (&first, _) = self.feed.first_key_value().unwrap();
            let points = &mut self.series.get_mut(&retired.key()).unwrap().points;
            // Keep the displayed chart, plus every visible fill and one
            // predecessor so that its oldest displayed delta stays correct.
            while points.len() > POINTS && points[1].id < first {
                self.seen.remove(&points.pop_front().unwrap().id);
            }
        }
    }
    pub fn newest(&self) -> Vec<Receipt> {
        self.feed
            .iter()
            .rev()
            .map(|(&id, record)| {
                let points = &self.series[&record.key()].points;
                let index = points.partition_point(|p| p.id < id);
                let mut line = record.clone();
                line.delta =
                    (index > 0).then(|| (line.price / points[index - 1].price - 1.) * 100.);
                line
            })
            .collect()
    }
    pub fn prices(&self) -> Vec<PriceSeries> {
        self.latest
            .values()
            .rev()
            .filter_map(|key| {
                let series = &self.series[key];
                let points = &series.points;
                if points.len() < 2 {
                    return None;
                }
                let visible = points.range(points.len().saturating_sub(POINTS)..);
                Some(PriceSeries {
                    station: series.station.clone(),
                    system: series.system.clone(),
                    item: series.item.clone(),
                    buy: key.2,
                    time: points.back()?.time,
                    quantity: visible.clone().map(|p| p.quantity).sum(),
                    prices: visible.map(|p| p.price).collect(),
                })
            })
            .take(SHOWN)
            .collect()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn sample(station: i64, price: f64, buy: bool) -> Receipt {
        Receipt {
            time: 100,
            station,
            price,
            buy,
            quantity: 2,
            ty: 34,
            slot: 3,
            item: "鉱石".into(),
            system: "航路".into(),
            ..Default::default()
        }
    }
    #[test]
    fn compare_settled_prices_in_order_even_after_a_delayed_read() {
        let mut r = Receipts::default();
        r.confirmed(4, Some("帝国"), sample(11, 2.5, true));
        r.confirmed(1, Some("帝国"), sample(11, 2., true));
        r.confirmed(2, None, sample(11, 3., false));
        r.confirmed(3, None, sample(14, 4., true));
        r.confirmed(3, None, sample(14, 999., true));
        r.confirmed(0, None, sample(11, 7., true));
        let v = r.newest();
        assert_eq!(v.len(), 4);
        assert_eq!(v[0].delta, Some(25.));
        assert_eq!(v[1].price, 4.);
        assert!(v[1..].iter().all(|l| l.delta.is_none()));
        let prices = r.prices();
        assert_eq!(prices.len(), 1);
        assert_eq!(prices[0].station, "帝国");
        assert_eq!(prices[0].item, "鉱石");
        assert_eq!(prices[0].system, "航路");
        assert_eq!(prices[0].prices, [2., 2.5]);
        for id in 5..400 {
            r.confirmed(id, None, sample(11, 2., true));
        }
        assert_eq!(r.newest().len(), LIMIT);
        assert_eq!(r.newest().last().unwrap().delta, Some(0.));
        assert_eq!(r.prices()[0].prices.len(), POINTS);
        assert_eq!(r.prices()[0].quantity, 48);
    }

    #[test]
    fn a_quiet_station_keeps_context_beyond_the_global_feed() {
        let mut r = Receipts::since(100);
        r.confirmed(1, None, sample(5, 4., true));
        for id in 3..300 {
            r.confirmed(id, None, sample(6, id as f64, true));
        }
        r.confirmed(300, None, sample(5, 6., true));
        assert_eq!(r.newest()[0].delta, Some(50.));
        r.confirmed(2, None, sample(5, 8., true));
        r.confirmed(2, None, sample(7, 10., false));
        let v = r.newest();
        assert_eq!(v[0].delta, Some(-25.));
        assert_eq!(v.len(), LIMIT);
        let p = r.prices();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].station, "Station 5");
        assert_eq!(p[0].prices, [4., 8., 6.]);
        assert_eq!(p[0].quantity, 6);
        assert_eq!(p[1].prices, (276..300).map(f64::from).collect::<Vec<_>>());
    }

    #[test]
    fn late_reports_do_not_reorder_series_or_mix_sides_items_or_stations() {
        let mut r = Receipts::since(100);
        for (id, station, ty, buy) in [
            (30, 7, 34, true),
            (10, 7, 34, false),
            (22, 7, 35, true),
            (17, 9, 34, true),
            (5, 7, 34, true),
            (8, 7, 35, true),
            (6, 9, 34, true),
            (1, 7, 34, false),
        ] {
            let mut line = sample(station, id as f64, buy);
            line.ty = ty;
            line.time += id as u64;
            line.quantity = id + 1;
            r.confirmed(id, None, line);
        }
        let p = r.prices();
        assert_eq!(p.len(), 4);
        assert_eq!(p[0].prices, [5., 30.]);
        assert_eq!(p[0].time, 130);
        assert_eq!(p[0].quantity, 37);
        assert_eq!(p[1].prices, [8., 22.]);
        assert_eq!(p[2].prices, [6., 17.]);
        assert_eq!(p[3].prices, [1., 10.]);
        assert!(!p[3].buy);
        assert!(r.newest()[4..].iter().all(|l| l.delta.is_none()));
    }

    #[test]
    fn malformed_or_pre_run_receipts_cannot_enter_the_price_feed() {
        let mut r = Receipts::since(100);
        let line = sample(1, 4., true);
        for invalid in [
            Receipt {
                time: 99,
                ..line.clone()
            },
            Receipt {
                time: u64::MAX,
                ..line.clone()
            },
            Receipt {
                quantity: -1,
                ..line.clone()
            },
            Receipt {
                quantity: i64::MAX,
                ..line.clone()
            },
            Receipt {
                ty: 0,
                ..line.clone()
            },
            Receipt {
                station: 0,
                ..line.clone()
            },
            Receipt {
                slot: 0,
                ..line.clone()
            },
            Receipt {
                price: f64::INFINITY,
                ..line.clone()
            },
            Receipt {
                price: f64::NAN,
                ..line.clone()
            },
            Receipt {
                price: 0.,
                ..line.clone()
            },
        ] {
            r.confirmed(2, None, invalid);
        }
        assert!(r.newest().is_empty());
        r.confirmed(1, None, line.clone());
        r.confirmed(2, None, line);
        assert_eq!(r.prices()[0].prices, [4., 4.]);
    }

    #[test]
    fn bounds_follow_last_transaction_instead_of_arrival_order() {
        let mut r = Receipts::default();
        for key in 1..=600 {
            for n in 1..=30 {
                r.confirmed(key * 100 + n, None, sample(key, n as f64, true));
            }
        }
        // A delayed page cannot bring an evicted market back or turn a
        // duplicate older than the 128 visible fills into a new series.
        r.confirmed(12, None, sample(1, 8., true));
        r.confirmed(13, None, sample(1, 9., true));
        r.confirmed(10025, None, sample(1, 9., false));
        assert!(!r.series.contains_key(&(1, 34, true)));
        assert!(!r.series.contains_key(&(1, 34, false)));
        assert_eq!(r.series.len(), MARKETS);
        assert_eq!(r.latest.len(), MARKETS);
        assert!(r.seen.len() <= MARKETS * POINTS + LIMIT);
        let p = r.prices();
        assert_eq!(p.len(), SHOWN);
        assert_eq!(p[0].station, "Station 600");
        assert_eq!(p[SHOWN - 1].station, "Station 569");
        r.confirmed(61000, None, sample(1, 70., true));
        r.confirmed(130, None, sample(1, 30., true));
        assert_eq!(r.prices()[0].station, "Station 600");
        r.confirmed(60999, None, sample(1, 60., true));
        assert_eq!(r.prices()[0].prices, [60., 70.]);
    }
}
