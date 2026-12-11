//! Post-authentication initialization with an explicit lazy-bulk policy.
//! The empty prefetch map is project policy, not a historical CCP claim.
use crate::{
    bulk_service::{BulkBaseline, BulkService},
    bulk_transfer::BulkTransfers,
    login::LoginSession,
    object_cache_service::ObjectCacheService,
    service_registry::{HandlerFuture, PreparedServiceInfo, ServiceHandler, ServiceRegistry},
};
use anyhow::{Result, anyhow, ensure};
use crucysian_domain::roles::{ROLE_LOGIN, ROLE_PLAYER};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use std::sync::{Arc, OnceLock};

/// Explicit local policy: fetch verified published bulk data lazily.
pub enum InitialPrefetchPolicy {
    LazyBulk,
}

/// Exact installed services and publication that support this initialization.
pub struct InitializationDependencies<'a> {
    pub registry: &'a ServiceRegistry,
    pub service_info: &'a PreparedServiceInfo,
    pub cache: &'a Arc<ObjectCacheService>,
    pub bulk: &'a Arc<BulkService>,
    pub baseline: Arc<BulkBaseline>,
    pub transfers: Arc<BulkTransfers>,
}

struct Snapshot {
    reply: Arc<Graph>,
    // Retain the publication lease throughout the service lifetime.
    _baseline: Arc<BulkBaseline>,
    _transfers: Arc<BulkTransfers>,
}

/// Register before preparing the registry; install once before listening.
pub struct InitializationService {
    strings: Arc<[Vec<u8>]>,
    snapshot: OnceLock<Snapshot>,
}

impl InitializationService {
    pub fn new(strings: Arc<[Vec<u8>]>) -> Result<Self> {
        ensure!(
            strings.len() == 195,
            "expected verified client marshal string table"
        );
        Ok(Self {
            strings,
            snapshot: OnceLock::new(),
        })
    }

    /// Blocking preparation; run outside the async network executor.
    /// Install object-cache service info before exposing the registry.
    pub fn install(
        self: &Arc<Self>,
        dependencies: InitializationDependencies<'_>,
        policy: InitialPrefetchPolicy,
        limits: Limits,
    ) -> Result<()> {
        let InitializationDependencies {
            registry,
            service_info: info,
            cache,
            bulk,
            baseline,
            transfers,
        } = dependencies;
        ensure!(
            registry.identity() == info.identity(),
            "service registry identity mismatch"
        );
        ensure!(
            cache.matches_service_info(info),
            "matching service-info cache is not installed"
        );
        ensure!(
            Arc::ptr_eq(&baseline, transfers.baseline()),
            "bulk transfer baseline mismatch"
        );
        ensure!(
            Arc::ptr_eq(&baseline, bulk.baseline()),
            "bulk service baseline mismatch"
        );
        ensure!(
            bulk.transfers()
                .is_some_and(|actual| Arc::ptr_eq(actual, &transfers)),
            "bulk service transfers mismatch"
        );
        let cache_handler: Arc<dyn ServiceHandler> = cache.clone();
        let bulk_handler: Arc<dyn ServiceHandler> = bulk.clone();
        let initialization_handler: Arc<dyn ServiceHandler> = self.clone();
        for role in [ROLE_LOGIN, ROLE_PLAYER] {
            for method in ["GetInitVals", "GetTime"] {
                check_handler(registry, "machoNet", method, role, &initialization_handler)?;
            }
            check_handler(
                registry,
                "objectCaching",
                "GetCachableObject",
                role,
                &cache_handler,
            )?;
            for method in [
                "GetVersion",
                "GetAllBulkIDs",
                "UpdateBulk",
                "GetFullFiles",
                "GetFullFilesChunk",
            ] {
                check_handler(registry, "bulkMgr", method, role, &bulk_handler)?;
            }
        }
        let reply = prepare_reply(info, policy, limits)?;
        self.snapshot
            .set(Snapshot {
                reply: Arc::new(reply),
                _baseline: baseline,
                _transfers: transfers,
            })
            .map_err(|_| anyhow!("initialization snapshot already installed"))
    }

