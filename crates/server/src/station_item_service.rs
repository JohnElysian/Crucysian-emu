//! Exact target station-item tuple over the shared verified StationMap catalog.
//! The unused legacy hangar-graphic slot remains explicitly unknown, not zero.
use crate::{
    blocking_work::BlockingWork,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyBody, ReplyFuture, ServiceHandler, ServiceReply},
    station_map_service::StationMapService,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, rpc::ServiceRequest};
use crucysian_storage::Storage;
use std::sync::Arc;

pub const STATION_ITEM_METHODS: &[&str] = &["GetStationItemBits", "GetSolarSystem", "GetStation"];

/// Target map/cache data does not supply this obsolete field. All extracted
/// consumers only preserve it; CQ and hangar choose scenes from station type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StationHangarGraphicPolicy {
    UnknownUnusedTargetHangarGraphic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StationItemFacts {
    pub(crate) station_id: u32,
    pub(crate) solar_system_id: u32,
    owner_id: u32,
    service_mask: u32,
    type_id: u32,
}
impl StationItemFacts {
    /// Existing StationMap field order: station/system/owner/operation/type.
    /// The mask comes from that row's exact verified operation ID.
    pub(crate) fn from_verified_row(row: [i32; 5], service_mask: i32) -> Result<Self> {
        ensure!(
            row.iter().all(|n| *n > 0) && service_mask > 0,
            "invalid station item facts"
        );
        Ok(Self {
            station_id: row[0] as u32,
            solar_system_id: row[1] as u32,
            owner_id: row[2] as u32,
            service_mask: service_mask as u32,
            type_id: row[4] as u32,
        })
    }

    pub(crate) fn type_id(self) -> u32 {
        self.type_id
    }
    pub(crate) fn service_mask(self) -> u32 {
        self.service_mask
    }
    /// The immutable station entity, not a player-owned hangar item. Unique
    /// static entities use quantity one, singleton one and flagNone (zero).
    pub(crate) fn inventory_item(self) -> crucysian_storage::inventory::InventoryItem {
        crucysian_storage::inventory::InventoryItem {
            item: crucysian_storage::Item {
                id: u64::from(self.station_id),
                type_id: u64::from(self.type_id),
                owner_id: u64::from(self.owner_id),
                location_id: u64::from(self.solar_system_id),
                quantity: 1,
            },
            flag_id: 0,
            encoded_singleton: 1,
        }
    }
}

/// Target `stationSvc.GetStation`. Its callers read these fields by name, the map
/// service also reads `conquerable` to decide where the name comes from (01026:618),
/// and contract creation reads `regionID` (00178:1662).
fn station_row(
    facts: StationItemFacts,
    (constellation, region): (u32, u32),
    conquerable: bool,
    limits: Limits,
) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut state = Vec::new();
    for (name, value) in [
        (b"stationID".as_slice(), Value::Int(i64::from(facts.station_id))),
        (
            b"solarSystemID".as_slice(),
            Value::Int(i64::from(facts.solar_system_id)),
        ),
        (b"constellationID".as_slice(), Value::Int(i64::from(constellation))),
        (b"regionID".as_slice(), Value::Int(i64::from(region))),
        (
            b"stationTypeID".as_slice(),
            Value::Int(i64::from(facts.type_id)),
        ),
        (b"ownerID".as_slice(), Value::Int(i64::from(facts.owner_id))),
        (
            b"serviceMask".as_slice(),
            Value::Int(i64::from(facts.service_mask)),
        ),
        (b"conquerable".as_slice(), Value::Bool(conquerable)),
    ] {
        let key = g.nodes.len();
        g.nodes.push(Value::Bytes(name.to_vec()));
        let node = g.nodes.len();
        g.nodes.push(value);
        state.push((key, node));
    }
    let state_node = g.nodes.len();
    g.nodes.push(Value::Dict(state));
    let class = g.nodes.len();
    g.nodes.push(Value::Bytes(b"util.KeyVal".to_vec()));
    g.root = g.nodes.len();
    g.nodes.push(Value::Instance {
        class,
        state: state_node,
    });
    encode_legacy(&g, limits)?;
    Ok(g)
}

