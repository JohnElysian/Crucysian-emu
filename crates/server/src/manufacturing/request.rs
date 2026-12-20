//! Validate the stock station paths in full. Only the selected character's
//! personal hangar is supported. The client never supplies production facts.
use super::*;
use crate::wire::In;
use crucysian_storage::manufacturing::Install;

#[derive(Debug)]
pub(super) enum Action {
    Facilities(bool),
    Lines(i64),
    Skills,
    Jobs {
        completed: bool,
        personal: bool,
    },
    Print(i64),
    Materials(i64),
    Quote(Install),
    Confirm(Install, i64),
    Complete {
        station: i64,
        job: i64,
        cancel: bool,
    },
}
fn list(x: &In) -> Result<&[In]> {
    let In::List(v) = x else {
        bail!("Expected a location path")
    };
    Ok(v)
}
fn positive(x: &In) -> Result<i64> {
    let In::Int(v) = x else {
        bail!("Expected an integer identity")
    };
    ensure!(*v > 0, "Invalid identity");
    Ok(*v)
}
fn switch(value: Option<&In>) -> Result<bool> {
    match value {
        Some(In::Int(1) | In::Bool(true)) => Ok(true),
        Some(In::Int(0) | In::Bool(false)) => Ok(false),
        _ => bail!("Expected a selection"),
    }
}
fn path(x: &In, owner: Option<i64>) -> Result<(i64, &[In])> {
    let [location, bins, items] = list(x)? else {
        bail!("Invalid location")
    };
    let [station, In::Int(15)] = list(location)? else {
        bail!("Station required")
    };
    let station = positive(station)?;
    match (list(bins)?, owner) {
        ([], None) => {}
        ([step], Some(character)) => {
            ensure!(
                list(step)? == [In::Int(station), In::Int(character), In::Int(4)],
                "Personal hangar required"
            );
        }
        _ => bail!("Invalid storage path"),
    };
    Ok((station, list(items)?))
}
fn install(a: &Args, owner: i64) -> Result<Action> {
    ensure!(
        a.len() == 9
            && a.int(3)? == 4
            && a.int(5)? == 1
            && a.int(6)? == 0
            && !switch(a.items.get(7))?,
        "Only personal manufacturing jobs are supported"
    );
    let (station, installation) = path(&a.items[0], None)?;
    let [port, line] = installation else {
        bail!("Choose a line")
    };
    ensure!(positive(port)? == station, "Installation changed");
    let (bp_at, items) = path(&a.items[1], Some(owner))?;
    let [item] = items else {
        bail!("Choose one blueprint")
    };
    let (stock_at, stock) = path(&a.items[2], Some(owner))?;
    ensure!(
        bp_at == station && stock_at == station && stock.is_empty(),
        "Use one station"
    );
    let blueprint = positive(item)?;
    if let Some(print) = a.keyword("installedItem") {
        for (name, expected) in [
            ("itemID", blueprint),
            ("locationID", station),
            ("ownerID", owner),
            ("flagID", 4),
        ] {
            if let Some(v) = print.field(name) {
                ensure!(v.as_int() == Some(expected), "Mismatched blueprint");
            }
        }
    }
    let request = Install {
        station,
        line: positive(line)?,
        blueprint,
        runs: positive(&a.items[4])?,
        latest_start: positive(
            a.keyword("maxJobStartTime")
                .context("Missing queue deadline")?,
        )?,
    };
    Ok(if switch(a.keyword("quoteOnly"))? {
        Action::Quote(request)
    } else {
        Action::Confirm(
            request,
            a.keyword("authorizedCost")
                .context("Authorize the installation price")?
                .isk_minor()?,
        )
    })
}

pub(super) fn parse(method: &[u8], a: &Args, owner: i64, corp: i64) -> Result<Action> {
    Ok(match (method, a.items.as_slice()) {
        (b"AssemblyLinesSelectPublic", []) => Action::Facilities(true),
        (
            b"AssemblyLinesSelectCorp"
            | b"AssemblyLinesSelectPrivate"
            | b"AssemblyLinesSelectAlliance",
            [],
        ) => Action::Facilities(false),
        (b"AssemblyLinesGet", [station]) => Action::Lines(positive(station)?),
        (b"GetRelevantCharSkills", []) => Action::Skills,
        (b"GetJobs2", [id, done]) => {
            let selected = positive(id)?;
            ensure!(selected == owner || selected == corp, "Not a member");
            Action::Jobs {
                completed: switch(Some(done))?,
                personal: selected == owner,
            }
        }
        (b"GetBlueprintAttributes", [bp]) => Action::Print(positive(bp)?),
        (b"GetMaterialsForTypeWithActivity", [ty]) => Action::Materials(positive(ty)?),
        (b"InstallJob", _) => install(a, owner)?,
        (b"CompleteJob", [location, job, cancel]) => {
            let (station, places) = path(location, None)?;
            ensure!(places == [In::Int(station)], "Different delivery station");
            Action::Complete {
                station,
                job: positive(job)?,
                cancel: switch(Some(cancel))?,
            }
        }
        _ => bail!("Unknown station request"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn command() -> Args {
        use In::*;
        let path = |hangar: bool, items: Vec<In>| {
            List(vec![
                List(vec![Int(60_000_004), Int(15)]),
                List(if hangar {
                    vec![List(vec![Int(60_000_004), Int(90_000_023), Int(4)])]
                } else {
                    vec![]
                }),
                List(items),
            ])
        };
        Args {
            items: vec![
                path(false, vec![Int(60_000_004), Int(258)]),
                path(true, vec![Int(717)]),
                path(true, vec![]),
                Int(4),
                Int(2),
                Int(1),
                Int(0),
                Bool(false),
                Text("blah".into()),
            ],
            keywords: vec![
                ("quoteOnly".into(), Int(1)),
                ("maxJobStartTime".into(), Int(134_000_000_000_000_000)),
            ],
        }
    }
    #[test]
    fn paths_owner_activity_price_and_delivery_are_checked() -> Result<()> {
        let mut a = command();
        assert!(matches!(
            install(&a, 90_000_023)?,
            Action::Quote(Install {
                blueprint: 717,
                line: 258,
                ..
            })
        ));
        assert!(install(&a, 90_000_001).is_err());
        a.keywords[0].1 = In::Int(0);
        assert!(install(&a, 90_000_023).is_err());
        a.keywords
            .push(("authorizedCost".into(), In::Float(1053.28)));
        assert!(matches!(
            install(&a, 90_000_023)?,
            Action::Confirm(_, 105328)
        ));
        for (index, value) in [(3, 5), (4, 0), (5, 3), (6, 1), (7, 1)] {
            let mut b = a.clone();
            b.items[index] = In::Int(value);
            assert!(install(&b, 90_000_023).is_err());
        }
        assert!(
            parse(
                b"CompleteJob",
                &Args {
                    items: vec![a.items[0].clone(), In::Int(17), In::Bool(false)],
                    ..Default::default()
                },
                90_000_023,
                50
            )
            .is_err()
        );
        Ok(())
    }
}
