//! Target userSvc account reads. Missing legacy origin is an explicit failure.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::Storage;
use std::sync::Arc;

pub const USER_METHODS: &[&str] = &["GetCreateDate"];
pub struct UserService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl UserService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "user service marshal table mismatch"
        );
        encode_legacy(
            &Graph {
                root: 0,
                nodes: vec![Value::Int(i64::MAX)],
            },
            limits,
        )?;
        Ok(Self {
            storage,
            work,
            strings,
            limits,
        })
    }
}
impl ServiceHandler for UserService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "user service session authority mismatch"
            );
            validate_request(request, &self.strings)?;
            let storage = self.storage.clone();
            let account = session.account().id;
            let limits = self.limits;
            let graph = self
                .work
                .submit(move || -> Result<Graph> {
                    let profile = storage.account_profile(account)?;
                    ensure!(
                        profile.account_id == account,
                        "account profile ownership changed"
                    );
                    let value = i64::try_from(profile.created_filetime)?;
                    ensure!(value > 0, "account origin has no creation timestamp");
                    let graph = Graph {
                        root: 0,
                        nodes: vec![Value::Int(value)],
                    };
                    encode_legacy(&graph, limits)?;
                    Ok(graph)
                })?
                .await??;
            Ok(Arc::new(graph))
        })
    }
}
fn validate_request(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<()> {
    let graph = request.graph();
    let method = match graph.nodes.get(request.method()) {
        Some(Value::Unicode(text)) => text.as_bytes(),
        _ => resolve_bytes(graph, request.method(), strings)?,
    };
    ensure!(
        method == b"GetCreateDate",
        "unsupported user service method"
    );
    ensure!(
        matches!(graph.nodes.get(request.args()),Some(Value::Tuple(args)) if args.is_empty()),
        "account creation date takes no arguments"
    );
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs),Some(Value::Dict(args)) if args.is_empty()),
            "account creation date takes no keywords"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character_service::tests::{account_service, authenticate, fixture, request};
    use crucysian_protocol::{decode, encode_legacy};
    use rusqlite::Connection;

    #[tokio::test(flavor = "current_thread")]
    async fn authenticated_create_date_is_actual_account_origin_and_unknown_or_foreign_authorities_fail()
    -> Result<()> {
        let fixture = fixture()?;
        let (accounts, host) = account_service(&fixture.storage)?;
        let session = authenticate(&host, "first").await?;
        let handler = UserService {
            storage: fixture.storage.clone(),
            work: BlockingWork::new(2)?,
            strings: Arc::from([]),
            limits: Limits::default(),
        };
        let query = request("GetCreateDate", vec![], false)?;
        let expected = fixture
            .storage
            .account_profile(session.account().id)?
            .created_filetime;
        let graph = handler.call(&session, &query).await?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        assert_eq!(graph.nodes[graph.root], Value::Int(expected as i64));
        assert_ne!(
            expected, 100,
            "account date must not be the character origin"
        );
        for query in [
            request(
                "GetCreateDate",
                vec![Value::Int(fixture.account as i64)],
                false,
            )?,
            request("GetCreateDate", vec![], true)?,
            request("GetRedeemTokens", vec![], false)?,
        ] {
            assert!(handler.call(&session, &query).await.is_err());
        }
        assert!(
            UserService::new(
                fixture.storage.clone(),
                BlockingWork::new(1)?,
                Arc::from([]),
                Limits::default()
            )
            .is_err()
        );
        let other_dir = tempfile::tempdir()?;
        let other = Storage::open(other_dir.path().join("other.sqlite"), 4)?;
        let other_handler = UserService {
            storage: other.clone(),
            work: BlockingWork::new(1)?,
            strings: Arc::from([]),
            limits: Limits::default(),
        };
        assert!(other_handler.call(&session, &query).await.is_err());
        let conn = Connection::open(&fixture.path)?;
        crucysian_storage::character_publication::register_unfenced(&conn)?;
        conn.execute(
            "INSERT INTO accounts VALUES(999,'legacy-origin-unknown','hash')",
            [],
        )?;
        assert!(matches!(
            fixture.storage.account_profile(999),
            Err(crucysian_storage::Error::IncompleteAccountProfile)
        ));
        drop(other_handler);
        other.shutdown()?;
        drop(handler);
        drop(session);
        drop(host);
        accounts.shutdown().await?;
        fixture.storage.shutdown()?;
        Ok(())
    }
}
