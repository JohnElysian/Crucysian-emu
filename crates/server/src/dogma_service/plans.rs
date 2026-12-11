//! Narrow source-shaped modifier expression compiler. Unsupported semantics
//! fail before any effect or attribute state is published.
use super::{DogmaExpression, DogmaExpressions};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EnvironmentItem {
    SelfItem,
    Character,
    Ship,
    Target,
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModifierTarget {
    Item(EnvironmentItem),
    Location(EnvironmentItem),
    LocationGroup(EnvironmentItem, u32),
    LocationRequiredSkill(EnvironmentItem, u32),
    OwnerRequiredSkill(EnvironmentItem, u32),
    GangShip,
    GangRequiredSkill(u32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ModifierPlan {
    pub association: i8,
    pub target: ModifierTarget,
    pub target_attribute: u32,
    pub source_attribute: u32,
}
fn child(id: Option<u32>) -> Result<u32> {
    id.context("missing dogma expression argument")
}
fn association(row: &DogmaExpression) -> Result<i8> {
    ensure!(row.operand_id == 21, "expected association literal");
    let text = row
        .value
        .as_deref()
        .context("association value unavailable")?;
    let n = match text {
        "PreAssignment" => -1,
        "PreMul" => 0,
        "PreDiv" => 1,
        "ModAdd" => 2,
        "ModSub" => 3,
        "PostMul" => 4,
        "PostDiv" => 5,
        "PostPercent" => 6,
        "PostAssignment" => 7,
        _ => text.parse::<i8>()?,
    };
    ensure!((-1..=7).contains(&n), "unsupported dogma association");
    Ok(n)
}
pub(super) fn attribute(row: &DogmaExpression) -> Result<u32> {
    ensure!(row.operand_id == 22, "expected attribute literal");
    row.attribute_id.context("attribute ID missing")
}
pub(super) fn environment(row: &DogmaExpression) -> Result<EnvironmentItem> {
    ensure!(row.operand_id == 24, "expected environment literal");
    match row.value.as_deref() {
        Some("Self") => Ok(EnvironmentItem::SelfItem),
        Some("Char") => Ok(EnvironmentItem::Character),
        Some("Ship") => Ok(EnvironmentItem::Ship),
        Some("Target") => Ok(EnvironmentItem::Target),
        Some("Other") => Ok(EnvironmentItem::Other),
        _ => bail!("unsupported dogma environment"),
    }
}
/// Compile COMBINE, AIM, ALGM, ALM and ALRSM from target 00597.py and 00309.py.
/// Other effects fail closed.
pub fn compile_modifier_plan(
    expressions: &DogmaExpressions,
    root: u32,
) -> Result<Vec<ModifierPlan>> {
    compile(root, false, None, |id| expressions.get(id))
}
/// Compile the corresponding removal expression and normalize it to the same
/// target/source plan as its add operation.
pub fn compile_removal_plan(
    expressions: &DogmaExpressions,
    root: u32,
) -> Result<Vec<ModifierPlan>> {
    compile(root, true, None, |id| expressions.get(id))
}
/// Compile the audited GETTYPE(Self) form for a known real source type.
pub fn compile_modifier_plan_for_type(
    expressions: &DogmaExpressions,
    root: u32,
    type_id: u32,
) -> Result<Vec<ModifierPlan>> {
    ensure!(type_id > 0, "invalid effect item type");
    compile(root, false, Some(type_id), |id| expressions.get(id))
}
pub fn compile_removal_plan_for_type(
    expressions: &DogmaExpressions,
    root: u32,
    type_id: u32,
) -> Result<Vec<ModifierPlan>> {
    ensure!(type_id > 0, "invalid effect item type");
    compile(root, true, Some(type_id), |id| expressions.get(id))
}

fn compile<'a>(
    root: u32,
    removal: bool,
    source_type: Option<u32>,
    lookup: impl Fn(u32) -> Option<&'a DogmaExpression>,
) -> Result<Vec<ModifierPlan>> {
    let allowed = BTreeSet::from([
        3, 5, 6, 7, 8, 9, 11, 12, 17, 21, 22, 24, 26, 29, 31, 36, 40, 48, 49, 55, 57, 58, 59, 60,
        61, 62, 64,
    ]);
    let ordered = super::expressions::checked_postorder(root, &allowed, &lookup)?;
    ensure!(
        lookup(root).is_some_and(|r| r.operand_id == 17
            || if removal {
                (58..=62).contains(&r.operand_id) || matches!(r.operand_id, 55 | 57)
            } else {
                (6..=9).contains(&r.operand_id) || matches!(r.operand_id, 3 | 5 | 11)
            }),
        "unsupported effect root"
    );
    let mut plans = Vec::new();
    let mut statements = BTreeSet::new();
    for id in ordered {
        let row = lookup(id).context("expression disappeared")?;
        match row.operand_id {
            3 | 5 | 6..=9 | 11 | 55 | 57 | 58..=62 => {
                ensure!(
                    ((58..=62).contains(&row.operand_id) || matches!(row.operand_id, 55 | 57))
                        == removal,
                    "mixed add/remove expression"
                );
                let operation = if removal && row.operand_id == 62 {
                    11
                } else if removal {
                    row.operand_id - 52
                } else {
                    row.operand_id
                };
                let effect = lookup(child(row.arg1)?).context("effect expression missing")?;
                ensure!(effect.operand_id == 31, "expected EFF expression");
                let op = association(lookup(child(effect.arg1)?).context("association missing")?)?;
                let target = lookup(child(effect.arg2)?).context("target expression missing")?;
                if operation == 3 || operation == 5 {
                    let (destination, target_attribute) = if operation == 3 {
                        ensure!(
                            target.operand_id == 40 && target.arg2.is_none(),
                            "expected IA gang ship target"
                        );
                        (
                            ModifierTarget::GangShip,
                            attribute(
                                lookup(child(target.arg1)?)
                                    .context("gang ship attribute missing")?,
                            )?,
                        )
                    } else {
                        ensure!(target.operand_id == 64, "expected RSA gang skill target");
                        let skill =
                            lookup(child(target.arg1)?).context("gang skill type missing")?;
                        ensure!(skill.operand_id == 29, "expected gang skill literal");
                        (
                            ModifierTarget::GangRequiredSkill(
                                skill.type_id.context("gang skill type ID missing")?,
                            ),
                            attribute(
                                lookup(child(target.arg2)?)
                                    .context("gang target attribute missing")?,
                            )?,
                        )
                    };
                    let source_attribute = attribute(
                        lookup(child(row.arg2)?).context("gang source attribute missing")?,
                    )?;
                    plans.push(ModifierPlan {
                        association: op,
                        target: destination,
                        target_attribute,
                        source_attribute,
                    });
                    continue;
                }
                ensure!(target.operand_id == 12, "expected ATT expression");
                let scope = lookup(child(target.arg1)?).context("target scope missing")?;
                let destination = if operation == 7 {
                    ensure!(scope.operand_id == 48, "expected location group target");
                    let env =
                        environment(lookup(child(scope.arg1)?).context("environment missing")?)?;
                    let group = lookup(child(scope.arg2)?).context("group missing")?;
                    ensure!(group.operand_id == 26, "expected group literal");
                    ModifierTarget::LocationGroup(env, group.group_id.with_context(|| format!("group ID missing in expression {} ({:?})", group.id, group.value))?)
                } else if operation == 9 || operation == 11 {
                    ensure!(
                        scope.operand_id == 49,
                        "expected location required-skill target"
                    );
                    let env =
                        environment(lookup(child(scope.arg1)?).context("environment missing")?)?;
                    let skill = lookup(child(scope.arg2)?).context("required skill missing")?;
                    let skill = match skill.operand_id {
                        29 => skill.type_id.context("required skill type ID missing")?,
                        36 => {
                            let env = lookup(child(skill.arg1)?)
                                .context("GETTYPE environment missing")?;
                            ensure!(
                                skill.arg2.is_none()
                                    && environment(env)? == EnvironmentItem::SelfItem,
                                "unsupported GETTYPE environment"
                            );
                            source_type.context("GETTYPE needs actual source type")?
                        }
                        _ => bail!("expected required skill type"),
                    };
                    if operation == 11 {
                        ModifierTarget::OwnerRequiredSkill(env, skill)
                    } else {
                        ModifierTarget::LocationRequiredSkill(env, skill)
                    }
                } else {
                    let env = environment(scope)?;
                    if operation == 6 {
                        ModifierTarget::Item(env)
                    } else {
                        ModifierTarget::Location(env)
                    }
                };
                let target_attribute =
                    attribute(lookup(child(target.arg2)?).context("target attribute missing")?)?;
                let source_attribute =
                    attribute(lookup(child(row.arg2)?).context("source attribute missing")?)?;
                plans.push(ModifierPlan {
                    association: op,
                    target: destination,
                    target_attribute,
                    source_attribute,
                });
            }
            17 => {
                for id in [child(row.arg1)?, child(row.arg2)?] {
                    ensure!(
                        lookup(id).is_some_and(|r| r.operand_id == 17
                            || if removal {
                                (58..=62).contains(&r.operand_id) || matches!(r.operand_id, 55 | 57)
                            } else {
                                (6..=9).contains(&r.operand_id)
                                    || matches!(r.operand_id, 3 | 5 | 11)
                            }),
                        "invalid COMBINE statement"
                    );
                    ensure!(
                        statements.insert(id),
                        "reused effect statement is unsupported"
                    );
                }
            }
            21 | 22 | 24 | 26 | 29 => ensure!(
                row.arg1.is_none() && row.arg2.is_none(),
                "literal has child expressions"
            ),
            36 | 40 => {
                child(row.arg1)?;
                ensure!(row.arg2.is_none(), "invalid GETTYPE expression");
            }
            12 | 31 | 48 | 49 | 64 => {
                child(row.arg1)?;
                child(row.arg2)?;
            }
            _ => bail!("unsupported dogma expression"),
        }
    }
    ensure!(!plans.is_empty(), "effect has no supported modifiers");
    Ok(plans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    fn row(
        id: u32,
        op: u32,
        a: Option<u32>,
        b: Option<u32>,
        value: Option<&str>,
        attr: Option<u32>,
    ) -> DogmaExpression {
        DogmaExpression {
            id,
            operand_id: op,
            arg1: a,
            arg2: b,
            value: value.map(str::to_owned),
            attribute_id: attr,
            group_id: None,
            type_id: None,
        }
    }
    #[test]
    fn compiles_targeted_item_modifier_and_rejects_unknown_operator() -> Result<()> {
        let mut rows = BTreeMap::from([
            (1, row(1, 6, Some(2), Some(6), None, None)),
            (2, row(2, 31, Some(3), Some(4), None, None)),
            (3, row(3, 21, None, None, Some("PostPercent"), None)),
            (4, row(4, 12, Some(5), Some(7), None, None)),
            (5, row(5, 24, None, None, Some("Ship"), None)),
            (6, row(6, 22, None, None, None, Some(8))),
            (7, row(7, 22, None, None, None, Some(9))),
        ]);
        assert_eq!(
            compile(1, false, None, |i| rows.get(&i))?,
            vec![ModifierPlan {
                association: 6,
                target: ModifierTarget::Item(EnvironmentItem::Ship),
                target_attribute: 9,
                source_attribute: 8
            }]
        );
        rows.get_mut(&1).unwrap().operand_id = 9;
        assert!(compile(1, false, None, |i| rows.get(&i)).is_err());
        rows.insert(8, row(8, 49, Some(5), Some(10), None, None));
        let mut skill = row(10, 29, None, None, None, None);
        skill.type_id = Some(42);
        rows.insert(10, skill);
        rows.get_mut(&4).unwrap().arg1 = Some(8);
        assert_eq!(
            compile(1, false, None, |i| rows.get(&i))?[0].target,
            ModifierTarget::LocationRequiredSkill(EnvironmentItem::Ship, 42)
        );
        rows.get_mut(&1).unwrap().operand_id = 11;
        assert_eq!(
            compile(1, false, None, |i| rows.get(&i))?[0].target,
            ModifierTarget::OwnerRequiredSkill(EnvironmentItem::Ship, 42)
        );
        rows.get_mut(&1).unwrap().operand_id = 62;
        assert_eq!(
            compile(1, true, None, |i| rows.get(&i))?[0].target,
            ModifierTarget::OwnerRequiredSkill(EnvironmentItem::Ship, 42)
        );
        rows.get_mut(&1).unwrap().operand_id = 9;
        rows.get_mut(&5).unwrap().value = Some("Self".into());
        rows.insert(10, row(10, 36, Some(5), None, None, None));
        assert!(compile(1, false, None, |i| rows.get(&i)).is_err());
        assert_eq!(
            compile(1, false, Some(123), |i| rows.get(&i))?[0].target,
            ModifierTarget::LocationRequiredSkill(EnvironmentItem::SelfItem, 123)
        );
        rows.get_mut(&5).unwrap().value = Some("Ship".into());
        assert!(compile(1, false, Some(123), |i| rows.get(&i)).is_err());
        rows.get_mut(&1).unwrap().operand_id = 7;
        rows.get_mut(&8).unwrap().operand_id = 48;
        let mut group = row(10, 26, None, None, None, None);
        group.group_id = Some(99);
        rows.insert(10, group);
        assert_eq!(
            compile(1, false, None, |i| rows.get(&i))?[0].target,
            ModifierTarget::LocationGroup(EnvironmentItem::Ship, 99)
        );
        Ok(())
    }
    #[test]
    fn gang_add_and_remove_parse_exact_target_shapes() -> Result<()> {
        let mut rows = BTreeMap::from([
            (1, row(1, 3, Some(2), Some(6), None, None)),
            (2, row(2, 31, Some(3), Some(4), None, None)),
            (3, row(3, 21, None, None, Some("PostPercent"), None)),
            (4, row(4, 40, Some(7), None, None, None)),
            (6, row(6, 22, None, None, None, Some(8))),
            (7, row(7, 22, None, None, None, Some(9))),
        ]);
        let added = compile(1, false, None, |i| rows.get(&i))?;
        assert_eq!(added[0].target, ModifierTarget::GangShip);
        rows.get_mut(&1).unwrap().operand_id = 55;
        assert_eq!(compile(1, true, None, |i| rows.get(&i))?, added);
        rows.get_mut(&1).unwrap().operand_id = 5;
        rows.get_mut(&4).unwrap().operand_id = 64;
        rows.get_mut(&4).unwrap().arg1 = Some(10);
        rows.get_mut(&4).unwrap().arg2 = Some(7);
        let mut skill = row(10, 29, None, None, None, None);
        skill.type_id = Some(42);
        rows.insert(10, skill);
        let added = compile(1, false, None, |i| rows.get(&i))?;
        assert_eq!(added[0].target, ModifierTarget::GangRequiredSkill(42));
        rows.get_mut(&1).unwrap().operand_id = 57;
        assert_eq!(compile(1, true, None, |i| rows.get(&i))?, added);
        rows.get_mut(&4).unwrap().operand_id = 40;
        assert!(compile(1, true, None, |i| rows.get(&i)).is_err());
        Ok(())
    }
}
