//! Pure, bounded projection of the 29 build-360229 character-selection fields.
//!
//! Field consumers are recorded in CHARACTER_SELECTION_EVIDENCE.md. Descriptor
//! order, I8/R8 widths and the CRowset representation are explicit project policy;
//! they are not a recovered historical server schema or native certification.
use anyhow::{Result, ensure};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, pack_dbrow_literals};

const I8: i64 = 20;
const R8: i64 = 5;
const FILETIME: i64 = 64;
const WSTR: i64 = 130;
const COLUMNS: [(&[u8], i64); 29] = [
    (b"unreadMailCount", I8),
    (b"upcomingEventCount", I8),
    (b"unprocessedNotifications", I8),
    (b"petitionMessage", WSTR),
    (b"gender", I8),
    (b"bloodlineID", I8),
    (b"createDateTime", FILETIME),
    (b"startDateTime", FILETIME),
    (b"corporationID", I8),
    (b"worldSpaceID", I8),
    (b"stationID", I8),
    (b"solarSystemID", I8),
    (b"constellationID", I8),
    (b"regionID", I8),
    (b"allianceID", I8),
    (b"shortName", WSTR),
    (b"allianceMemberStartDate", FILETIME),
    (b"bounty", R8),
    (b"skillQueueEndTime", FILETIME),
    (b"skillPoints", R8),
    (b"shipTypeID", I8),
    (b"shipName", WSTR),
    (b"securityRating", R8),
    (b"title", WSTR),
    (b"balance", R8),
    (b"aurBalance", R8),
    (b"daysLeft", I8),
    (b"userType", I8),
    (b"paperDollState", I8),
];
const FIXED_COLUMNS: usize = 25;
const RAW_BYTES: usize = FIXED_COLUMNS * 8 + COLUMNS.len().div_ceil(8);
const MAX_TEXT_UNITS: usize = 4096;

/// Canonical integer units and their explicitly chosen display denomination.
/// Ledger arithmetic never uses the resulting approximate display float.
#[derive(Debug, Clone, Copy)]
pub struct CurrencyMinor {
    pub minor_units: i64,
    pub minor_units_per_unit: u32,
}
impl CurrencyMinor {
    pub fn display_amount(self) -> Result<f64> {
        const MAX_EXACT_INTEGER: i64 = (1_i64 << 53) - 1;
        ensure!(self.minor_units_per_unit > 0, "zero currency denomination");
        ensure!(
            (-MAX_EXACT_INTEGER..=MAX_EXACT_INTEGER).contains(&self.minor_units),
            "currency exceeds exact integer display range"
        );
        let units = self.minor_units as f64;
        let scale = f64::from(self.minor_units_per_unit);
        let display = units / scale;
        ensure!(
            display.is_finite() && (display * scale).round() == units,
            "currency loses a minor unit during display conversion"
        );
        Ok(display)
    }
}

/// Actual target constants 01209.py:244–248, not a synthesized customization state.
#[derive(Debug, Clone, Copy)]
#[repr(i64)]
pub enum PaperDollState {
    NoRecustomization = 0,
    Resculpting = 1,
    NoExistingCustomization = 2,
    FullRecustomizing = 3,
    ForceRecustomize = 4,
}

/// Complete, consistent input from an already authorized authority snapshot.
/// None means *known absent*, never an unknown or uninitialized domain. This
/// encoder does not establish ownership, completeness, a control claim or state.
#[derive(Debug, Clone)]
pub struct CharacterDetailInput {
    pub account_id: u64,
    pub character_id: u64,
    pub unread_mail_count: u64,
    pub upcoming_event_count: u64,
    pub unprocessed_notifications: u64,
    pub petition_message: String,
    pub gender: u8,
    pub bloodline_id: u64,
    pub create_date_time: u64,
    pub start_date_time: u64,
    pub corporation_id: u64,
    pub world_space_id: Option<u64>,
    pub station_id: Option<u64>,
    pub solar_system_id: u64,
    pub constellation_id: Option<u64>,
    pub region_id: Option<u64>,
    pub alliance_id: Option<u64>,
    pub short_name: Option<String>,
    pub alliance_member_start_date: Option<u64>,
    pub bounty: CurrencyMinor,
    pub skill_queue_end_time: Option<u64>,
    pub skill_points: f64,
    pub ship_type_id: Option<u64>,
    pub ship_name: Option<String>,
    pub security_rating: f64,
    pub title: String,
    pub balance: CurrencyMinor,
    pub aur_balance: CurrencyMinor,
    pub days_left: Option<i64>,
    pub user_type: i32,
    pub paper_doll_state: PaperDollState,
}