    fn handle(&self, request: &ServiceRequest) -> Result<Arc<Graph>> {
        let graph = request.graph();
        let method = match graph.nodes.get(request.method()) {
            Some(Value::Unicode(text)) => text.as_bytes(),
            _ => resolve_bytes(graph, request.method(), &self.strings)?,
        };
        ensure!(
            matches!(method, b"GetInitVals" | b"GetTime"),
            "unsupported initialization method"
        );
        ensure!(
            matches!(graph.nodes.get(request.args()), Some(Value::Tuple(args)) if args.is_empty()),
            "initialization calls take no arguments"
        );
        if let Some(id) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(id), Some(Value::Dict(entries)) if entries.is_empty()),
                "initialization calls take no keyword arguments"
            );
        }
        if method == b"GetTime" {
            // Target machoNet.GetTime returns GetWallclockTimeNow for each
            // sample; the client uses it for initial and periodic clock sync.
            return Ok(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Int(i64::try_from(crate::clock::filetime_now()?)?)],
            }));
        }
        Ok(Arc::clone(
            &self
                .snapshot
                .get()
                .ok_or_else(|| anyhow!("initialization not installed"))?
                .reply,
        ))
    }
}

fn check_handler(
    registry: &ServiceRegistry,
    service: &str,
    method: &str,
    role: crucysian_domain::roles::RoleMask,
    expected: &Arc<dyn ServiceHandler>,
) -> Result<()> {
    let actual = registry
        .lookup(service, method, role)
        .map_err(|_| anyhow!("required {service}.{method} is unavailable for a login role"))?;
    ensure!(
        Arc::ptr_eq(actual, expected),
        "registered {service}.{method} has a different handler"
    );
    Ok(())
}

fn prepare_reply(
    info: &PreparedServiceInfo,
    policy: InitialPrefetchPolicy,
    limits: Limits,
) -> Result<Graph> {
    let mut graph = info.reference(limits)?;
    let reference = graph.root;
    let prefetch = graph.nodes.len();
    match policy {
        InitialPrefetchPolicy::LazyBulk => graph.nodes.push(Value::Dict(Vec::new())),
    }
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::Tuple(vec![reference, prefetch]));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

impl ServiceHandler for InitializationService {
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move { self.handle(request) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cache_objects::CacheReference,
        service_registry::{MethodRegistration, RegistryLimits, ServiceRegistration},
    };
    use crucysian_protocol::{decode, rpc::build_service_request_payload};

