//! Personal station orders. A lost confirmation is resolved against GetJobs2,
//! never by repeating InstallJob or accounting for an unverified output.
use super::*;
use crate::wire::{Arg, Arg::*, Client, Reply};
use anyhow::{Context, ensure};
use crucysian_domain::clock::{FILETIME_MINUTE, FILETIME_SECOND, unix_seconds};
use crucysian_protocol::Value;
use crucysian_storage::manufacturing::{DELIVERED, FACTORY_LINE};

const SERVICE: &str = "ramProxy";

fn timestamp(t: i64) -> Option<u64> {
    let t = u64::try_from(t).ok()?.checked_add(FILETIME_SECOND - 1)?;
    u64::try_from(unix_seconds(t)).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Order {
    pub id: i64,
    pub station: i64,
    pub blueprint: i64,
    pub print: i64,
    pub product: i64,
    pub units: i64,
    pub fee: i64,
    pub begins: u64,
    pub ends: u64,
    pub status: i64,
    pub output: Option<i64>,
}
impl Order {
    /// Prioritise the actual, intact output. Never promote a replacement
    /// stack, a personal spare, a merged lot or an assembled ship.
    pub(super) fn matches_output(self, station: i64, item: &Item) -> bool {
        self.status == DELIVERED
            && self.station == station
            && self.units > 0
            && self.output == Some(item.id)
            && item.id > 0
            && self.product == item.ty
            && item.quantity == self.units
            && item.flag == 4
            && item.packaged
    }
    pub(super) fn matches_hull(self, station: i64, item: &Item) -> bool {
        self.units == 1 && self.matches_output(station, item)
    }
    pub(super) fn phase(self, at: u64) -> &'static str {
        if self.status == DELIVERED {
            "Delivered"
        } else if at >= self.ends {
            "Ready"
        } else if at >= self.begins {
            "Building"
        } else {
            "Queued"
        }
    }
    pub(super) fn receipt(self, job: Self, stock: &[Item]) -> bool {
        self.id == job.id
            && self.station == job.station
            && self.product == job.product
            && self.print == job.print
            && self.units == job.units
            && self.status == DELIVERED
            && stock.iter().any(|i| {
                Some(i.id) == self.output
                    && i.ty == self.product
                    && i.flag == 4
                    && i.quantity >= self.units
            })
    }
}

fn jobs(reply: &Reply, owner: i64, done: bool) -> Result<Vec<Order>> {
    let nodes = crate::wire::checked_rows(
        reply.root(),
        None,
        [
            "jobID",
            "activityID",
            "installerID",
            "installedItemID",
            "installedItemTypeID",
            "containerID",
            "outputTypeID",
            "outputQuantity",
            "completed",
            "completedStatus",
            "outputItemID",
        ],
    )
    .context("Missing job list or invalid columns")?;
    let mut list = Vec::new();
    for row in reply.rows() {
        ensure!(
            row.int("installerID") == Some(owner)
                && row.int("completed") == Some(i64::from(done))
                && row.int("activityID") == Some(1),
            "Unexpected production order"
        );
        let order = Order {
            id: row.int("jobID").context("Order number")?,
            station: row.int("containerID").context("Installation")?,
            blueprint: row.int("installedItemTypeID").context("Blueprint type")?,
            print: row.int("installedItemID").context("Blueprint item")?,
            product: row.int("outputTypeID").context("Expected output")?,
            units: row.int("outputQuantity").context("Batch quantity")?,
            fee: (row.num("cost").context("Production charge")? * 100.).round() as i64,
            begins: row
                .int("beginProductionTime")
                .and_then(timestamp)
                .context("Start time")?,
            ends: row
                .int("endProductionTime")
                .and_then(timestamp)
                .context("End time")?,
            status: row.int("completedStatus").context("Production status")?,
            output: row.int("outputItemID"),
        };
        ensure!(
            order.id > 0
                && order.station > 0
                && order.units > 0
                && order.print > 0
                && order.blueprint > 0
                && order.product > 0
                && order.fee > 0
                && match order.status {
                    0 => !done && order.ends >= order.begins && order.output.is_none(),
                    DELIVERED =>
                        done && order.output.is_some_and(|id| id > 0) && order.ends >= order.begins,
                    crucysian_storage::manufacturing::CANCELLED => done && order.output.is_none(),
                    _ => false,
                },
            "Incomplete production order"
        );
        list.push(order);
    }
    ensure!(list.len() == nodes, "Partial job list");
    Ok(list)
}

pub(super) async fn read(c: &mut Client, done: bool) -> Result<Vec<Order>> {
    let owner = c.session.character;
    let reply = c
        .service(SERVICE, "GetJobs2", vec![I(owner), B(done)])
        .await?;
    jobs(&reply, owner, done)
}

