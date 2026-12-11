//! Target account.GiveCash for real, dated personal ISK transfers.
use crate::{
    blocking_work::BlockingWork,
    character_details::CurrencyMinor,
    login::LoginSession,
    outbound::{OutboundHub, SelectedEvent, SelectedIdentity},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::clock::filetime_now;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::{Storage, wallet_ledger::PersonalTransferRequest};
use std::sync::Arc;

pub const WALLET_TRANSFER_METHODS: &[&str] = &["GiveCash"];
pub struct WalletTransferService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    outbound: Arc<OutboundHub>,
    limits: Limits,
    corporate: Option<Arc<crate::rpc::Docked<crate::corporation_domain::CorporationDomain>>>,
}
impl WalletTransferService {
    pub(crate) fn with_corporate(
        mut self,
        corporate: Arc<crate::rpc::Docked<crate::corporation_domain::CorporationDomain>>,
    ) -> Self {
        self.corporate = Some(corporate);
        self
    }
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        outbound: Arc<OutboundHub>,
        limits: Limits,
    ) -> Self {
        Self {
            storage,
            work,
            strings,
            outbound,
            limits,
            corporate: None,
        }
    }
}
impl ServiceHandler for WalletTransferService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("wallet transfer requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "wallet authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("wallet transfer requires selection")?;
            // A gift to a corporation lands in one of its divisions.
            {
                let g = request.graph();
                let args = crate::wire::Args::read(g, request.args(), request.kwargs(), &self.strings)?;
                if crucysian_domain::ids::is_player_corporation(args.opt_int(0).unwrap_or(0)) {
                    let Some(corporate) = &self.corporate else {
                        return Ok(ServiceReply::public_error(crucysian_protocol::exceptions::PublicError::Unavailable));
                    };
                    return corporate.run(session, "GiveCash".to_owned(), args, 0).await;
                }
            }
            let (recipient, amount, reason) = parse(request, &self.strings)?;
            let request = PersonalTransferRequest {
                account_id: selected.account_id,
                character_id: selected.character_id,
                context_revision: selected.context_revision,
                recipient_id: recipient,
                amount_minor: amount,
                occurred_filetime: filetime_now()?,
            };
            let storage = self.storage.clone();
            let hub = Arc::clone(&self.outbound);
            let identity = session.outbound_identity();
            let expected = SelectedIdentity {
                character_id: selected.character_id,
                context_revision: selected.context_revision,
            };
            let limits = self.limits;
            let failure = self
                .work
                .submit(move || -> Result<Option<(i64, i64)>> {
                    let result = storage.personal_isk_transfer(request, reason, move |transfer| {
                        let actor = hub
                            .try_reserve_selected_at(identity, expected, &[])
                            .map_err(|_| {
                                crucysian_storage::Error::Conflict("wallet selected lease ended")
                            })?;
                        let sender = balance_event(transfer.sender, transfer.sender_after, limits)
                            .map_err(|e| {
                                crucysian_storage::Error::Integrity(format!(
                                    "wallet sender event: {e:#}"
                                ))
                            })?;
                        let recipient =
                            balance_event(transfer.recipient, transfer.recipient_after, limits)
                                .map_err(|e| {
                                    crucysian_storage::Error::Integrity(format!(
                                        "wallet recipient event: {e:#}"
                                    ))
                                })?;
                        let ids = [transfer.sender, transfer.recipient];
                        let sender_id = transfer.sender;
                        let publication = hub
                            .try_reserve_characters_selected(
                                &ids,
                                (identity, expected),
                                move |selected| {
                                    Ok(if selected.character_id == sender_id {
                                        Arc::clone(&sender)
                                    } else {
                                        Arc::clone(&recipient)
                                    })
                                },
                            )
                            .map_err(|_| {
                                crucysian_storage::Error::Conflict("wallet publication unavailable")
                            })?;
                        Ok((actor, publication))
                    });
                    match result {
                        Ok((actor, publication)) => {
                            publication.commit();
                            drop(actor);
                            Ok(None)
                        }
                        Err(crucysian_storage::Error::InsufficientIsk {
                            balance_minor,
                            amount_minor,
                        }) => Ok(Some((balance_minor, amount_minor))),
                        Err(error) => Err(error.into()),
                    }
                })?
                .await??;
            if let Some((balance_minor, amount_minor)) = failure {
                ensure!(
                    session
                        .selected_character()?
                        .is_some_and(|current| Arc::ptr_eq(&current, &selected)),
                    "wallet selection revoked"
                );
                return Ok(ServiceReply::user_error(
                    crucysian_protocol::exceptions::UserError::new(
                        crucysian_protocol::exceptions::UserErrorCode::NotEnoughMoney,
                        crucysian_protocol::exceptions::UserErrorArgs::InsufficientIsk {
                            balance_minor,
                            amount_minor,
                        },
                    )?,
                ));
            }
            Ok(ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::None],
            })))
        })
    }
}
fn parse(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<(u64, i64, String)> {
    let g = request.graph();
    ensure!(
        crate::bulk_service::ascii(g, request.method(), strings)? == b"GiveCash",
        "unsupported wallet transfer"
    );
    let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
        bail!("wallet transfer arguments")
    };
    ensure!(args.len() == 3, "wallet transfer positional arguments");
    let id = crate::bulk_service::integer(g.nodes.get(args[0]).context("wallet recipient")?)?;
    ensure!(id > 0, "invalid wallet recipient");
    let minor = match g.nodes.get(args[1]) {
        Some(Value::Int(n)) => n.checked_mul(100).context("wallet amount overflow")?,
        Some(Value::Float(n)) => {
            ensure!(n.is_finite() && *n > 0.0, "invalid wallet amount");
            let scaled = *n * 100.0;
            ensure!(
                scaled <= (1u64 << 53) as f64 - 1.0,
                "wallet amount exceeds display range"
            );
            let rounded = scaled.round();
            ensure!(
                rounded >= 1.0 && rounded / 100.0 == *n,
                "wallet amount is not exact hundredths"
            );
            rounded as i64
        }
        _ => bail!("invalid wallet amount"),
    };
    ensure!(
        minor > 0 && minor <= (1i64 << 53) - 1,
        "invalid wallet amount"
    );
    let reason = match g.nodes.get(args[2]) {
        Some(Value::Unicode(s)) => s.clone(),
        _ => std::str::from_utf8(resolve_bytes(g, args[2], strings)?)?.to_owned(),
    };
    ensure!(
        reason.encode_utf16().count() <= 40 && !reason.contains('\0'),
        "invalid wallet reason"
    );
    if let Some(kwargs) = request.kwargs() {
        let Some(Value::Dict(values)) = g.nodes.get(kwargs) else {
            bail!("wallet transfer keywords")
        };
        ensure!(values.len() <= 1, "wallet transfer keyword count");
        for (key, value) in values {
            ensure!(
                crate::bulk_service::ascii(g, *key, strings)? == b"toAccountKey",
                "unsupported wallet transfer keyword"
            );
            match g.nodes.get(*value) {
                Some(Value::None) => {}
                Some(Value::Int(crucysian_domain::ids::MASTER_ACCOUNT_KEY)) => {}
                _ => bail!("non-ISK or corporation wallet unsupported"),
            }
        }
    }
    Ok((id as u64, minor, reason))
}
pub(crate) fn balance_event(owner: u64, after: i64, limits: Limits) -> Result<Arc<SelectedEvent>> {
    let amount = CurrencyMinor {
        minor_units: after,
        minor_units_per_unit: 100,
    }
    .display_amount()?;
    let graph = Graph {
        root: 3,
        nodes: vec![
            Value::Bytes(b"cash".to_vec()),
            Value::Int(i64::try_from(owner)?),
            Value::Float(amount),
            Value::Tuple(vec![0, 1, 2]),
        ],
    };
    encode_legacy(&graph, limits)?;
    Ok(Arc::new(SelectedEvent {
        name: "OnAccountChange",
        arguments: Arc::new(graph),
    }))
}