    struct Stub;
    impl ServiceHandler for Stub {
        fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
            Box::pin(async { Err(anyhow!("fixture handler")) })
        }
    }

    fn registry() -> Result<ServiceRegistry> {
        ServiceRegistry::new(
            1,
            vec![ServiceRegistration {
                name: "machoNet".into(),
                route: None,
                methods: vec![MethodRegistration {
                    name: "GetInitVals".into(),
                    roles: ROLE_LOGIN | ROLE_PLAYER,
                    implementation_revision: [1; 32],
                    handler: Arc::new(Stub),
                }],
            }],
            RegistryLimits {
                services: 8,
                methods_per_service: 8,
                total_methods: 16,
                identifier_bytes: 64,
                route_bytes: 64,
            },
        )
    }

    fn request(method: &[u8], argument: bool, keywords: bool) -> Result<ServiceRequest> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![Value::Bytes(method.to_vec()), Value::Int(1)],
        };
        let args = graph.nodes.len();
        graph
            .nodes
            .push(Value::Tuple(if argument { vec![1] } else { vec![] }));
        let kwargs = graph.nodes.len();
        graph
            .nodes
            .push(Value::Dict(if keywords { vec![(0, 1)] } else { vec![] }));
        let payload =
            build_service_request_payload(&graph, 0, args, Some(kwargs), &[], Limits::default())?;
        graph.nodes.extend(payload.nodes);
        Ok(ServiceRequest::decode(
            &graph,
            payload.root,
            &[],
            Limits::default(),
        )?)
    }

    #[test]
    fn real_service_reference_and_explicit_empty_prefetch_roundtrip() -> Result<()> {
        let info = registry()?.prepare_service_info(17, 12345, Limits::default())?;
        let graph = prepare_reply(&info, InitialPrefetchPolicy::LazyBulk, Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Tuple(parts) = &graph.nodes[graph.root] else {
            panic!("expected pair")
        };
        assert_eq!(parts.len(), 2);
        assert!(matches!(&graph.nodes[parts[1]], Value::Dict(v) if v.is_empty()));
        let reference = CacheReference::view(&graph, parts[0], &[])?;
        assert_eq!(
            resolve_bytes(&graph, reference.object_id, &[])?,
            b"machoNet.serviceInfo"
        );
        assert!(matches!(graph.nodes[reference.node_id], Value::Int(17)));
        Ok(())
    }

    #[test]
    fn requests_reject_arguments_keywords_and_uninstalled_state() -> Result<()> {
        let service = InitializationService::new(vec![Vec::new(); 195].into())?;
        assert!(
            service
                .handle(&request(b"GetInitVals", false, false)?)
                .unwrap_err()
                .to_string()
                .contains("not installed")
        );
        assert!(
            service
                .handle(&request(b"GetInitVals", true, false)?)
                .unwrap_err()
                .to_string()
                .contains("no arguments")
        );
        assert!(
            service
                .handle(&request(b"GetInitVals", false, true)?)
                .unwrap_err()
                .to_string()
                .contains("no keyword arguments")
        );
        assert!(
            service
                .handle(&request(b"Other", false, false)?)
                .unwrap_err()
                .to_string()
                .contains("unsupported")
        );
        Ok(())
    }

    #[test]
    fn clock_call_returns_current_filetime_and_is_registered_for_both_login_roles() -> Result<()> {
        let service = Arc::new(InitializationService::new(vec![Vec::new(); 195].into())?);
        let handler: Arc<dyn ServiceHandler> = service.clone();
        let registry = ServiceRegistry::new(
            1,
            vec![ServiceRegistration {
                name: "machoNet".into(),
                route: None,
                methods: ["GetInitVals", "GetTime"]
                    .iter()
                    .map(|&method| MethodRegistration {
                        name: method.into(),
                        roles: ROLE_LOGIN | ROLE_PLAYER,
                        implementation_revision: [1; 32],
                        handler: handler.clone(),
                    })
                    .collect(),
            }],
            RegistryLimits {
                services: 1,
                methods_per_service: 2,
                total_methods: 2,
                identifier_bytes: 64,
                route_bytes: 64,
            },
        )?;
        for role in [ROLE_LOGIN, ROLE_PLAYER] {
            check_handler(&registry, "machoNet", "GetTime", role, &handler)?;
        }
        let request = request(b"GetTime", false, false)?;
        let before = crate::clock::filetime_now()?;
        let first = service.handle(&request)?;
        let second = service.handle(&request)?;
        let after = crate::clock::filetime_now()?;
        assert!(
            !Arc::ptr_eq(&first, &second),
            "clock samples must not reuse a cached response"
        );
        for sample in [first, second] {
            let wire = decode(
                &encode_legacy(&sample, Limits::default())?,
                Limits::default(),
            )?;
            let Value::Int(value) = wire.nodes[wire.root] else {
                panic!("FILETIME integer")
            };
            assert!((before.min(after)..=before.max(after)).contains(&u64::try_from(value)?));
        }
        assert!(
            service
                .handle(&self::request(b"GetTime", true, false)?)
                .is_err()
        );
        assert!(
            service
                .handle(&self::request(b"GetTime", false, true)?)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn registration_must_be_the_expected_handler_and_allow_both_roles() -> Result<()> {
        let expected: Arc<dyn ServiceHandler> = Arc::new(Stub);
        let other: Arc<dyn ServiceHandler> = Arc::new(Stub);
        let make_registry = |roles| {
            ServiceRegistry::new(
                2,
                vec![ServiceRegistration {
                    name: "objectCaching".into(),
                    route: None,
                    methods: vec![MethodRegistration {
                        name: "GetCachableObject".into(),
                        roles,
                        implementation_revision: [2; 32],
                        handler: expected.clone(),
                    }],
                }],
                RegistryLimits {
                    services: 8,
                    methods_per_service: 8,
                    total_methods: 16,
                    identifier_bytes: 64,
                    route_bytes: 64,
                },
            )
        };
        let both = make_registry(ROLE_LOGIN | ROLE_PLAYER)?;
        check_handler(
            &both,
            "objectCaching",
            "GetCachableObject",
            ROLE_LOGIN,
            &expected,
        )?;
        check_handler(
            &both,
            "objectCaching",
            "GetCachableObject",
            ROLE_PLAYER,
            &expected,
        )?;
        assert!(
            check_handler(
                &both,
                "objectCaching",
                "GetCachableObject",
                ROLE_LOGIN,
                &other
            )
            .is_err()
        );
        let login_only = make_registry(ROLE_LOGIN)?;
        assert!(
            check_handler(
                &login_only,
                "objectCaching",
                "GetCachableObject",
                ROLE_PLAYER,
                &expected
            )
            .is_err()
        );
        Ok(())
    }
}
