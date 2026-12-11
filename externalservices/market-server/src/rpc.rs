use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Instant;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore};
use tracing::{debug, warn};

use market_common::rpc::{authenticate, read_frame, write_frame_with_threshold};
use crate::state::{MarketRuntime,Scope};

const DEFAULT_COMPRESSION_THRESHOLD_BYTES: usize = 32 * 1024;
const ORDER_BOOK_COMPRESSION_THRESHOLD_BYTES: usize = 256 * 1024;

#[derive(Debug, Deserialize)]
struct RpcRequest {
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
    authentication: String,
}

#[derive(Debug, Serialize)]
struct RpcResponse {
    id: Value,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RegionParams {
    region_id: u32,
}

#[derive(Debug, Deserialize)]
struct SystemParams {
    solar_system_id: u32,
}

#[derive(Debug, Deserialize)]
struct StationParams {
    station_id: u64,
}

#[derive(Debug, Deserialize)]
struct OrdersParams {
    region_id: u32,
    type_id: u32,
}

#[derive(Debug, Deserialize)]
struct HistoryParams {
    type_id: u32,
}

#[derive(Debug, Deserialize)]
struct OwnerOrdersParams {
    owner_id: u64,
    #[serde(default)]
    is_corp: bool,
}

pub async fn serve(runtime: MarketRuntime, listener: TcpListener, secret: Arc<[u8]>) -> Result<()> {
    const CONNECTIONS: usize = 32;
    const CONCURRENT_CALLS: usize = 2;
    let connections = Arc::new(Semaphore::new(CONNECTIONS));
    loop {
        let (stream, peer) = listener.accept().await?;
        let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else { continue };
        // One request/response frame per round trip: without TCP_NODELAY a
        // response body waits on the peer's delayed ACK of its header
        // segment (~200 ms on Windows; OPEN-5, 19 Nov run 08).
        stream.set_nodelay(true)?;
        debug!("market RPC connection accepted from {}", peer);
        let runtime = runtime.clone();
        let secret = secret.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) =
                handle_connection(runtime, stream, CONCURRENT_CALLS, secret).await
            {
                warn!(
                    "market RPC client {} disconnected with error: {}",
                    peer, error
                );
            }
        });
    }
}

async fn handle_connection(
    runtime: MarketRuntime,
    stream: TcpStream,
    connection_concurrency: usize,
    secret: Arc<[u8]>,
) -> Result<()> {
    let peer = stream.peer_addr().ok();
    let (reader, writer) = stream.into_split();
    let mut reader = reader;
    let writer = Arc::new(Mutex::new(writer));
    let request_gate = Arc::new(Semaphore::new(connection_concurrency));
    let mut request_count: u64 = 0;

    loop {
        let Some(payload) = read_frame(&mut reader).await? else {
            break;
        };
        request_count += 1;
        if request_count == 1 {
            if let Some(peer) = peer {
                debug!("market RPC session established for {}", peer);
            }
        }
        let runtime = runtime.clone();
        let secret = secret.clone();
        let writer = writer.clone();
        let request_permit = request_gate
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("market RPC request gate closed"))?;
        tokio::spawn(async move {
            let _request_permit = request_permit;
            let started = Instant::now();
            let mut rpc_error = false;
            let (response, compression_threshold) =
                match serde_json::from_str::<RpcRequest>(&payload) {
                    Ok(request) => {
                        let RpcRequest { id, method, params, authentication } = request;
                        let compression_threshold = response_compression_threshold(&method);
                        match authenticate(&secret, &method, &params, &authentication) {
                            Ok(()) => match dispatch_request(runtime.clone(), &method, params).await {
                                Ok(result) => (
                                    RpcResponse {
                                        id,
                                        ok: true,
                                        result: Some(result),
                                        error: None,
                                    },
                                    compression_threshold,
                                ),
                                Err(error) => (
                                    {
                                        rpc_error = true;
                                        RpcResponse {
                                            id,
                                            ok: false,
                                            result: None,
                                            error: Some(error.to_string()),
                                        }
                                    },
                                    compression_threshold,
                                ),
                            },
                            Err(error) => (
                                {
                                    rpc_error = true;
                                    RpcResponse {
                                        id,
                                        ok: false,
                                        result: None,
                                        error: Some(error.to_string()),
                                    }
                                },
                                compression_threshold,
                            ),
                        }
                    }
                    Err(error) => (
                        {
                            rpc_error = true;
                            RpcResponse {
                                id: Value::Null,
                                ok: false,
                                result: None,
                                error: Some(format!("invalid RPC request: {error}")),
                            }
                        },
                        DEFAULT_COMPRESSION_THRESHOLD_BYTES,
                    ),
                };
            match serde_json::to_vec(&response) {
                Ok(encoded) => {
                    let mut writer = writer.lock().await;
                    if let Err(error) =
                        write_frame_with_threshold(&mut *writer, encoded, compression_threshold)
                            .await
                    {
                        rpc_error = true;
                        warn!("market RPC response write failed: {}", error);
                    }
                }
                Err(error) => {
                    rpc_error = true;
                    warn!("market RPC response encode failed: {}", error);
                }
            }
            debug!(elapsed_ms = started.elapsed().as_secs_f64() * 1000.0, rpc_error, "market RPC completed");
        });
    }

    if let Some(peer) = peer {
        if request_count == 0 {
            debug!("market RPC health probe closed for {}", peer);
        } else {
            debug!(
                "market RPC connection closed for {} after {} request(s)",
                peer, request_count
            );
        }
    }

    Ok(())
}

