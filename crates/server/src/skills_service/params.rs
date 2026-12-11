use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::skills::{MAX_QUEUE, SkillRejection, TrainingAttributes};
use crucysian_protocol::{Graph, NodeId, Value};
use crucysian_storage::skills::QueueEntry;

#[derive(Debug, Clone)]
pub(super) enum Action {
    Queue,
    End,
    History,
    RemapInfo,
    Save(Vec<QueueEntry>),
    Append(QueueEntry),
    StartType(u32),
    StartItem { item: u64, location: u64 },
    Stop,
    Remap(TrainingAttributes),
    ApplyFree { type_id: u32, points: u64 },
    InjectBooks { items: Vec<u64>, location: u64 },
    AddImplant(u64),
    RemoveImplant(u64),
    /// CharUseBooster(itemID, locationID) (00803.py:5345).
    UseBooster { item: u64, location: u64 },
    /// What modifies one training attribute (164-168): the remap window's implant column.
    AttributeModifiers(u32),
}
pub(super) fn tuple(g: &Graph, node: NodeId) -> Result<&[NodeId]> {
    match g.nodes.get(node) {
        Some(Value::Tuple(v)) => Ok(v),
        _ => bail!("expected skill argument tuple"),
    }
}
pub(super) fn integer(g: &Graph, node: NodeId) -> Result<i64> {
    crate::bulk_service::integer(g.nodes.get(node).context("missing skill integer")?)
}
pub(super) fn empty_keywords(g: &Graph, node: Option<NodeId>) -> Result<()> {
    if let Some(node) = node {
        ensure!(
            matches!(g.nodes.get(node), Some(Value::Dict(v)) if v.is_empty()),
            "unsupported skill keywords"
        );
    }
    Ok(())
}
fn type_id(g: &Graph, node: NodeId) -> Result<u32> {
    let n = integer(g, node)?;
    ensure!((1..=i32::MAX as i64).contains(&n), "invalid skill type");
    Ok(n as u32)
}
fn entry(g: &Graph, node: NodeId) -> Result<QueueEntry> {
    let a = tuple(g, node)?;
    ensure!(a.len() == 2, "invalid skill queue entry");
    // The stock queue stores `skill.skillLevel + 1` without converting it;
    // Dogma can supply the underlying attribute as an integral float.
    let level = match g.nodes.get(a[1]) {
        Some(Value::Float(value))
            if value.is_finite() && (1.0..=5.0).contains(value) && value.fract() == 0.0 =>
        {
            *value as u8
        }
        Some(Value::Float(_)) => bail!("invalid queued skill level"),
        _ => {
            let value = integer(g, a[1])?;
            ensure!((1..=5).contains(&value), "invalid queued skill level");
            value as u8
        }
    };
    Ok(QueueEntry {
        type_id: type_id(g, a[0])?,
        target_level: level,
    })
}
pub(super) fn parse(g: &Graph, method: &[u8], args: NodeId) -> Result<Action> {
    let a = tuple(g, args)?;
    match method {
        b"GetSkillQueueAndFreePoints"
        | b"GetEndOfTraining"
        | b"GetSkillHistory"
        | b"GetRespecInfo"
        | b"CharStopTrainingSkill" => {
            ensure!(a.is_empty(), "skill method takes no arguments");
            Ok(match method {
                b"GetSkillQueueAndFreePoints" => Action::Queue,
                b"GetEndOfTraining" => Action::End,
                b"GetSkillHistory" => Action::History,
                b"GetRespecInfo" => Action::RemapInfo,
                _ => Action::Stop,
            })
        }
        b"SaveSkillQueue" => {
            ensure!(a.len() == 1, "invalid SaveSkillQueue arguments");
            let Some(Value::List(v)) = g.nodes.get(a[0]) else {
                bail!("skill queue must be a list")
            };
            if v.len() > MAX_QUEUE {
                return Err(crucysian_storage::Error::SkillRejected(
                    SkillRejection::QueueTooManySkills {
                        max: MAX_QUEUE as u32,
                    },
                )
                .into());
            }
            Ok(Action::Save(
                v.iter().map(|&n| entry(g, n)).collect::<Result<_>>()?,
            ))
        }
        b"AddToEndOfSkillQueue" => {
            ensure!(a.len() == 2, "invalid append skill arguments");
            Ok(Action::Append(entry(g, args)?))
        }
        b"CharStartTrainingSkillByTypeID" => {
            ensure!(a.len() == 1, "invalid start skill arguments");
            Ok(Action::StartType(type_id(g, a[0])?))
        }
        b"CharStartTrainingSkill" => {
            ensure!(a.len() == 2, "invalid start skill item arguments");
            let item = u64::try_from(integer(g, a[0])?)?;
            let location = u64::try_from(integer(g, a[1])?)?;
            ensure!(item > 0 && location > 0, "invalid start skill identity");
            Ok(Action::StartItem { item, location })
        }
        b"ApplyFreeSkillPoints" => {
            ensure!(a.len() == 2, "invalid free skill points arguments");
            let points = u64::try_from(integer(g, a[1])?)?;
            ensure!(
                points > 0 && points <= crucysian_domain::skills::MAX_EXACT_SP,
                "invalid free skill points"
            );
            Ok(Action::ApplyFree {
                type_id: type_id(g, a[0])?,
                points,
            })
        }
        b"InjectSkillIntoBrain" => {
            ensure!(a.len() == 2, "invalid skill book injection arguments");
            let Some(Value::List(items)) = g.nodes.get(a[0]) else {
                bail!("skill book IDs must be a list")
            };
            ensure!(
                !items.is_empty() && items.len() <= 16,
                "skill book batch bound"
            );
            let items = items
                .iter()
                .map(|&id| {
                    let value = u64::try_from(integer(g, id)?)?;
                    ensure!(value > 0, "invalid skill book ID");
                    Ok(value)
                })
                .collect::<Result<Vec<_>>>()?;
            let location = u64::try_from(integer(g, a[1])?)?;
            ensure!(location > 0, "invalid skill book location");
            Ok(Action::InjectBooks { items, location })
        }
        b"CharUseBooster" => {
            ensure!(a.len() == 2, "invalid booster arguments");
            let item = u64::try_from(integer(g, a[0])?)?;
            let location = u64::try_from(integer(g, a[1])?)?;
            ensure!(item > 0 && location > 0, "invalid booster identity");
            Ok(Action::UseBooster { item, location })
        }
        b"CharAddImplant" | b"RemoveImplantFromCharacter" => {
            ensure!(a.len() == 1, "invalid implant arguments");
            let item = u64::try_from(integer(g, a[0])?)?;
            ensure!(item > 0, "invalid implant identity");
            if method == b"CharAddImplant" {
                Ok(Action::AddImplant(item))
            } else {
                Ok(Action::RemoveImplant(item))
            }
        }
        b"GetCharacterAttributeModifiers" => {
            ensure!(a.len() == 1, "invalid attribute modifier arguments");
            let attribute = integer(g, a[0])?;
            ensure!((164..=168).contains(&attribute), "not a training attribute");
            Ok(Action::AttributeModifiers(attribute as u32))
        }
        b"RespecCharacter" => {
            ensure!(a.len() == 5, "invalid remap arguments");
            let mut values = [0.0; 5];
            for (out, &node) in values.iter_mut().zip(a) {
                *out = match g.nodes.get(node) {
                    Some(Value::Float(v)) if v.is_finite() => *v,
                    _ => integer(g, node)? as f64,
                };
            }
            // Range/budget rejections are normal localized gameplay failures.
            let attributes = TrainingAttributes::new(values)
                .map_err(|_| anyhow::anyhow!("invalid remap numeric representation"))?;
            Ok(Action::Remap(attributes))
        }
        _ => bail!("unsupported bound skill method"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{
        Limits, decode, encode_legacy,
        rpc::{ServiceRequest, build_service_request_payload},
    };

    #[test]
    fn native_train_now_queue_accepts_only_integral_levels() -> Result<()> {
        // Native Train Now sends SaveSkillQueue([(3426, 4.0)]).
        let request = |level: Value, skill_type: Value| -> Result<ServiceRequest> {
            let mut graph = Graph {
                root: 0,
                nodes: vec![
                    Value::Bytes(b"SaveSkillQueue".to_vec()),
                    skill_type,
                    level,
                    Value::Tuple(vec![1, 2]),
                    Value::List(vec![3]),
                    Value::Tuple(vec![4]),
                ],
            };
            let payload =
                build_service_request_payload(&graph, 0, 5, None, &[], Limits::default())?;
            graph.nodes.extend(payload.nodes);
            graph.root = payload.root;
            let bytes = encode_legacy(&graph, Limits::default())?;
            let wire = decode(&bytes, Limits::default())?;
            Ok(ServiceRequest::decode(
                &wire,
                wire.root,
                &[],
                Limits::default(),
            )?)
        };
        for level in [Value::Float(4.0), Value::Int(4)] {
            let request = request(level, Value::Int(3426))?;
            let Action::Save(queue) = parse(request.graph(), b"SaveSkillQueue", request.args())?
            else {
                bail!("expected saved queue");
            };
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].type_id, 3426);
            assert_eq!(queue[0].target_level, 4);
        }
        for level in [
            Value::Float(1.5),
            Value::Float(0.0),
            Value::Float(6.0),
            Value::Float(f64::NAN),
            Value::Float(f64::INFINITY),
            Value::Bool(true),
        ] {
            let request = request(level, Value::Int(3426))?;
            assert!(parse(request.graph(), b"SaveSkillQueue", request.args()).is_err());
        }
        let request = request(Value::Float(4.0), Value::Float(3426.0))?;
        assert!(parse(request.graph(), b"SaveSkillQueue", request.args()).is_err());
        Ok(())
    }
}
