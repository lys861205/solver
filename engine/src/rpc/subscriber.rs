use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::Address;
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use alloy::rpc::types::Filter;
use alloy::sol_types::SolEvent;
use futures_util::StreamExt;
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, error, info, warn};

use crate::ops::alert::{AlertClient, AlertLevel};
use crate::ops::metrics::SolverMetrics;
use crate::rpc::abi::{IAerodromeV2Pool, IPancakeV3Pool, IUniswapV2Pair, IUniswapV3Pool};
use crate::rpc::build_http_rpc_client;
use crate::rpc::loader::load_initial_pools;
use crate::rpc::store::{PoolStore, PoolUpdateEvent};
use crate::strategy::graph::ArbGraph;

/// Reorg 触发后台全量 Multicall3 自愈重同步的最小冷却时间（秒）
const REORG_RESYNC_COOLDOWN_SECS: u64 = 5;

/// WebSocket 事件驱动监听循环（内置断线自动重连 + Reorg 自愈重同步 + 图重建 + `newHeads` 实时 baseFee 追踪）
#[allow(clippy::too_many_arguments)]
pub async fn run_ws_sync_loop(
    http_rpc_url: String,
    ws_rpc_url: String,
    token_pairs: Vec<(Address, Address)>,
    base_tokens: Vec<Address>,
    store: Arc<RwLock<PoolStore>>,
    graph: Arc<RwLock<Arc<ArbGraph>>>,
    event_tx: mpsc::Sender<PoolUpdateEvent>,
    latest_base_fee_wei: Arc<AtomicU64>,
    latest_block_number: Arc<AtomicU64>,
    alerts: AlertClient,
    metrics: Arc<SolverMetrics>,
) {
    let mut backoff_secs = 2u64;
    let mut last_reorg_resync: Option<Instant> = None;

    loop {
        let watched_addresses = {
            let guard = store.read().await;
            guard.addresses()
        };

        if watched_addresses.is_empty() {
            warn!("No active pools to subscribe; retrying pool load in {}s", backoff_secs);
            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
            resync_http(&http_rpc_url, &token_pairs, &base_tokens, &store, &graph).await;
            backoff_secs = (backoff_secs * 2).min(30);
            continue;
        }

        info!(
            ws_rpc = %ws_rpc_url,
            pools = watched_addresses.len(),
            "Connecting Base WebSocket RPC..."
        );

        let ws = WsConnect::new(&ws_rpc_url);
        let provider = match ProviderBuilder::new().connect_ws(ws).await {
            Ok(p) => p,
            Err(e) => {
                error!(error = %e, retry_secs = backoff_secs, "WebSocket connect failed");
                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                backoff_secs = (backoff_secs * 2).min(30);
                continue;
            }
        };

        let filter = Filter::new()
            .address(watched_addresses)
            .event_signature(vec![
                IUniswapV2Pair::Sync::SIGNATURE_HASH,
                IAerodromeV2Pool::Sync::SIGNATURE_HASH,
                IUniswapV3Pool::Swap::SIGNATURE_HASH,
                IPancakeV3Pool::Swap::SIGNATURE_HASH,
                IUniswapV3Pool::Mint::SIGNATURE_HASH,
                IUniswapV3Pool::Burn::SIGNATURE_HASH,
            ]);

        let sub = match provider.subscribe_logs(&filter).await {
            Ok(s) => s,
            Err(e) => {
                error!(error = %e, retry_secs = backoff_secs, "Failed to subscribe logs");
                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                backoff_secs = (backoff_secs * 2).min(30);
                continue;
            }
        };

        // 同一 WS 连接并行订阅 newHeads，实时同步每块 baseFeePerGas 与最新块号
        let mut block_stream_opt = match provider.subscribe_blocks().await {
            Ok(bs) => {
                info!("WebSocket subscribed to newHeads for real-time baseFee & block tracking");
                Some(bs.into_stream())
            }
            Err(e) => {
                warn!(error = %e, "Failed to subscribe newHeads; continuing with logs-only subscription");
                None
            }
        };

        info!("WebSocket subscribed to UniV2/AeroV2 Sync & UniV3/AeroCL/PancakeV3/SushiV3 Swap/Mint/Burn events");
        backoff_secs = 2; // 连接成功后重置退避时间

        let mut log_stream = sub.into_stream();
        loop {
            tokio::select! {
                maybe_log = log_stream.next() => {
                    let Some(log) = maybe_log else {
                        break;
                    };
                    if !log.removed {
                        if let Some(bn) = log.block_number {
                            latest_block_number.fetch_max(bn, Ordering::Relaxed);
                        }
                    }
                    let update = {
                        let mut guard = store.write().await;
                        guard.apply_log(&log)
                    };

                    if let Some(ev) = update {
                        if ev.is_reorg {
                            metrics.reorgs_detected.fetch_add(1, Ordering::Relaxed);
                            warn!(
                                pool = %ev.pool_address,
                                block = ?ev.block_number,
                                "[REORG DETECTED] Removed log reversed; scheduling Multicall3 state resync"
                            );
                            let cooled = last_reorg_resync
                                .map(|t| t.elapsed() >= Duration::from_secs(REORG_RESYNC_COOLDOWN_SECS))
                                .unwrap_or(true);
                            if cooled {
                                last_reorg_resync = Some(Instant::now());
                                let http_url = http_rpc_url.clone();
                                let pairs = token_pairs.clone();
                                let bases = base_tokens.clone();
                                let st = Arc::clone(&store);
                                let gr = Arc::clone(&graph);
                                tokio::spawn(async move {
                                    resync_http(&http_url, &pairs, &bases, &st, &gr).await;
                                });
                            }
                            continue;
                        }
                        if event_tx.send(ev).await.is_err() {
                            info!("Event receiver dropped, stopping WebSocket sync loop");
                            return;
                        }
                    }
                }
                maybe_header = async {
                    match block_stream_opt.as_mut() {
                        Some(bs) => bs.next().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match maybe_header {
                        Some(header) => {
                            latest_block_number.fetch_max(header.number, Ordering::Relaxed);
                            metrics.latest_block.fetch_max(header.number, Ordering::Relaxed);
                            if let Some(base_fee) = header.base_fee_per_gas {
                                latest_base_fee_wei.store(base_fee, Ordering::Relaxed);
                                metrics.base_fee_wei.store(base_fee, Ordering::Relaxed);
                                debug!(
                                    block = header.number,
                                    base_fee_wei = base_fee,
                                    "Updated real-time baseFeePerGas from newHeads"
                                );
                            }
                        }
                        None => {
                            warn!("newHeads subscription ended; continuing logs stream until reconnect");
                            block_stream_opt = None;
                        }
                    }
                }
            }
        }

        warn!(
            retry_secs = backoff_secs,
            "WebSocket stream ended; resyncing HTTP state via Multicall3 before reconnect"
        );
        alerts.notify(
            "ws_disconnected",
            AlertLevel::Warn,
            "Base WebSocket Disconnected",
            format!("Stream ended; resyncing via Multicall3 and reconnecting in {}s", backoff_secs),
        );
        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        resync_http(&http_rpc_url, &token_pairs, &base_tokens, &store, &graph).await;
        backoff_secs = (backoff_secs * 2).min(30);
    }
}

async fn resync_http(
    http_rpc_url: &str,
    token_pairs: &[(Address, Address)],
    base_tokens: &[Address],
    store: &Arc<RwLock<PoolStore>>,
    graph: &Arc<RwLock<Arc<ArbGraph>>>,
) {
    let rpc_client = match build_http_rpc_client(http_rpc_url) {
        Ok(c) => c,
        Err(e) => {
            error!(url = %http_rpc_url, error = %e, "Invalid HTTP RPC client during resync");
            return;
        }
    };
    let http_provider = ProviderBuilder::new().connect_client(rpc_client);
    match load_initial_pools(&http_provider, token_pairs).await {
        Ok(fresh_store) => {
            let fresh_graph = ArbGraph::build_multi_base(&fresh_store, base_tokens);
            let pool_count = fresh_store.len();
            let cycle_count = fresh_graph.cycles.len();
            {
                let mut guard = store.write().await;
                *guard = fresh_store;
            }
            {
                let mut g_guard = graph.write().await;
                *g_guard = Arc::new(fresh_graph);
            }
            info!(
                pools = pool_count,
                cycles = cycle_count,
                "HTTP Multicall3 state & ArbGraph resync succeeded"
            );
        }
        Err(e) => {
            warn!(error = %e, "HTTP state resync failed; keeping existing pool cache");
        }
    }
}
