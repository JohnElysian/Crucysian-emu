use crate::bulk_service::BulkBaseline;
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const EXPRESSIONS: u64 = 800_003;
/// cfg.invtypes and cfg.invgroups, which name literals resolve against.
const TYPE_SOURCE: u64 = 600_004;
const GROUP_SOURCE: u64 = 600_002;
/// `const.operandDEFGROUP` and `const.operandDEFTYPEID` (dgmOperands).
const OPERAND_DEFGROUP: u32 = 26;
const OPERAND_DEFTYPEID: u32 = 29;
const MAX_ROWS: usize = 1_000_000;
const MAX_VALUE: usize = 4096;
const MAX_TOTAL_VALUE: usize = 32 * 1024 * 1024;
const MAX_GRAPH: usize = 65_536;
const MAX_DEPTH: usize = 128;

#[derive(Clone, Debug)]
pub struct DogmaExpression {
    pub id: u32,
    pub operand_id: u32,
    pub arg1: Option<u32>,
    pub arg2: Option<u32>,
    pub value: Option<String>,
    pub attribute_id: Option<u32>,
    pub group_id: Option<u32>,
    pub type_id: Option<u32>,
}

/// A bounded immutable expression table tied to the same verified publication.
/// Rows may contain unsupported operators; callers must explicitly reject every
/// unsupported reachable operator before using an effect.
pub struct DogmaExpressions {
    baseline: Arc<BulkBaseline>,
    rows: Box<[DogmaExpression]>,
}
fn optional_id(cell: NormalizedCell<'_>) -> Result<Option<u32>> {
    match cell {
        NormalizedCell::Null | NormalizedCell::Integer(0) => Ok(None),
        NormalizedCell::Integer(v) if (1..=i64::from(i32::MAX)).contains(&v) => Ok(Some(v as u32)),
        _ => bail!("invalid dogma expression identity"),
    }
}
fn required_id(cell: NormalizedCell<'_>) -> Result<u32> {
    optional_id(cell)?.context("missing dogma expression identity")
}
fn optional_text(cell: NormalizedCell<'_>, total: &mut usize) -> Result<Option<String>> {
    match cell {
        NormalizedCell::Null => Ok(None),
        NormalizedCell::Text(value) => {
            ensure!(value.len() <= MAX_VALUE, "expression value too large");
            *total = total
                .checked_add(value.len())
                .context("expression value budget")?;
            ensure!(*total <= MAX_TOTAL_VALUE, "expression value budget");
            Ok(Some(std::str::from_utf8(value)?.to_owned()))
        }
        _ => bail!("invalid dogma expression value"),
    }
}
/// The target's `const.group<Name>` values that its compiler falls back to when a
/// group literal's name is no group's exact name (00597:283-284): the space-free
/// names this publication's expressions use (01750:380, 410, 445, 540). A name the
/// client has no constant for ("PowerCore", "Structure") fails there too.
const CLIENT_GROUP_CONSTANTS: &[(&str, u32)] = &[
    ("groupEnergyWeapon", 53),
    ("groupHybridWeapon", 74),
    ("groupMiningLaser", 54),
    ("groupProjectileWeapon", 55),
];
fn client_group_constant(name: &str) -> Option<u32> {
    CLIENT_GROUP_CONSTANTS
        .iter()
        .find(|(constant, _)| constant.strip_prefix("group") == Some(name))
        .map(|(_, id)| *id)
}
/// Each needed name's ID in a verified static source, or None where two rows
/// share the name.
fn resolve_names(
    proof: &crate::bulk_publication::VerifiedBulkPublication,
    source: u64,
    id_name: &str,
    name_name: &str,
    needed: BTreeSet<String>,
) -> Result<BTreeMap<String, Option<u32>>> {
    let mut matches = BTreeMap::<String, Option<u32>>::new();
    if needed.is_empty() {
        return Ok(matches);
    }
    let rows = proof.load_verified_source(source, 128 * 1024 * 1024)?;
    let column = |name: &str, kind: i64| -> Result<usize> {
        let mut found = rows.columns().iter().enumerate().filter(|(_, c)| c.name == name);
        let (index, c) = found.next().context("name lookup column missing")?;
        ensure!(found.next().is_none() && c.db_type == kind, "invalid name lookup descriptor");
        Ok(index)
    };
    let (id_col, name_col) = (column(id_name, 3)?, column(name_name, 130)?);
    for row in rows.normalized_rows()? {
        let row = row?;
        if let NormalizedCell::Text(raw) = row.cells[name_col]
            && let Ok(name) = std::str::from_utf8(raw)
            && needed.contains(name)
        {
            let id = required_id(row.cells[id_col])?;
            matches.entry(name.to_owned()).and_modify(|v| *v = None).or_insert(Some(id));
        }
    }
    Ok(matches)
}
impl DogmaExpressions {
    pub fn matches_baseline(&self, baseline: &Arc<BulkBaseline>) -> bool {
        Arc::ptr_eq(&self.baseline, baseline)
    }
    pub fn prepare(baseline: Arc<BulkBaseline>) -> Result<Self> {
        let proof = baseline.proof()?;
        let receipt = proof
            .source_receipts()
            .find(|r| r.id == EXPRESSIONS)
            .context("verified expression source missing")?;
        ensure!(
            receipt.rows > 0 && receipt.rows <= MAX_ROWS as u64,
            "expression row budget"
        );
        let source = proof.load_verified_source(EXPRESSIONS, 128 * 1024 * 1024)?;
        ensure!(
            source.source().bulk_id == EXPRESSIONS && source.source().rows as u64 == receipt.rows,
            "expression receipt mismatch"
        );
        let names = [
            ("expressionID", 3),
            ("operandID", 3),
            ("arg1", 3),
            ("arg2", 3),
            ("expressionValue", 129),
            ("expressionAttributeID", 2),
            ("expressionGroupID", 2),
            ("expressionTypeID", 3),
        ];
        let columns = names
            .map(|(name, kind)| {
                let mut matches = source
                    .columns()
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.name == name);
                let (i, column) = matches.next().context("expression column missing")?;
                ensure!(
                    matches.next().is_none() && column.db_type == kind,
                    "invalid expression column descriptor"
                );
                Ok(i)
            })
            .into_iter()
            .collect::<Result<Vec<usize>>>()?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(source.source().rows)?;
        let mut total = 0;
        for row in source.normalized_rows()? {
            let row = row?;
            rows.push(DogmaExpression {
                id: required_id(row.cells[columns[0]])?,
                operand_id: required_id(row.cells[columns[1]])?,
                arg1: optional_id(row.cells[columns[2]])?,
                arg2: optional_id(row.cells[columns[3]])?,
                value: optional_text(row.cells[columns[4]], &mut total)?,
                attribute_id: optional_id(row.cells[columns[5]])?,
                group_id: optional_id(row.cells[columns[6]])?,
                type_id: optional_id(row.cells[columns[7]])?,
            });
        }
        // A type or group literal with no numeric ID names its type or group: the
        // target compiler looks the name up in cfg.invtypes or cfg.invgroups
        // (00597:279-293; the group index is 00441:42). Resolve only unambiguous
        // names from the same verified publication; never guess an identity.
        let named = |operand: u32, id: fn(&DogmaExpression) -> Option<u32>| {
            rows.iter()
                .filter(|r| r.operand_id == operand && id(r).is_none())
                .filter_map(|r| r.value.clone())
                .collect::<BTreeSet<_>>()
        };
        let types = resolve_names(&proof, TYPE_SOURCE, "typeID", "typeName", named(OPERAND_DEFTYPEID, |r| r.type_id))?;
        let groups = resolve_names(&proof, GROUP_SOURCE, "groupID", "groupName", named(OPERAND_DEFGROUP, |r| r.group_id))?;
        for row in &mut rows {
            let Some(name) = &row.value else { continue };
            if row.operand_id == OPERAND_DEFTYPEID && row.type_id.is_none() {
                row.type_id = types.get(name).copied().flatten();
            } else if row.operand_id == OPERAND_DEFGROUP && row.group_id.is_none() {
                row.group_id = groups.get(name).copied().flatten().or_else(|| client_group_constant(name));
            }
        }
        rows.sort_unstable_by_key(|r| r.id);
        ensure!(
            rows.windows(2).all(|pair| pair[0].id < pair[1].id),
            "duplicate dogma expression"
        );
        Ok(Self {
            baseline,
            rows: rows.into_boxed_slice(),
        })
    }
    pub fn generation(&self) -> u64 {
        self.baseline.generation()
    }
    pub fn manifest_sha256(&self) -> &str {
        self.baseline.manifest_sha256()
    }
    pub fn get(&self, id: u32) -> Option<&DogmaExpression> {
        self.rows
            .binary_search_by_key(&id, |r| r.id)
            .ok()
            .map(|i| &self.rows[i])
    }
    /// Return a child-before-parent traversal; missing references, cycles,
    /// excessive depth/size, and unknown operands fail rather than disappear.
    pub fn checked_postorder(&self, root: u32, supported: &BTreeSet<u32>) -> Result<Vec<u32>> {
        checked_postorder(root, supported, |id| self.get(id))
    }
}
pub(super) fn checked_postorder<'a>(
    root: u32,
    supported: &BTreeSet<u32>,
    mut lookup: impl FnMut(u32) -> Option<&'a DogmaExpression>,
) -> Result<Vec<u32>> {
    let mut colors = BTreeMap::new();
    let mut work = vec![(root, false, 0usize)];
    let mut ordered = Vec::new();
    while let Some((id, finish, depth)) = work.pop() {
        ensure!(
            depth <= MAX_DEPTH && colors.len() <= MAX_GRAPH,
            "dogma expression graph budget"
        );
        if finish {
            colors.insert(id, 2u8);
            ordered.push(id);
            continue;
        }
        match colors.get(&id) {
            Some(1) => bail!("cyclic dogma expression"),
            Some(2) => continue,
            _ => {}
        }
        let row = lookup(id).context("dogma expression reference unavailable")?;
        ensure!(
            supported.contains(&row.operand_id),
            "unsupported dogma expression operand {}",
            row.operand_id
        );
        colors.insert(id, 1u8);
        work.push((id, true, depth));
        if let Some(child) = row.arg2 {
            work.push((child, false, depth + 1));
        }
        if let Some(child) = row.arg1 {
            work.push((child, false, depth + 1));
        }
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: u32, operand_id: u32, arg1: Option<u32>, arg2: Option<u32>) -> DogmaExpression {
        DogmaExpression {
            id,
            operand_id,
            arg1,
            arg2,
            value: None,
            attribute_id: None,
            group_id: None,
            type_id: None,
        }
    }
    #[test]
    fn validates_shared_graph_cycles_missing_and_unsupported() -> Result<()> {
        let allowed = BTreeSet::from([17, 22]);
        let rows = BTreeMap::from([
            (1, row(1, 17, Some(2), Some(3))),
            (2, row(2, 22, None, None)),
            (3, row(3, 17, Some(2), None)),
        ]);
        assert_eq!(
            checked_postorder(1, &allowed, |id| rows.get(&id))?,
            vec![2, 3, 1]
        );
        let cyclic = BTreeMap::from([
            (1, row(1, 17, Some(2), None)),
            (2, row(2, 17, Some(1), None)),
        ]);
        assert!(checked_postorder(1, &allowed, |id| cyclic.get(&id)).is_err());
        assert!(checked_postorder(4, &allowed, |id| rows.get(&id)).is_err());
        assert!(checked_postorder(1, &BTreeSet::from([22]), |id| rows.get(&id)).is_err());
        Ok(())
    }
}