/// Prepared immutable descriptor, shared across projections outside the sim tick.
pub struct CharacterDetailProjection {
    descriptor: Graph,
}
impl CharacterDetailProjection {
    pub fn new(limits: Limits) -> Result<Self> {
        ensure!(
            COLUMNS.len() <= limits.container_items,
            "detail column budget"
        );
        ensure!(limits.nodes >= 92, "detail descriptor node budget");
        let mut graph = Graph {
            root: 0,
            nodes: Vec::with_capacity(92),
        };
        let class = push(&mut graph, Value::Global(b"blue.DBRowDescriptor".to_vec()));
        let mut columns = Vec::with_capacity(COLUMNS.len());
        for (name, kind) in COLUMNS {
            let key = push(&mut graph, Value::Bytes(name.to_vec()));
            let kind = push(&mut graph, Value::Int(kind));
            columns.push(push(&mut graph, Value::Tuple(vec![key, kind])));
        }
        let columns = push(&mut graph, Value::Tuple(columns));
        let args = push(&mut graph, Value::Tuple(vec![columns]));
        let ctor = push(&mut graph, Value::Tuple(vec![class, args]));
        graph.root = push(
            &mut graph,
            Value::Reduce {
                data: ctor,
                list: vec![],
                dict: vec![],
            },
        );
        encode_legacy(&graph, limits)?;
        Ok(Self { descriptor: graph })
    }

