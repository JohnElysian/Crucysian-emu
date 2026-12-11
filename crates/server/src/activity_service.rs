//! Client-reported AFK transitions owned by the live selected-character lease.
//! No status outlives logout or substitutes for authoritative online presence.
use crate::{
    character_control::CharacterActivity,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Value, exceptions::PublicError, rpc::ServiceRequest};
use crucysian_storage::Storage;
use std::sync::Arc;

pub const ACTIVITY_METHODS: &[&str] = &["SetActivityStatus"];
const TICKS_PER_SECOND: u64 = crucysian_domain::clock::FILETIME_SECOND;
const TARGET_AFK_SECONDS: u64 = 600;

pub struct ActivityService {
    storage: Storage,
    strings: Arc<[Vec<u8>]>,
}
impl ActivityService {
    pub fn new(storage: Storage, strings: Arc<[Vec<u8>]>) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "activity marshal table mismatch"
        );
        Ok(Self { storage, strings })
    }
    fn parse(&self, request: &ServiceRequest, now: u64) -> Result<CharacterActivity> {
        let graph = request.graph();
        ensure!(
            crate::bulk_service::ascii(graph, request.method(), &self.strings)?
                == b"SetActivityStatus",
            "unsupported activity method"
        );
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),
                "activity keywords unsupported"
            );
        }
        let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
            anyhow::bail!("activity argument tuple required")
        };
        ensure!(args.len() == 2, "activity requires status and idle seconds");
        let number = |i: usize| -> Result<i64> {
            crate::bulk_service::integer(
                graph
                    .nodes
                    .get(args[i])
                    .ok_or_else(|| anyhow::anyhow!("activity argument missing"))?,
            )
        };
        let status = number(0)?;
        let idle = u64::try_from(number(1)?)?;
        ensure!(
            (status == 0 || status == 1) && (status == 0 || idle > TARGET_AFK_SECONDS),
            "invalid activity transition"
        );
        let duration = idle
            .checked_mul(TICKS_PER_SECOND)
            .ok_or_else(|| anyhow::anyhow!("activity duration overflow"))?;
        ensure!(
            now > 0 && duration <= now,
            "activity precedes representable FILETIME"
        );
        Ok(CharacterActivity {
            afk: status == 1,
            reported_idle_seconds: idle,
            observed_filetime: now,
        })
    }
}
impl ServiceHandler for ActivityService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { anyhow::bail!("activity requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            if !session.uses_storage(&self.storage) {
                return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
            }
            let now = crate::clock::filetime_now()?;
            let report = match self.parse(request, now) {
                Ok(report) => report,
                Err(_) => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
            };
            let Some(selected) = session.selected_character()? else {
                return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
            };
            if session
                .character_control()
                .set_activity(&selected, report)
                .is_err()
            {
                return Ok(ServiceReply::public_error(PublicError::Unavailable));
            }
            Ok(ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::None],
            })))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character_service::tests::request;

    #[test]
    fn afk_transition_accepts_target_long_and_rejects_invalid_reports() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = Storage::open(dir.path().join("activity.sqlite"), 2)?;
        let service = ActivityService {
            storage: storage.clone(),
            strings: Arc::from([]),
        };
        let now = 10_000_000_000_u64;
        let enter = request(
            "SetActivityStatus",
            vec![Value::Int(1), Value::Long(vec![0x59, 0x02])],
            false,
        )?;
        assert_eq!(
            service.parse(&enter, now)?,
            CharacterActivity {
                afk: true,
                reported_idle_seconds: 601,
                observed_filetime: now
            }
        );
        let active = request(
            "SetActivityStatus",
            vec![Value::Int(0), Value::Int(601)],
            false,
        )?;
        assert!(!service.parse(&active, now)?.afk);
        for args in [
            vec![Value::Int(1), Value::Int(600)],
            vec![Value::Int(2), Value::Int(601)],
            vec![Value::Int(0), Value::Int(-1)],
            vec![Value::Int(1), Value::Int(i64::MAX)],
        ] {
            assert!(
                service
                    .parse(&request("SetActivityStatus", args, false)?, now)
                    .is_err()
            );
        }
        drop(service);
        storage.shutdown()?;
        Ok(())
    }
}