fn location(station: i64, owner: Option<i64>, ids: Vec<Arg>) -> Arg {
    let bins = owner
        .map(|o| vec![List(vec![I(station), I(o), I(4)])])
        .unwrap_or_default();
    List(vec![List(vec![I(station), I(15)]), List(bins), List(ids)])
}

#[derive(Clone, Copy)]
pub(super) struct Request {
    owner: i64,
    station: i64,
    print: i64,
    ty: i64,
    line: i64,
    latest: i64,
    runs: i64,
}
impl Request {
    pub(super) async fn choose(c: &mut Client, print: Item, runs: i64) -> Result<Option<Self>> {
        let station = c.session.station;
        let response = c
            .service(SERVICE, "AssemblyLinesGet", vec![I(station)])
            .await?;
        let best = response
            .rows()
            .filter_map(|r| {
                if r.int("containerID") != Some(station)
                    || r.int("assemblyLineTypeID") != Some(FACTORY_LINE)
                    || r.int("restrictionMask") != Some(0)
                {
                    return None;
                }
                let id = r.int("assemblyLineID")?;
                let free = r.int("nextFreeTime")?;
                // Spread simultaneous applicants across equally good lines.
                Some((free, crate::identity::mix((id ^ print.id) as u64), id))
            })
            .min();
        let Some((free, _, line)) = best else {
            return Ok(None);
        };
        Ok(Some(Self {
            station,
            owner: c.session.character,
            print: print.id,
            ty: print.ty,
            line,
            latest: free.saturating_add(FILETIME_MINUTE as i64),
            runs,
        }))
    }
    fn args(self) -> Vec<Arg> {
        let here = self.station;
        vec![
            location(here, None, vec![I(here), I(self.line)]),
            location(here, Some(self.owner), vec![I(self.print)]),
            location(here, Some(self.owner), vec![]),
            I(4),
            I(self.runs),
            I(1),
            I(0),
            B(false),
            Bytes(b"blah".to_vec()),
        ]
    }
    fn kw(self, authorized: Option<i64>) -> Vec<(&'static str, Arg)> {
        let mut params = vec![
            ("quoteOnly", B(authorized.is_none())),
            (
                "installedItem",
                Kv(vec![
                    ("itemID", I(self.print)),
                    ("typeID", I(self.ty)),
                    ("ownerID", I(self.owner)),
                    ("locationID", I(self.station)),
                    ("flagID", I(4)),
                ]),
            ),
            ("maxJobStartTime", I(self.latest)),
            (
                "inventionItems",
                Kv(vec![
                    ("baseItemType", Nil),
                    ("decryptorType", Nil),
                    ("outputType", Nil),
                ]),
            ),
            ("inventionOutputItemID", Nil),
        ];
        if let Some(price) = authorized {
            params.push(("authorizedCost", F(price as f64 / 100.)))
        }
        params
    }
    pub(super) async fn quote(self, c: &mut Client, estimated: &Quote) -> Result<Option<i64>> {
        let reply = c
            .service_kw(SERVICE, "InstallJob", self.args(), self.kw(None))
            .await?;
        let q = reply.root().get("quote").context("Missing quotation")?;
        let missing = q
            .get("missingMaterials")
            .context("Missing bill of materials")?;
        let cost = q
            .get("cost")
            .and_then(|x| x.float())
            .context("Missing fee")?;
        let fee = (cost * 100.).round() as i64;
        if reply.root().int("installedItemID") != Some(self.print)
            || !matches!(missing.value(), Value::Dict(_))
            || missing.pairs().next().is_some()
            || fee <= 0
            || fee > estimated.cost_minor
            || q.int("productionTime") != Some(estimated.seconds)
            || q.int("maxJobStartTime")
                .is_none_or(|v| v <= 0 || v > self.latest)
        {
            return Ok(None);
        }
        Ok(Some(fee))
    }
    pub(super) async fn install(self, c: &mut Client, fee: i64) -> Result<()> {
        c.service_kw(SERVICE, "InstallJob", self.args(), self.kw(Some(fee)))
            .await?;
        Ok(())
    }
}