    /// One owned CRowset row, supporting result[0], row attributes and columns.
    /// Identity equality is an additional guard, not a substitute for a storage
    /// ownership check and publication fence at the calling service boundary.
    pub fn project(
        &self,
        authenticated_account_id: u64,
        input: &CharacterDetailInput,
        limits: Limits,
    ) -> Result<Graph> {
        ensure!(
            authenticated_account_id == input.account_id,
            "foreign character details"
        );
        positive(input.account_id)?;
        positive(input.character_id)?;
        ensure!(
            input.gender <= 1 && input.user_type > 0,
            "invalid detail identity state"
        );
        ensure!(input.security_rating.is_finite(), "invalid security rating");
        ensure!(
            input.skill_points.is_finite() && input.skill_points >= 0.0,
            "invalid owned skill points"
        );
        ensure!(
            input.bounty.minor_units >= 0 && input.aur_balance.minor_units >= 0,
            "negative nonnegative currency"
        );
        ensure!(
            input.alliance_id.is_some() == input.alliance_member_start_date.is_some(),
            "incomplete alliance membership"
        );
        ensure!(
            input.alliance_id.is_some() || input.short_name.is_none(),
            "ticker without alliance"
        );
        ensure!(
            input.ship_type_id.is_some() || input.ship_name.is_none(),
            "name without active ship"
        );
        ensure!(
            COLUMNS.len() <= limits.container_items
                && self.descriptor.nodes.len() + 12 <= limits.nodes,
            "detail graph budget"
        );
        for text in [
            Some(input.petition_message.as_str()),
            input.short_name.as_deref(),
            input.ship_name.as_deref(),
            Some(input.title.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            ensure!(
                text.len() <= MAX_TEXT_UNITS * 4 && text.encode_utf16().count() <= MAX_TEXT_UNITS,
                "detail text budget"
            );
        }
        let fields = [
            Cell::Integer(signed(input.unread_mail_count)?),
            Cell::Integer(signed(input.upcoming_event_count)?),
            Cell::Integer(signed(input.unprocessed_notifications)?),
            Cell::Text(Some(&input.petition_message)),
            Cell::Integer(i64::from(input.gender)),
            Cell::Integer(positive(input.bloodline_id)?),
            Cell::Time(Some(positive(input.create_date_time)? as u64)),
            Cell::Time(Some(positive(input.start_date_time)? as u64)),
            Cell::Integer(positive(input.corporation_id)?),
            Cell::OptionalInteger(optional_id(input.world_space_id)?),
            Cell::OptionalInteger(optional_id(input.station_id)?),
            Cell::Integer(positive(input.solar_system_id)?),
            Cell::OptionalInteger(optional_id(input.constellation_id)?),
            Cell::OptionalInteger(optional_id(input.region_id)?),
            Cell::OptionalInteger(optional_id(input.alliance_id)?),
            Cell::Text(input.short_name.as_deref()),
            Cell::Time(
                input
                    .alliance_member_start_date
                    .map(positive)
                    .transpose()?
                    .map(|n| n as u64),
            ),
            Cell::Float(input.bounty.display_amount()?),
            Cell::Time(
                input
                    .skill_queue_end_time
                    .map(signed)
                    .transpose()?
                    .map(|n| n as u64),
            ),
            Cell::Float(input.skill_points),
            Cell::OptionalInteger(optional_id(input.ship_type_id)?),
            Cell::Text(input.ship_name.as_deref()),
            Cell::Float(input.security_rating),
            Cell::Text(Some(&input.title)),
            Cell::Float(input.balance.display_amount()?),
            Cell::Float(input.aur_balance.display_amount()?),
            Cell::OptionalInteger(input.days_left),
            Cell::Integer(i64::from(input.user_type)),
            Cell::Integer(input.paper_doll_state as i64),
        ];
        let mut graph = self.descriptor.clone();
        let descriptor = graph.root;
        let none = push(&mut graph, Value::None);
        let mut objects = Vec::with_capacity(4);
        let mut raw = [0u8; RAW_BYTES];
        let mut offset = 0;
        // All nonobject columns deliberately use eight-byte DBTYPEs, so Blue's
        // size grouping preserves their relative order; objects retain theirs.
        for (index, cell) in fields.into_iter().enumerate() {
            let bytes = match cell {
                Cell::Text(value) => {
                    objects.push(if let Some(value) = value {
                        push(&mut graph, Value::Unicode(value.to_owned()))
                    } else {
                        none
                    });
                    if value.is_none() {
                        raw[FIXED_COLUMNS * 8 + index / 8] |= 1 << (index % 8);
                    }
                    continue;
                }
                Cell::Integer(value) => Some(value.to_le_bytes()),
                Cell::OptionalInteger(value) => value.map(i64::to_le_bytes),
                Cell::Time(value) => value.map(u64::to_le_bytes),
                Cell::Float(value) => Some(value.to_le_bytes()),
            };
            if let Some(bytes) = bytes {
                raw[offset..offset + 8].copy_from_slice(&bytes);
            } else {
                raw[FIXED_COLUMNS * 8 + index / 8] |= 1 << (index % 8);
            }
            offset += 8;
        }
        let row = push(
            &mut graph,
            Value::DbRow {
                descriptor,
                packed: pack_dbrow_literals(&raw, limits.bytes)?,
                objects,
            },
        );
        let class = push(&mut graph, Value::Global(b"dbutil.CRowset".to_vec()));
        let class = push(&mut graph, Value::Tuple(vec![class]));
        let header = push(&mut graph, Value::Bytes(b"header".to_vec()));
        let state = push(&mut graph, Value::Dict(vec![(header, descriptor)]));
        let state = push(&mut graph, Value::Tuple(vec![class, state]));
        graph.root = push(
            &mut graph,
            Value::NewObj {
                data: state,
                list: vec![row],
                dict: vec![],
            },
        );
        // The exact aggregate encoder limit includes descriptor, text and packed
        // bytes. Work is bounded to one small row before reaching this check.
        encode_legacy(&graph, limits)?;
        Ok(graph)
    }
}

enum Cell<'a> {
    Integer(i64),
    OptionalInteger(Option<i64>),
    Time(Option<u64>),
    Float(f64),
    Text(Option<&'a str>),
}
fn signed(value: u64) -> Result<i64> {
    Ok(i64::try_from(value)?)
}
fn positive(value: u64) -> Result<i64> {
    ensure!(value > 0, "zero detail identifier or required timestamp");
    signed(value)
}
fn optional_id(value: Option<u64>) -> Result<Option<i64>> {
    value.map(positive).transpose()
}
use crucysian_protocol::push;

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, decode, resolve_bytes};
    use std::collections::BTreeMap;

    fn input() -> CharacterDetailInput {
        CharacterDetailInput {
            account_id: 7,
            character_id: 9_000_000_001,
            unread_mail_count: 3,
            upcoming_event_count: 4,
            unprocessed_notifications: 5,
            petition_message: "A real message".into(),
            gender: 1,
            bloodline_id: 2,
            create_date_time: 133_000_000_000_000_001,
            start_date_time: 133_000_000_000_000_002,
            corporation_id: 1_000_044,
            world_space_id: Some(9_000_000_002),
            station_id: Some(60_003_760),
            solar_system_id: 30_000_142,
            constellation_id: Some(20_000_020),
            region_id: Some(10_000_002),
            alliance_id: Some(9_000_000_003),
            short_name: Some("Δ&Co".into()),
            alliance_member_start_date: Some(133_000_000_000_000_003),
            bounty: CurrencyMinor {
                minor_units: 12345,
                minor_units_per_unit: 100,
            },
            skill_queue_end_time: Some(133_000_000_000_000_004),
            skill_points: 45_678.25,
            ship_type_id: Some(606),
            ship_name: Some("Pilot's <ship> & 星".into()),
            security_rating: -1.25,
            title: "".into(),
            balance: CurrencyMinor {
                minor_units: -54321,
                minor_units_per_unit: 100,
            },
            aur_balance: CurrencyMinor {
                minor_units: 77,
                minor_units_per_unit: 1,
            },
            days_left: Some(-2),
            user_type: 23,
            paper_doll_state: PaperDollState::FullRecustomizing,
        }
    }

    fn fields(graph: &Graph) -> Result<BTreeMap<String, DbCell>> {
        let Value::NewObj { data, list, dict } = &graph.nodes[graph.root] else {
            anyhow::bail!("expected indexable CRowset");
        };
        assert_eq!(list.len(), 1);
        assert!(dict.is_empty());
        let Value::Tuple(state) = &graph.nodes[*data] else {
            anyhow::bail!("rowset state")
        };
        let Value::Tuple(class) = &graph.nodes[state[0]] else {
            anyhow::bail!("rowset ctor")
        };
        assert!(matches!(&graph.nodes[class[0]], Value::Global(name) if name == b"dbutil.CRowset"));
        let Value::Dict(header) = &graph.nodes[state[1]] else {
            anyhow::bail!("rowset header")
        };
        assert_eq!(header.len(), 1);
        assert_eq!(resolve_bytes(graph, header[0].0, &[])?, b"header");
        let Value::DbRow { descriptor, .. } = &graph.nodes[list[0]] else {
            anyhow::bail!("row")
        };
        assert_eq!(header[0].1, *descriptor);
        let (columns, cells) = dbrow_cells(graph, list[0])?;
        columns
            .into_iter()
            .zip(cells)
            .map(|(column, cell)| {
                Ok((
                    std::str::from_utf8(resolve_bytes(graph, column.name, &[])?)?.to_owned(),
                    cell,
                ))
            })
            .collect()
    }

    fn roundtrip(
        encoder: &CharacterDetailProjection,
        input: &CharacterDetailInput,
    ) -> Result<Graph> {
        let limits = Limits::default();
        let graph = encoder.project(7, input, limits)?;
        Ok(decode(&encode_legacy(&graph, limits)?, limits)?)
    }

    #[test]
    fn one_owned_wire_row_preserves_all_consumer_fields() -> Result<()> {
        let encoder = CharacterDetailProjection::new(Limits::default())?;
        let graph = roundtrip(&encoder, &input())?;
        let actual = fields(&graph)?;
        let expected = [
            ("unreadMailCount", DbCell::Signed(3)),
            ("upcomingEventCount", DbCell::Signed(4)),
            ("unprocessedNotifications", DbCell::Signed(5)),
            ("gender", DbCell::Signed(1)),
            ("bloodlineID", DbCell::Signed(2)),
            ("createDateTime", DbCell::Unsigned(133_000_000_000_000_001)),
            ("startDateTime", DbCell::Unsigned(133_000_000_000_000_002)),
            ("corporationID", DbCell::Signed(1_000_044)),
            ("worldSpaceID", DbCell::Signed(9_000_000_002)),
            ("stationID", DbCell::Signed(60_003_760)),
            ("solarSystemID", DbCell::Signed(30_000_142)),
            ("constellationID", DbCell::Signed(20_000_020)),
            ("regionID", DbCell::Signed(10_000_002)),
            ("allianceID", DbCell::Signed(9_000_000_003)),
            (
                "allianceMemberStartDate",
                DbCell::Unsigned(133_000_000_000_000_003),
            ),
            ("bounty", DbCell::Float64(123.45)),
            (
                "skillQueueEndTime",
                DbCell::Unsigned(133_000_000_000_000_004),
            ),
            ("skillPoints", DbCell::Float64(45_678.25)),
            ("shipTypeID", DbCell::Signed(606)),
            ("securityRating", DbCell::Float64(-1.25)),
            ("balance", DbCell::Float64(-543.21)),
            ("aurBalance", DbCell::Float64(77.0)),
            ("daysLeft", DbCell::Signed(-2)),
            ("userType", DbCell::Signed(23)),
            ("paperDollState", DbCell::Signed(3)),
        ];
        assert_eq!(actual.len(), 29);
        for (name, value) in expected {
            assert_eq!(actual[name], value, "{name}");
        }
        for (name, text) in [
            ("petitionMessage", "A real message"),
            ("shortName", "Δ&Co"),
            ("shipName", "Pilot's <ship> & 星"),
            ("title", ""),
        ] {
            let DbCell::Object(node) = actual[name] else {
                anyhow::bail!("text object")
            };
            assert_eq!(graph.nodes[node], Value::Unicode(text.into()));
        }
        Ok(())
    }

    #[test]
    fn known_absence_stays_null_and_zero_queue_is_not_null() -> Result<()> {
        let encoder = CharacterDetailProjection::new(Limits::default())?;
        let mut input = input();
        input.world_space_id = None;
        input.station_id = None;
        input.constellation_id = None;
        input.region_id = None;
        input.alliance_id = None;
        input.short_name = None;
        input.alliance_member_start_date = None;
        input.skill_queue_end_time = None;
        input.ship_type_id = None;
        input.ship_name = None;
        input.days_left = None;
        let actual = fields(&roundtrip(&encoder, &input)?)?;
        for name in [
            "worldSpaceID",
            "stationID",
            "constellationID",
            "regionID",
            "allianceID",
            "shortName",
            "allianceMemberStartDate",
            "skillQueueEndTime",
            "shipTypeID",
            "shipName",
            "daysLeft",
        ] {
            assert_eq!(actual[name], DbCell::Null, "{name}");
        }
        input.skill_queue_end_time = Some(0);
        assert_eq!(
            fields(&roundtrip(&encoder, &input)?)?["skillQueueEndTime"],
            DbCell::Unsigned(0)
        );
        Ok(())
    }

    #[test]
    fn foreign_invalid_and_oversized_inputs_fail_without_defaults() -> Result<()> {
        let limits = Limits::default();
        let encoder = CharacterDetailProjection::new(limits)?;
        assert!(encoder.project(8, &input(), limits).is_err());
        for mutate in [
            (|v: &mut CharacterDetailInput| v.character_id = 0) as fn(&mut CharacterDetailInput),
            |v| v.unread_mail_count = u64::MAX,
            |v| v.create_date_time = 0,
            |v| v.solar_system_id = u64::MAX,
            |v| v.world_space_id = Some(0),
            |v| v.gender = 2,
            |v| v.alliance_member_start_date = None,
            |v| v.ship_type_id = None,
            |v| v.skill_points = f64::NAN,
            |v| v.security_rating = f64::INFINITY,
            |v| v.bounty.minor_units = -1,
            |v| v.aur_balance.minor_units_per_unit = 0,
            |v| v.title = "星".repeat(MAX_TEXT_UNITS + 1),
        ] {
            let mut value = input();
            mutate(&mut value);
            assert!(encoder.project(7, &value, limits).is_err());
        }
        for budget in [
            Limits { bytes: 1, ..limits },
            Limits {
                nodes: 100,
                ..limits
            },
            Limits {
                container_items: 28,
                ..limits
            },
            Limits { depth: 1, ..limits },
        ] {
            assert!(encoder.project(7, &input(), budget).is_err());
        }
        assert!(
            CurrencyMinor {
                minor_units: i64::MAX,
                minor_units_per_unit: 100
            }
            .display_amount()
            .is_err()
        );
        assert!(
            CurrencyMinor {
                minor_units: 1,
                minor_units_per_unit: 0
            }
            .display_amount()
            .is_err()
        );
        assert_eq!(
            CurrencyMinor {
                minor_units: 1_234_567,
                minor_units_per_unit: 100
            }
            .display_amount()?,
            12_345.67
        );
        Ok(())
    }
}
