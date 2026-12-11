//! The operand table the target client compiles its own effects with
//! (`dogma.GetOperandsForChar`, 00320:10-17; read by ID for every expression node
//! before anything else, 00597:157). The installed client has no 800002 catalog, so
//! this is a reconstruction, not the historical table. It holds every operand the
//! client reaches: the passive (category 0), online (4) and `online` (16) effects
//! of published types, which are the only effects the client starts itself
//! (00260:418-445). Each format is what the client's own code consumes: its
//! modifier methods and `SkillCheck`/`UserError` take `(env, arg1, arg2)` (00309);
//! `GET` reads `dogmaLM.GetAttributeValue(itemKey, attributeID)` (00260:926);
//! `UserError` compares `arg1` with message keys, so a string is a Python string
//! literal (00309:196-215). An operand the compiler builds by shape has the format
//! " ", which it refuses as undefined if ever formatted (00597:296-297): `AIM`,
//! `RIM`, the literals, and `AND`, `OR`, `IF`, `SET` and `UE` (00597:166-171,
//! 226-263; every `AND` here starts with `SKILLCHECK` and every `OR` with `IF`).
//! Server-only operations (ATTACK, LAUNCH, MINE, ...) stay absent.
use crate::{
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use std::sync::Arc;

pub(crate) const OPERANDS: &[(i64, &str, &str)] = &[
    (1, "ADD", "(%(arg1)s + %(arg2)s)"),
    (10, "AND", " "),
    (27, "DEFINT", "%(value)s"),
    (28, "DEFSTRING", "'%(value)s'"),
    (35, "GET", "dogmaLM.GetAttributeValue(%(arg1)s, %(arg2)s)"),
    (38, "GT", "(%(arg1)s > %(arg2)s)"),
    (39, "GTE", "(%(arg1)s >= %(arg2)s)"),
    (41, "IF", " "),
    (52, "OR", " "),
    (65, "SET", " "),
    (67, "SKILLCHECK", "dogma.SkillCheck(env, %(arg1)s, %(arg2)s)"),
    (73, "UE", " "),
    (
        3,
        "AGIM",
        "dogma.AddGangShipModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (
        5,
        "AGRSM",
        "dogma.AddGangRequiredSkillModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (6, "AIM", " "),
    (
        7,
        "ALGM",
        "dogma.AddLocationGroupModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (
        8,
        "ALM",
        "dogma.AddLocationModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (
        9,
        "ALRSM",
        "dogma.AddLocationRequiredSkillModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (
        11,
        "AORSM",
        "dogma.AddOwnerRequiredSkillModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (12, "ATT", "(%(arg1)s, %(arg2)s)"),
    (17, "COMBINE", "%(arg1)s\n%(arg2)s"),
    (21, "DEFASSOCIATION", "const.dgmAss%(value)s"),
    (22, "DEFATTRIBUTE", " "),
    (24, "DEFENVIDX", " "),
    (26, "DEFGROUP", " "),
    (29, "DEFTYPEID", " "),
    (31, "EFF", "(%(arg1)s, %(arg2)s)"),
    (36, "GETTYPE", "dogmaLM.GetItem(%(arg1)s).typeID"),
    (40, "IA", "%(arg1)s"),
    (48, "LG", "(%(arg1)s, %(arg2)s)"),
    (49, "LS", "(%(arg1)s, %(arg2)s)"),
    (
        55,
        "RGIM",
        "dogma.RemoveGangShipModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (
        57,
        "RGRSM",
        "dogma.RemoveGangRequiredSkillModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (64, "RSA", "(%(arg1)s, %(arg2)s)"),
    (58, "RIM", " "),
    (
        59,
        "RLGM",
        "dogma.RemoveLocationGroupModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (
        60,
        "RLM",
        "dogma.RemoveLocationModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (
        62,
        "RORSM",
        "dogma.RemoveOwnerRequiredSkillModifier(env, %(arg1)s, %(arg2)s)",
    ),
    (
        61,
        "RLRSM",
        "dogma.RemoveLocationRequiredSkillModifier(env, %(arg1)s, %(arg2)s)",
    ),
];
pub struct OperandService {
    strings: Arc<[Vec<u8>]>,
    reply: Arc<Graph>,
}
impl OperandService {
    pub fn new(strings: Arc<[Vec<u8>]>, limits: Limits) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "operand marshal table mismatch"
        );
        Ok(Self {
            strings,
            reply: Arc::new(build(limits)?),
        })
    }
}
use crucysian_protocol::push;
fn build(limits: Limits) -> Result<Graph> {
    ensure!(
        OPERANDS.len() <= limits.container_items,
        "operand dictionary budget"
    );
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut entries = Vec::new();
    for (id, key, format) in OPERANDS {
        let map_key = push(&mut g, Value::Int(*id));
        let mut fields = Vec::new();
        for (name, value) in [
            ("operandID", Value::Int(*id)),
            ("operandKey", Value::Bytes(key.as_bytes().to_vec())),
            ("pythonFormat", Value::Bytes(format.as_bytes().to_vec())),
        ] {
            let name = push(&mut g, Value::Bytes(name.as_bytes().to_vec()));
            let value = push(&mut g, value);
            fields.push((name, value));
        }
        let state = push(&mut g, Value::Dict(fields));
        let class = push(&mut g, Value::Bytes(b"util.KeyVal".to_vec()));
        let value = push(&mut g, Value::Instance { class, state });
        entries.push((map_key, value));
    }
    g.root = push(&mut g, Value::Dict(entries));
    encode_legacy(&g, limits)?;
    Ok(g)
}
impl ServiceHandler for OperandService {
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let g = request.graph();
            let method = match g.nodes.get(request.method()) {
                Some(Value::Unicode(s)) => s.as_bytes(),
                _ => resolve_bytes(g, request.method(), &self.strings)?,
            };
            ensure!(
                method == b"GetOperandsForChar",
                "unsupported dogma operand operation"
            );
            ensure!(
                matches!(g.nodes.get(request.args()),Some(Value::Tuple(v)) if v.is_empty()),
                "operand request arity"
            );
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(g.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),
                    "operand keyword arguments unsupported"
                );
            }
            Ok(Arc::clone(&self.reply))
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{decode, resolve_bytes};
    #[test]
    fn audited_dictionary_has_unique_source_named_operands_and_bounded_shape() -> Result<()> {
        let graph = build(Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Dict(rows) = &graph.nodes[graph.root] else {
            anyhow::bail!("operand map")
        };
        assert_eq!(rows.len(), OPERANDS.len());
        let mut seen = std::collections::BTreeSet::new();
        for (key, row) in rows {
            let Value::Int(id) = graph.nodes[*key] else {
                anyhow::bail!("operand key")
            };
            assert!(seen.insert(id));
            let Value::Instance { state, .. } = graph.nodes[*row] else {
                anyhow::bail!("operand row")
            };
            let Value::Dict(fields) = &graph.nodes[state] else {
                anyhow::bail!("operand fields")
            };
            assert!(
                fields.iter().any(
                    |(name, _)| resolve_bytes(&graph, *name, &[]).ok() == Some(b"pythonFormat")
                )
            );
        }
        assert!(seen.contains(&61));
        // The online check's AND is there; server-only ATTACK is not.
        assert!(seen.contains(&10) && !seen.contains(&13));
        Ok(())
    }
    /// Run 8 (4 Dec 2026): every fitted module's `loPower`/`medPower`/`hiPower`
    /// (DEFINT) and the `online` effect (AND, SKILLCHECK, GET, ...) hit operands
    /// missing from this table, and the client's compiler failed with KeyError: 10.
    /// Every operand that the client-run effects of published types reach is here.
    #[test]
    #[ignore = "reads the working universe's static caches read-only"]
    fn every_operand_the_client_compiles_is_in_the_table() -> Result<()> {
        let project = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let database = std::env::var_os("CRUCYSIAN_REAL_DB")
            .map_or_else(|| project.join("runtime/crucysian.sqlite"), std::path::PathBuf::from);
        let read = rusqlite::Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut nodes = std::collections::HashMap::new();
        let mut statement = read.prepare("SELECT expressionID, operandID, arg1, arg2 FROM static_cache_800003")?;
        let rows = statement.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<i64>>(3)?))
        })?;
        for row in rows {
            let (id, operand, arg1, arg2) = row?;
            nodes.insert(id, (operand, arg1, arg2));
        }
        let mut statement = read.prepare(
            "SELECT e.effectID, e.preExpression, e.postExpression FROM static_cache_800005 e
             WHERE (e.effectCategory IN (0, 4) OR e.effectID = 16) AND EXISTS (SELECT 1 FROM static_cache_800007 d
             JOIN static_cache_600004 t ON t.typeID = d.typeID WHERE d.effectID = e.effectID AND t.published = 1)",
        )?;
        let roots = statement.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?))
        })?;
        let table: std::collections::BTreeSet<i64> = OPERANDS.iter().map(|(id, _, _)| *id).collect();
        let mut missing = std::collections::BTreeMap::<i64, i64>::new();
        let mut effects = 0;
        for root in roots {
            let (effect, pre, post) = root?;
            effects += 1;
            let mut stack: Vec<i64> = [pre, post].into_iter().flatten().filter(|id| *id > 0).collect();
            let mut seen = std::collections::BTreeSet::new();
            while let Some(id) = stack.pop() {
                if !seen.insert(id) {
                    continue;
                }
                let &(operand, arg1, arg2) = nodes.get(&id).ok_or_else(|| anyhow::anyhow!("expression {id} missing"))?;
                if !table.contains(&operand) {
                    missing.entry(operand).or_insert(effect);
                }
                stack.extend([arg1, arg2].into_iter().flatten().filter(|id| *id > 0));
            }
        }
        ensure!(effects > 1000, "only {effects} client-run effects found");
        ensure!(missing.is_empty(), "operands missing (operand: first effect): {missing:?}");
        Ok(())
    }
}
