//! What a customs search does away from the system's tick: looking through the hold,
//! fining the pilot, and asking for the goods.
use super::{SpaceService, system::Command};
use crate::{contact_bookmark_service::notification_event, slash_service::cash_change_event};
use anyhow::{Result, anyhow};
use crucysian_protocol::{Graph, Value, exceptions::{MessageParam, MessageParams, UserError, UserErrorArgs, UserErrorCode}, push};
use crucysian_simulation::combat::CombatRng;
use crucysian_storage::customs::CustomsSearch;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{runtime::Handle, sync::mpsc};

/// How long a pilot may take to answer. One who never does has got away, as has one who
/// leaves with the question open.
const ANSWER_WAIT: Duration = Duration::from_secs(300);
/// `const.UE_OWNERID` and `UE_TYPEIDANDQUANTITY` (01750:3742, 3759), and `UE_LIST`
/// (01209:268).
const UE_OWNERID: i64 = 2;
const UE_TYPEIDANDQUANTITY: i64 = 24;
const UE_LIST: i64 = 103;

/// `AskYesNoQuestion('ChtCustomsConfiscationConfirmation2', {'contraband', 'empire'})`.
fn question(faction: u64, found: &BTreeMap<u32, u64>) -> Graph {
    let mut graph = Graph { root: 0, nodes: Vec::new() };
    let g = &mut graph;
    let tuple = |g: &mut Graph, values: &[i64]| {
        let values = values.iter().map(|value| push(g, Value::Int(*value))).collect();
        push(g, Value::Tuple(values))
    };
    let goods = found
        .iter()
        .map(|(type_id, quantity)| tuple(g, &[UE_TYPEIDANDQUANTITY, i64::from(*type_id), *quantity as i64]))
        .collect();
    let goods = push(g, Value::List(goods));
    let (list, line) = (push(g, Value::Int(UE_LIST)), push(g, Value::Bytes(b"<br>".to_vec())));
    let goods = push(g, Value::Tuple(vec![list, goods, line]));
    let empire = tuple(g, &[UE_OWNERID, faction as i64]);
    let (goods_key, empire_key) = (push(g, Value::Bytes(b"contraband".to_vec())), push(g, Value::Bytes(b"empire".to_vec())));
    let message = push(g, Value::Bytes(b"ChtCustomsConfiscationConfirmation2".to_vec()));
    let details = push(g, Value::Dict(vec![(goods_key, goods), (empire_key, empire)]));
    graph.root = push(&mut graph, Value::Tuple(vec![message, details]));
    graph
}

impl SpaceService {
    /// What an undocking pilot confirms who carries what is forbidden here
    /// (`ShipContrabandWarningUndock`, 00090:687). Blocking.
    pub(super) fn contraband_warning(&self, faction: Option<u64>, ship: u64) -> Result<Option<UserError>> {
        let Some(forbidden) = faction.and_then(|faction| self.npcs.forbidden(faction)) else { return Ok(None) };
        let Some(stack) = self.storage.contraband_aboard(ship, forbidden)?.first().copied() else { return Ok(None) };
        let args = UserErrorArgs::Params(MessageParams::new(&[("item", MessageParam::Type(stack.type_id))])?);
        Ok(Some(UserError::new(UserErrorCode::Named("ShipContrabandWarningUndock"), args)?))
    }
    /// Search a ship. Blocking: on the worker.
    pub(super) fn customs_search(self: &Arc<Self>, owner: &mpsc::Sender<Command>, search: CustomsSearch) -> Result<()> {
        let mut found = self.storage.contraband_aboard(search.ship, &search.forbidden)?;
        // An officer does not always find what there is.
        let mut dice = CombatRng::new(search.seed);
        found.retain(|_| dice.next_f64() < search.detection);
        if found.is_empty() {
            return Ok(());
        }
        let Some(sanction) = self.storage.punish_smuggler(search.clone(), found.clone())? else { return Ok(()) };
        let character = search.character;
        if let Some(notice) = &sanction.notice {
            self.hub.notify_online(&[character], &notification_event(notice, self.limits)?);
        }
        if let Some(balance) = sanction.balance_minor {
            self.hub.notify_online(&[character], &cash_change_event(character, balance)?);
        }
        if let Some(rating) = sanction.standing {
            self.tell_standing(owner, character, Some(search.faction), rating);
        }
        if sanction.seize {
            let question = question(search.faction, &sanction.found);
            let (space, owner) = (Arc::clone(self), owner.downgrade());
            Handle::try_current()?.spawn(async move {
                let Ok(surrendered) = space.hub.ask_yes_no(character, question, &space.work, ANSWER_WAIT).await else { return };
                if !surrendered {
                    if let Some(owner) = owner.upgrade() {
                        let _ = owner.send(Command::Smuggling { search: Box::new(search), found }).await;
                    }
                    return;
                }
                let taken = async {
                    let storage = space.storage.clone();
                    space.work.submit(move || storage.confiscate(search, found))?.await?.map_err(|error| anyhow!(error))
                };
                match taken.await {
                    Ok(receipt) => space.tell_moves(character, &receipt),
                    Err(error) => eprintln!("space: seizing contraband of {character}: {error:#}"),
                }
            });
        }
        Ok(())
    }
    /// Whether a ship that customs fire on has thrown everything overboard. Blocking.
    pub(super) fn customs_recheck(&self, owner: &mpsc::Sender<Command>, search: &CustomsSearch, found: &[crucysian_storage::customs::Smuggled]) -> Result<()> {
        let aboard = self.storage.contraband_aboard(search.ship, &search.forbidden)?;
        if !aboard.iter().any(|stack| found.iter().any(|known| known.type_id == stack.type_id)) {
            let _ = owner.blocking_send(Command::Discarded { ship_id: search.ship });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_names_the_empire_and_the_goods() {
        let graph = question(500_001, &BTreeMap::from([(3721, 10), (3729, 2)]));
        let int = |node: usize| match graph.nodes[node] { Value::Int(value) => value, ref other => panic!("{other:?}") };
        let Value::Tuple(args) = &graph.nodes[graph.root] else { panic!("arguments") };
        assert_eq!(graph.nodes[args[0]], Value::Bytes(b"ChtCustomsConfiscationConfirmation2".to_vec()));
        let Value::Dict(fields) = &graph.nodes[args[1]] else { panic!("fields") };
        let field = |name: &[u8]| fields.iter().find(|(key, _)| graph.nodes[*key] == Value::Bytes(name.to_vec())).map(|(_, value)| &graph.nodes[*value]);
        let Some(Value::Tuple(empire)) = field(b"empire") else { panic!("empire") };
        assert_eq!(empire.iter().map(|node| int(*node)).collect::<Vec<_>>(), [2, 500_001]);
        let Some(Value::Tuple(list)) = field(b"contraband") else { panic!("contraband") };
        let Value::List(goods) = &graph.nodes[list[1]] else { panic!("goods") };
        let goods: Vec<Vec<i64>> = goods.iter().map(|node| match &graph.nodes[*node] {
            Value::Tuple(values) => values.iter().map(|node| int(*node)).collect(),
            other => panic!("{other:?}"),
        }).collect();
        assert_eq!((int(list[0]), goods), (103, vec![vec![24, 3721, 10], vec![24, 3729, 2]]));
    }
}