pub struct StationItemService {
    storage: Storage,
    work: BlockingWork,
    map: Arc<StationMapService>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    policy: StationHangarGraphicPolicy,
}
impl StationItemService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        map: Arc<StationMapService>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        policy: StationHangarGraphicPolicy,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings) && map.uses_storage(&storage),
            "station item authority mismatch"
        );
        ensure!(
            limits.nodes >= 6 && limits.container_items >= 5,
            "station item graph limits"
        );
        Ok(Self {
            storage,
            work,
            map,
            strings,
            limits,
            policy,
        })
    }
    pub fn hangar_graphic_policy(&self) -> StationHangarGraphicPolicy {
        self.policy
    }
}
impl ServiceHandler for StationItemService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("station item requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "station item session authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("station item requires selected character")?;
            let g = request.graph();
            let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
                bail!("station read argument tuple required");
            };
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
            if method == b"GetStation" {
                ensure!(args.len() == 1, "station lookup takes one identity");
                let id = crate::bulk_service::integer(
                    g.nodes.get(args[0]).context("missing station identity")?,
                )?;
                let Some(facts) = u64::try_from(id)
                    .ok()
                    .and_then(|id| self.map.station_facts(id))
                else {
                    return Ok(ServiceReply::public_error(
                        crucysian_protocol::exceptions::PublicError::BadRequest,
                    ));
                };
                let conquerable = self.map.is_conquerable(facts.station_id);
                let parents = self
                    .map
                    .system_parents(facts.solar_system_id)
                    .context("station system missing from the verified map")?;
                // Cached by the client for the run, like the target's: the asset window
                // asks once per row, which would otherwise be thousands of round trips.
                let row = station_row(facts, parents, conquerable, self.limits)?;
                return crate::service_registry::cached_method_reply(
                    request.held_checksum(),
                    &row,
                    "run",
                    self.limits,
                );
            }
            let system = match method {
                b"GetStationItemBits" => {
                    ensure!(args.is_empty(), "station item takes no arguments");
                    None
                }
                b"GetSolarSystem" => {
                    ensure!(args.len() == 1, "solar-system lookup takes one identity");
                    let id = crate::bulk_service::integer(
                        g.nodes
                            .get(args[0])
                            .context("missing solar-system identity")?,
                    )?;
                    ensure!(
                        (1..=i64::from(i32::MAX)).contains(&id),
                        "invalid solar-system lookup identity"
                    );
                    Some(id as u32)
                }
                _ => bail!("unsupported station read method"),
            };
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(g.nodes.get(kwargs), Some(Value::Dict(a)) if a.is_empty()),
                    "station item takes no keywords"
                );
            }
            let (storage, map, expected, limits, policy) = (
                self.storage.clone(),
                Arc::clone(&self.map),
                Arc::clone(&selected),
                self.limits,
                self.policy,
            );
            let reply = self
                .work
                .submit(move || -> Result<_> {
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &current),
                        "station item selected context changed"
                    );
                    // A solar system's row needs no station: it is asked for in space too.
                    if let Some(system) = system {
                        let (base, extra, root) = map.solar_system_row(system)?;
                        // Retain both selected authority and the exact static
                        // publication through encoding and socket write.
                        return Ok(ServiceReply {
                            body: ReplyBody::Overlay { base, extra, root },
                            session_change: None,
                            pre_session_change: None,
                            pre_response: Vec::new(),
                            commit: None,
                            _hold: Some(Arc::new((guard, map))),
                            object_references: vec![],
                        });
                    }
                    let facts = map.selected_station_item(&current)?;
                    Ok(ServiceReply::guarded_graph(
                        Arc::new(project(facts, policy, limits)?),
                        guard,
                    ))
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|s| Arc::ptr_eq(&s, &selected)),
                "station item selection revoked during preparation"
            );
            Ok(reply)
        })
    }
}

fn project(
    facts: StationItemFacts,
    policy: StationHangarGraphicPolicy,
    limits: Limits,
) -> Result<Graph> {
    // 00721.Eve.SetStationItemBits raw constants establish this exact order;
    // 00224.OnStationOwnerChanged independently reconstructs the same tuple.
    let graphic = match policy {
        StationHangarGraphicPolicy::UnknownUnusedTargetHangarGraphic => Value::None,
    };
    let graph = Graph {
        root: 5,
        nodes: vec![
            graphic,
            Value::Int(i64::from(facts.owner_id)),
            Value::Int(i64::from(facts.station_id)),
            Value::Int(i64::from(facts.service_mask)),
            Value::Int(i64::from(facts.type_id)),
            Value::Tuple(vec![0, 1, 2, 3, 4]),
        ],
    };
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::decode;
    #[test]
    fn station_bits_preserve_target_slot_order_actual_mask_and_unknown_legacy_graphic() -> Result<()>
    {
        let facts = StationItemFacts::from_verified_row(
            [60_003_760, 30_000_142, 1_000_035, 14, 1529],
            64 | 8192,
        )?;
        let graph = project(
            facts,
            StationHangarGraphicPolicy::UnknownUnusedTargetHangarGraphic,
            Limits::default(),
        )?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Tuple(parts) = &graph.nodes[graph.root] else {
            panic!("five station bits")
        };
        assert_eq!(parts.len(), 5);
        assert!(matches!(graph.nodes[parts[0]], Value::None));
        assert_eq!(
            parts[1..]
                .iter()
                .map(|&i| match graph.nodes[i] {
                    Value::Int(n) => n,
                    _ => panic!("station integer"),
                })
                .collect::<Vec<_>>(),
            vec![1_000_035, 60_003_760, 8256, 1529]
        );
        assert!(StationItemFacts::from_verified_row([1, 2, 3, 4, 5], 0).is_err());
        assert!(StationItemFacts::from_verified_row([1, 2, 0, 4, 5], 64).is_err());
        assert!(
            project(
                facts,
                StationHangarGraphicPolicy::UnknownUnusedTargetHangarGraphic,
                Limits {
                    bytes: 4,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        Ok(())
    }
}
