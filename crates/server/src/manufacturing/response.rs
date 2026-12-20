//! The unbound factory and RAM views for the stock station UI. In particular,
//! the picker needs CRowsets, whereas the quote indexes skill levels by ID.
use super::*;
use crate::wire::{
    Kind::{Float, Int, Text, Time},
    rows,
};
use crucysian_storage::manufacturing::{self as m, Blueprint, Counts, Extra, Job, Quote, Recipe};
use std::collections::BTreeMap;

pub(super) fn facilities(c: &m::Catalog, region: Option<i64>) -> Out {
    rows(
        &[
            ("containerID", Int),
            ("containerTypeID", Int),
            ("containerLocationID", Int),
            ("ownerID", Int),
            ("assemblyLineTypeID", Int),
            ("quantity", Int),
        ],
        c.facilities
            .values()
            .filter(|s| Some(s.region) == region)
            .map(|s| {
                crate::row![
                    s.station,
                    s.ty,
                    s.system,
                    s.owner,
                    m::FACTORY_LINE,
                    m::STATION_LINES
                ]
            })
            .collect(),
    )
}

pub(super) fn lines(c: &m::Catalog, station: i64, at: i64, busy: &Counts) -> Out {
    let mut data = vec![];
    if let Some(s) = c.facilities.get(&station) {
        for id in s.lines() {
            let next = busy.get(&id).copied().unwrap_or(at).max(at);
            data.push(crate::row![
                id,
                m::FACTORY_LINE,
                station,
                m::INSTALL_MINOR as f64 / 100.,
                c.hourly_minor as f64 / 100.,
                0_i64,
                next,
                0.,
                0.,
                -10.,
                -10.,
                10.,
                -10.,
                10.
            ]);
        }
    }
    rows(
        &[
            ("assemblyLineID", Int),
            ("assemblyLineTypeID", Int),
            ("containerID", Int),
            ("costInstall", Float),
            ("costPerHour", Float),
            ("restrictionMask", Int),
            ("nextFreeTime", Time),
            ("discountPerGoodStandingPoint", Float),
            ("surchargePerBadStandingPoint", Float),
            ("minimumStanding", Float),
            ("minimumCharSecurity", Float),
            ("maximumCharSecurity", Float),
            ("minimumCorpSecurity", Float),
            ("maximumCorpSecurity", Float),
        ],
        data,
    )
}

pub(super) fn skills(levels: &m::Levels) -> Out {
    Out::Tuple(vec![
        numbers(&levels.0),
        Out::Dict(vec![
            (196_i64.into(), levels.slots().into()),
            (467_i64.into(), levels.labs().into()),
            (219_i64.into(), levels.time().into()),
            (369_i64.into(), levels.materials().into()),
        ]),
    ])
}

pub(crate) fn prints(owner: u64, station: Option<i64>, prints: Vec<Blueprint>) -> Out {
    if station.is_none() {
        let mut by_station = BTreeMap::<i64, i64>::new();
        for item in prints {
            *by_station.entry(item.station).or_default() += 1;
        }
        return rows(
            &[("stationID", Int), ("blueprintCount", Int)],
            by_station
                .into_iter()
                .map(|(s, n)| crate::row![s, n])
                .collect(),
        );
    }
    rows(
        &[
            ("itemID", Int),
            ("typeID", Int),
            ("ownerID", Int),
            ("locationID", Int),
            ("flagID", Int),
            ("quantity", Int),
            ("singleton", Int),
            ("stacksize", Int),
            ("customInfo", Text),
            ("productivityLevel", Int),
            ("materialLevel", Int),
            ("copy", Int),
            ("licensedProductionRunsRemaining", Int),
        ],
        prints
            .into_iter()
            .map(|bp| {
                crate::row![
                    bp.item,
                    bp.ty,
                    owner,
                    bp.station,
                    4_i64,
                    if bp.singleton > 0 {
                        -bp.singleton
                    } else {
                        bp.quantity
                    },
                    bp.singleton,
                    bp.quantity,
                    None::<String>,
                    bp.productivity_level,
                    bp.material_level,
                    i64::from(bp.singleton == 2),
                    bp.remaining
                ]
            })
            .collect(),
    )
}