fn response_compression_threshold(method: &str) -> usize {
    match method {
        "GetOrders" => ORDER_BOOK_COMPRESSION_THRESHOLD_BYTES,
        _ => DEFAULT_COMPRESSION_THRESHOLD_BYTES,
    }
}

async fn dispatch_request(runtime: MarketRuntime, method: &str, params: Value) -> Result<Value> {
    match method {
        "StartupCheck" => Ok(Value::Null),
        "GetManifest" => Ok(serde_json::to_value(&*runtime.manifest)?),
        "GetRegionBest" | "GetSystemAsks" | "GetStationAsks" => {
            let scope = match method {
                "GetRegionBest" => Scope::Region(serde_json::from_value::<RegionParams>(params)?.region_id),
                "GetSystemAsks" => Scope::System(serde_json::from_value::<SystemParams>(params)?.solar_system_id),
                _ => Scope::Station(serde_json::from_value::<StationParams>(params)?.station_id),
            };
            let rows = runtime.get_summary(scope).await?;
            Ok(summary_rows_to_compact_value(&rows))
        }
        "GetOrders" => {
            let params = serde_json::from_value::<OrdersParams>(params)?;
            let book = runtime.get_order_book(params.region_id,params.type_id).await?;
            Ok(order_book_to_compact_value(&book))
        }
        "GetHistory" => {
            let params = serde_json::from_value::<HistoryParams>(params)?;
            Ok(serde_json::to_value(runtime.get_history(params.type_id).await?)?)
        }
        "GetOwnerOrders" => {
            let params = serde_json::from_value::<OwnerOrdersParams>(params)?;
            Ok(serde_json::to_value(runtime.get_owner_orders(params.owner_id,params.is_corp).await?)?)
        }
        other => Err(anyhow!("unsupported market RPC method: {other}")),
    }
}

fn summary_rows_to_compact_value(rows: &[market_common::SummaryRow]) -> Value {
    Value::Array(
        rows.iter()
            .map(|row| {
                json!([
                    row.type_id,
                    row.best_ask_price,
                    row.total_ask_quantity,
                    row.best_ask_station_id,
                    row.best_bid_price,
                    row.total_bid_quantity,
                    row.best_bid_station_id,
                ])
            })
            .collect(),
    )
}

fn order_book_to_compact_value(response: &market_common::OrderBookResponse) -> Value {
    json!({
        "region_id": response.region_id,
        "type_id": response.type_id,
        "sells": order_rows_to_compact_value(&response.sells),
        "buys": order_rows_to_compact_value(&response.buys),
        "cached_at": response.cached_at,
        "book_revision": response.book_revision,
    })
}

fn order_rows_to_compact_value(rows: &[market_common::OrderRow]) -> Value {
    Value::Array(
        rows.iter()
            .map(|row| {
                json!([
                    row.order_id.to_string(),
                    row.price,
                    row.vol_remaining,
                    row.type_id,
                    row.range_value,
                    row.vol_entered,
                    row.min_volume,
                    row.bid,
                    row.issued_at,
                    row.duration_days,
                    row.station_id,
                    row.region_id,
                    row.solar_system_id,
                    row.constellation_id,
                    row.source,
                ])
            })
            .collect(),
    )
}