pub(super) async fn deliver(c: &mut Client, job: Order) -> Result<()> {
    ensure!(
        job.station == c.session.station && job.status == 0,
        "Check this order at its station"
    );
    c.service(
        SERVICE,
        "CompleteJob",
        vec![
            location(job.station, None, vec![I(job.station)]),
            I(job.id),
            B(false),
        ],
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_unrelated_empty_list_never_authorizes_a_second_install() {
        use crate::wire::test_rows::rowset;
        let unrelated = rowset(["jobID", "activityID", "installerID"], &[], None);
        assert!(jobs(&unrelated, 77, false).is_err());
        let fields = [
            "jobID",
            "activityID",
            "installerID",
            "installedItemID",
            "installedItemTypeID",
            "containerID",
            "outputTypeID",
            "outputQuantity",
            "completed",
            "completedStatus",
            "outputItemID",
        ];
        assert!(jobs(&rowset(fields, &[], Some("jobID")), 77, false).is_err());
        assert!(
            jobs(&rowset(fields, &[], None), 77, false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn history_needs_the_original_intact_output_and_cannot_replay_after_reconnect() {
        let job = Order {
            id: 11,
            station: 61,
            blueprint: 946,
            print: 410,
            product: 599,
            units: 1,
            fee: 102664,
            begins: 50,
            ends: 60,
            status: DELIVERED,
            output: Some(800),
        };
        let hull = Item {
            id: 800,
            ty: 599,
            flag: 4,
            quantity: 1,
            packaged: true,
        };
        let other = Order {
            id: 12,
            station: 62,
            output: Some(801),
            ..job
        };
        let mut desk = Workshop {
            history: Some(vec![job, other]),
            ..Default::default()
        };
        assert!(desk.take_recovered(63, &[hull]).is_empty());
        assert_eq!(desk.take_recovered(61, &[hull]), vec![job]);
        desk.refit = Some(job);
        desk.reconnect(&Default::default(), &Default::default());
        assert!(desk.take_recovered(61, &[hull]).is_empty());
        desk.reconcile_outputs(62, &[]);
        assert_eq!(desk.refit, Some(job));
        assert!(desk.take_recovered(62, &[hull]).is_empty());
        assert!(
            desk.take_recovered(62, &[Item { id: 801, ..hull }])
                .is_empty()
        );
        let assembled = Item {
            packaged: false,
            ..hull
        };
        desk.reconcile_outputs(61, &[assembled]);
        assert_eq!(desk.refit, None);
        for saved in [
            assembled,
            Item {
                quantity: 2,
                ..hull
            },
            Item { id: 909, ..hull },
        ] {
            desk.history = Some(vec![job]);
            assert!(desk.take_recovered(61, &[saved]).is_empty());
        }
    }

    #[test]
    fn reservations_and_receipts_are_not_interchangeable() {
        let before = Order {
            id: 1,
            station: 61,
            blueprint: 1130,
            print: 410,
            product: 215,
            units: 100,
            fee: 102664,
            begins: 50,
            ends: 60,
            status: 0,
            output: None,
        };
        let basis = BatchCost::recover(&Catalog::default(), before);
        assert!(basis.matches(before));
        assert!(!basis.matches(Order {
            id: before.id + 1,
            ..before
        }));
        assert!(!basis.matches(Order {
            station: before.station + 1,
            ..before
        }));
        assert_eq!(
            [49, 50, 59, 60].map(|t| before.phase(t)),
            ["Queued", "Building", "Building", "Ready"]
        );
        let item = Item {
            id: 1001,
            ty: 215,
            flag: 4,
            quantity: 100,
            packaged: true,
        };
        let after = Order {
            status: 1,
            output: Some(1001),
            ..before
        };
        assert!(!before.receipt(before, &[item]));
        assert!(!after.receipt(Order { id: 2, ..before }, &[item]));
        assert!(!after.receipt(before, &[Item { id: 1002, ..item }]));
        assert!(!after.receipt(
            before,
            &[Item {
                quantity: 99,
                ..item
            }]
        ));
        assert!(after.receipt(before, &[item]));
        assert!(after.matches_output(61, &item));
        assert!(!after.matches_hull(61, &item));
        assert!(!after.matches_output(
            61,
            &Item {
                quantity: 101,
                ..item
            }
        ));
        assert!(!after.matches_output(
            61,
            &Item {
                quantity: 99,
                ..item
            }
        ));
        assert!(!after.matches_output(61, &Item { id: 1002, ..item }));
        let hull = Order {
            product: 599,
            units: 1,
            ..after
        };
        let ship = Item {
            ty: 599,
            quantity: 1,
            ..item
        };
        assert!(hull.matches_hull(61, &ship));
        assert!(!hull.matches_hull(62, &ship));
        assert!(!Order { status: 0, ..hull }.matches_hull(61, &ship));
        for other in [
            Item { id: 1002, ..ship },
            Item { ty: 591, ..ship },
            Item {
                packaged: false,
                ..ship
            },
            Item { flag: 5, ..ship },
            Item {
                quantity: 2,
                ..ship
            },
        ] {
            assert!(!hull.matches_hull(61, &other));
        }
        let mut shop = Workshop::default();
        shop.consignments.push(hull);
        shop.reconcile_outputs(62, &[]);
        assert!(shop.for_sale(61, &ship));
        shop.reconcile_outputs(61, &[]);
        assert!(!shop.for_sale(61, &ship));
        assert_eq!(after.phase(90), "Delivered");
        assert_eq!(timestamp(116444736000000001), Some(1));
    }
}