pub(super) fn attributes(r: &Recipe, bp: Blueprint) -> Out {
    Out::Dict(vec![
        (Out::Name("copy"), (bp.singleton == 2).into()),
        (
            Out::Name("licensedProductionRunsRemaining"),
            bp.remaining.into(),
        ),
        (Out::Name("materialLevel"), bp.material_level.into()),
        (Out::Name("productivityLevel"), bp.productivity_level.into()),
        (Out::Name("manufacturingTime"), r.seconds.into()),
        (Out::Name("wastageFactor"), bp.waste(r).into()),
        (Out::Name("maxProductionLimit"), r.max_copy_runs.into()),
        (
            Out::Name("researchMaterialTime"),
            r.research_material.into(),
        ),
        (Out::Name("researchCopyTime"), r.research_copy.into()),
        (
            Out::Name("researchProductivityTime"),
            r.research_time.into(),
        ),
        (Out::Name("researchTechTime"), r.research_tech.into()),
        (Out::Name("productTypeID"), r.product.into()),
    ])
}
fn numbers(counts: &Counts) -> Out {
    Out::Dict(counts.iter().map(|(&t, &q)| (t.into(), q.into())).collect())
}
const MATERIALS: crate::wire::Columns = &[
    ("requiredTypeID", Int),
    ("quantity", Int),
    ("damagePerJob", Float),
    ("isSkillCheck", Int),
    ("recycle", Int),
];
fn material(counts: &Counts, skill: bool) -> Out {
    rows(
        MATERIALS,
        counts
            .iter()
            .map(|(&t, &q)| crate::row![t, q, if skill { 0. } else { 1. }, i64::from(skill), 0_i64])
            .collect(),
    )
}
fn extras(parts: &[Extra]) -> Out {
    rows(
        MATERIALS,
        parts
            .iter()
            .map(|e| crate::row![e.ty, e.quantity, e.damage, 0_i64, i64::from(e.recycle)])
            .collect(),
    )
}
pub(super) fn materials(r: &Recipe) -> Out {
    Out::Dict(vec![(
        m::FACTORY_ACTIVITY.into(),
        Out::KeyVal(vec![
            ("rawMaterials", material(&r.materials, false)),
            ("extras", extras(&r.extras)),
            ("skills", material(&r.skills, true)),
        ]),
    )])
}
pub(super) fn quote(q: &Quote) -> Out {
    let mut fields = vec![
        ("maxJobStartTime", q.starts.into()),
        ("productionTime", q.seconds.into()),
        ("cost", Out::Float(q.cost_minor as f64 / 100.)),
        ("installCost", Out::Float(m::INSTALL_MINOR as f64 / 100.)),
        (
            "usageCost",
            Out::Float((q.cost_minor - m::INSTALL_MINOR) as f64 / 100.),
        ),
        ("materialMultiplier", 1f64.into()),
        ("charMaterialMultiplier", q.material_multiplier.into()),
        // The owner's stock quote dialog halves this value for display.
        ("timeMultiplier", 1f64.into()),
        ("charTimeMultiplier", (q.time_multiplier * 2.).into()),
    ];
    let header = Out::List(fields.iter().map(|(name, _)| Out::Name(name)).collect());
    fields.push(("header", header));
    fields.push((
        "bom",
        Out::KeyVal(vec![
            ("rawMaterials", material(&q.raw, false)),
            ("wasteMaterials", material(&q.waste, false)),
            ("extras", extras(&q.extras)),
            ("skills", numbers(&q.skills)),
        ]),
    ));
    fields.push(("missingMaterials", numbers(&q.missing)));
    Out::KeyVal(vec![
        ("quote", Out::KeyVal(fields)),
        ("installedItemID", q.item.into()),
    ])
}
pub(super) fn jobs(c: &m::Catalog, jobs: &[Job]) -> Result<Out> {
    let mut data = Vec::with_capacity(jobs.len());
    for j in jobs {
        let s = c
            .facilities
            .get(&j.station)
            .context("Manufacturing facility no longer present")?;
        let display_end = if j.status == m::CANCELLED {
            j.completed.context("Missing cancellation time")?
        } else {
            j.ends
        };
        data.push(crate::row![
            j.id,
            m::FACTORY_ACTIVITY,
            j.character,
            j.blueprint,
            j.blueprint_type,
            j.character,
            s.system,
            s.station,
            s.ty,
            s.system,
            j.product,
            j.runs,
            j.installed,
            j.starts,
            display_end,
            None::<i64>,
            i64::from(j.status != 0),
            j.status,
            j.line,
            j.units,
            j.cost_minor as f64 / 100.,
            j.output
        ]);
    }
    Ok(rows(
        &[
            ("jobID", Int),
            ("activityID", Int),
            ("installerID", Int),
            ("installedItemID", Int),
            ("installedItemTypeID", Int),
            ("installedItemOwnerID", Int),
            ("installedInSolarSystemID", Int),
            ("containerID", Int),
            ("containerTypeID", Int),
            ("containerLocationID", Int),
            ("outputTypeID", Int),
            ("runs", Int),
            ("installTime", Time),
            ("beginProductionTime", Time),
            ("endProductionTime", Time),
            ("pauseProductionTime", Time),
            ("completed", Int),
            ("completedStatus", Int),
            ("assemblyLineID", Int),
            ("outputQuantity", Int),
            ("cost", Float),
            ("outputItemID", Int),
        ],
        data,
    ))
}
