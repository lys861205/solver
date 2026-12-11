use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::Address;
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use alloy::pubsub::SubscriptionStream;
use alloy::rpc::types::{Filter, Header, Log};
use alloy::sol_types::SolEvent;
use anyhow::{bail, Result};
use futures_util::StreamExt;
use tokio::sync::{mpsc, watch, RwLock};
use tracing::{debug, error, info, warn};

use crate::dex::Pool;
use crate::ops::alert::{AlertClient, AlertLevel};
use crate::ops::metrics::SolverMetrics;
use crate::rpc::abi::{
    IAerodromeV2Pool, IPancakeV3Pool, IUniswapV2Pair, IUniswapV3Pool, IUniswapV4PoolManager,
};
use crate::rpc::flashblocks::LogDedupCache;
use crate::rpc::loader::{
    discover_pools_with_dynamic, load_pools_snapshot_from_discovered, DiscoveredPool,
    DynamicDiscoveryConfig,
};
use crate::rpc::store::{PoolStore, PoolUpdateEvent};
use crate::rpc::{build_http_rpc_client, redact_rpc_url};
use crate::strategy::graph::ArbGraph;

/// Reorg 触发零盲窗 Multicall3 自愈重同步的最小冷却时间（秒）
const REORG_RESYNC_COOLDOWN_SECS: u64 = 5;

/// WS 先订阅、后拍取块高锚定快照并重放缓冲日志后得到的就绪会话（消除启动与重连盲窗）
pub struct BootstrappedWsSession {
    pub store: PoolStore,
    pub graph: ArbGraph,
    pub snapshot_block: u64,
    pub replayed_logs: usize,
    pub discovered: Vec<DiscoveredPool>,
    /// 持有底层 WS Provider 防止连接被提前回收
    _ws_keepalive: Box<dyn std::any::Any + Send + Sync>,
    log_stream: SubscriptionStream<Log>,
    block_stream_opt: Option<SubscriptionStream<Header>>,
}

/// 按 `(block_number, log_index)` 顺序将快照块之后（`block_number > snapshot_block`）的缓冲日志重放到 `PoolStore`。
/// 返回 `(成功重放并更新本地池状态的事件条数, 重放覆盖到的最高区块号)`。
pub fn replay_buffered_logs(
    store: &mut PoolStore,
    buffered_logs: Vec<Log>,
    snapshot_block: u64,
) -> (usize, u64) {
    let mut eligible: Vec<Log> = buffered_logs
        .into_iter()
        .filter(|log| {
            !log.removed && log.block_number.is_some_and(|bn| bn > snapshot_block)
        })
        .collect();

    eligible.sort_by_key(|log| (log.block_number.unwrap_or(0), log.log_index.unwrap_or(0)));

    let mut applied = 0usize;
    let mut max_block = snapshot_block;
    for log in &eligible {
        if let Some(bn) = log.block_number {
            if bn > max_block {
                max_block = bn;
            }
        }
        if store.apply_log(log).is_some() {
            applied += 1;
        }
    }
    (applied, max_block)
}

fn build_pool_log_filter(watched_addresses: Vec<Address>) -> Filter {
    Filter::new()
        .address(watched_addresses)
        .event_signature(vec![
            IUniswapV2Pair::Sync::SIGNATURE_HASH,
            IAerodromeV2Pool::Sync::SIGNATURE_HASH,
            IUniswapV3Pool::Swap::SIGNATURE_HASH,
            IPancakeV3Pool::Swap::SIGNATURE_HASH,
            IUniswapV3Pool::Mint::SIGNATURE_HASH,
            IUniswapV3Pool::Burn::SIGNATURE_HASH,
            IUniswapV4PoolManager::Swap::SIGNATURE_HASH,
            IUniswapV4PoolManager::ModifyLiquidity::SIGNATURE_HASH,
        ])
}

fn collect_ws_subscribe_addresses(discovered: &[DiscoveredPool]) -> Vec<Address> {
    let mut seen = HashSet::with_capacity(discovered.len());
    let mut out = Vec::with_capacity(discovered.len());
    for p in discovered {
        let addr = p.ws_subscribe_address();
        if seen.insert(addr) {
            out.push(addr);
        }
    }
    out
}

/// 在已连接的 `log_stream` 持续缓冲日志的同时，锚定单一块高执行并发 Multicall3 快照，随后无缝重放 `block > snapshot_block` 日志
async fn snapshot_while_buffering_ws<P: Provider + Clone>(
    http_provider: &P,
    discovered: &[DiscoveredPool],
    base_tokens: &[Address],
    max_cycle_hops: u32,
    log_stream: &mut SubscriptionStream<Log>,
    block_stream_opt: &mut Option<SubscriptionStream<Header>>,
    latest_base_fee_wei: &Arc<AtomicU64>,
    latest_block_number: &Arc<AtomicU64>,
    metrics: &Arc<SolverMetrics>,
) -> Result<(PoolStore, ArbGraph, u64, usize)> {
    let mut buffered_logs: Vec<Log> = Vec::new();
    let snapshot_fut = load_pools_snapshot_from_discovered(http_provider, discovered);
    tokio::pin!(snapshot_fut);

    let (mut fresh_store, snapshot_block) = loop {
        tokio::select! {
            res = &mut snapshot_fut => {
                break res?;
            }
            maybe_log = log_stream.next() => {
                match maybe_log {
                    Some(log) => {
                        if !log.removed {
                            if let Some(bn) = log.block_number {
                                latest_block_number.fetch_max(bn, Ordering::Relaxed);
                            }
                        }
                        buffered_logs.push(log);
                    }
                    None => bail!("WebSocket log stream closed while taking initial snapshot"),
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
                        }
                    }
                    None => {
                        *block_stream_opt = None;
                    }
                }
            }
        }
    };

    let buffered_total = buffered_logs.len();
    let (replayed_logs, max_replayed_block) =
        replay_buffered_logs(&mut fresh_store, buffered_logs, snapshot_block);
    latest_block_number.fetch_max(max_replayed_block, Ordering::Relaxed);
    metrics
        .latest_block
        .fetch_max(max_replayed_block, Ordering::Relaxed);

    let fresh_graph = ArbGraph::build_multi_base_with_hops(&fresh_store, base_tokens, max_cycle_hops);
    info!(
        snapshot_block,
        buffered_total,
        replayed_logs,
        replayed_to_block = max_replayed_block,
        pools = fresh_store.len(),
        cycles = fresh_graph.cycles.len(),
        "Zero-gap WS-first snapshot & buffered log replay completed"
    );

    Ok((fresh_store, fresh_graph, snapshot_block, replayed_logs))
}

/// 零盲窗冷启动/重连引导：
/// 1. Phase 1 并发发现白名单 + 动态活跃池（含 Uniswap V4 无 Hook 池）；
/// 2. 先建立 WS `subscribe_logs` + `subscribe_blocks`；
/// 3. 在持续排空缓冲 WS 日志的同时，锚定单一块高并发 Multicall3 拉取全部状态与 V3/V4 Tick；
/// 4. 将 `block_number > snapshot_block` 的缓冲日志按 `(block, log_index)` 重放至快照，彻底消灭假信号。
#[allow(clippy::too_many_arguments)]
pub async fn bootstrap_ws_and_snapshot(
    http_rpc_url: &str,
    ws_rpc_url: &str,
    token_pairs: &[(Address, Address)],
    base_tokens: &[Address],
    max_cycle_hops: u32,
    dyn_cfg: &DynamicDiscoveryConfig,
    cached_discovered: Option<Vec<DiscoveredPool>>,
    latest_base_fee_wei: &Arc<AtomicU64>,
    latest_block_number: &Arc<AtomicU64>,
    metrics: &Arc<SolverMetrics>,
) -> Result<BootstrappedWsSession> {
    let http_provider = ProviderBuilder::new().connect_client(build_http_rpc_client(http_rpc_url)?);
    let discovered = match cached_discovered {
        Some(list) if !list.is_empty() => list,
        _ => discover_pools_with_dynamic(&http_provider, token_pairs, dyn_cfg).await?,
    };
    if discovered.is_empty() {
        bail!("no pools discovered for configured token pairs");
    }

    let watched_addresses = collect_ws_subscribe_addresses(&discovered);
    let v4_count = discovered.iter().filter(|p| p.is_v4()).count();
    info!(
        ws_rpc = %redact_rpc_url(ws_rpc_url),
        discovered_pools = discovered.len(),
        v4_pools = v4_count,
        ws_addresses = watched_addresses.len(),
        "Connecting Base WebSocket RPC BEFORE snapshot (zero-gap bootstrap)..."
    );

    let ws_provider = ProviderBuilder::new()
        .connect_ws(
            WsConnect::new(ws_rpc_url)
                .with_max_retries(1)
                .with_retry_interval(Duration::from_secs(3)),
        )
        .await?;

    let filter = build_pool_log_filter(watched_addresses);
    let log_sub = ws_provider.subscribe_logs(&filter).await?;
    let mut block_stream_opt = match ws_provider.subscribe_blocks().await {
        Ok(bs) => {
            info!("WebSocket subscribed to newHeads for real-time 200ms baseFee & block-boundary flush");
            Some(bs.into_stream())
        }
        Err(e) => {
            warn!(error = %e, "Failed to subscribe newHeads; continuing with logs-only subscription");
            None
        }
    };
    info!("WebSocket subscribed to UniV2/AeroV2 Sync, UniV3/AeroCL/PancakeV3/SushiV3 Swap/Mint/Burn & UniV4 Swap/ModifyLiquidity events");

    let mut log_stream = log_sub.into_stream();
    let (store, graph, snapshot_block, replayed_logs) = snapshot_while_buffering_ws(
        &http_provider,
        &discovered,
        base_tokens,
        max_cycle_hops,
        &mut log_stream,
        &mut block_stream_opt,
        latest_base_fee_wei,
        latest_block_number,
        metrics,
    )
    .await?;

    Ok(BootstrappedWsSession {
        store,
        graph,
        snapshot_block,
        replayed_logs,
        discovered,
        _ws_keepalive: Box::new(ws_provider),
        log_stream,
        block_stream_opt,
    })
}

/// WebSocket 事件驱动监听循环（内置零盲窗先订阅后快照重放 + 动态长尾发现 + Reorg 原地自愈 + `newHeads` 即时区块冲刷）
#[allow(clippy::too_many_arguments)]
pub async fn run_ws_sync_loop(
    http_rpc_url: String,
    ws_rpc_url: String,
    token_pairs: Vec<(Address, Address)>,
    base_tokens: Vec<Address>,
    max_cycle_hops: u32,
    pool_rediscover_secs: u64,
    dyn_cfg: DynamicDiscoveryConfig,
    store: Arc<RwLock<PoolStore>>,
    graph: Arc<RwLock<Arc<ArbGraph>>>,
    allowed_tokens: Arc<RwLock<HashSet<Address>>>,
    event_tx: mpsc::Sender<PoolUpdateEvent>,
    block_flush_tx: watch::Sender<u64>,
    dedup: LogDedupCache,
    latest_base_fee_wei: Arc<AtomicU64>,
    latest_block_number: Arc<AtomicU64>,
    alerts: AlertClient,
    metrics: Arc<SolverMetrics>,
    mut initial_session: Option<BootstrappedWsSession>,
) {
    let mut backoff_secs = 2u64;
    let mut last_reorg_resync: Option<Instant> = None;
    let mut cached_discovered: Option<Vec<DiscoveredPool>> = None;

    loop {
        let session = match initial_session.take() {
            Some(sess) => sess,
            None => {
                match bootstrap_ws_and_snapshot(
                    &http_rpc_url,
                    &ws_rpc_url,
                    &token_pairs,
                    &base_tokens,
                    max_cycle_hops,
                    &dyn_cfg,
                    cached_discovered.clone(),
                    &latest_base_fee_wei,
                    &latest_block_number,
                    &metrics,
                )
                .await
                {
                    Ok(sess) => {
                        let new_tokens = sess.store.all_tokens();
                        {
                            let mut guard = store.write().await;
                            *guard = sess.store.clone();
                        }
                        {
                            let mut g_guard = graph.write().await;
                            *g_guard = Arc::new(sess.graph.clone());
                        }
                        {
                            let mut tok_guard = allowed_tokens.write().await;
                            tok_guard.extend(new_tokens);
                        }
                        sess
                    }
                    Err(e) => {
                        error!(
                            error = %e,
                            retry_secs = backoff_secs,
                            "WebSocket zero-gap bootstrap failed"
                        );
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                        backoff_secs = (backoff_secs * 2).min(30);
                        continue;
                    }
                }
            }
        };

        backoff_secs = 2; // 连接与同步成功后重置退避时间
        cached_discovered = Some(session.discovered);
        let _ws_keepalive = session._ws_keepalive;
        let mut min_live_block = session.snapshot_block;
        let mut log_stream = session.log_stream;
        let mut block_stream_opt = session.block_stream_opt;

        // 可选：周期性做一次零盲窗全量重订阅，把运行期新部署的池子纳入订阅与闭环图
        let mut rediscover_tick = if pool_rediscover_secs > 0 {
            Some(tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(pool_rediscover_secs),
                Duration::from_secs(pool_rediscover_secs),
            ))
        } else {
            None
        };

        loop {
            tokio::select! {
                _ = async {
                    match rediscover_tick.as_mut() {
                        Some(iv) => { iv.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    info!(
                        secs = pool_rediscover_secs,
                        "Periodic pool re-discovery: forcing zero-gap re-bootstrap to pick up newly deployed pools"
                    );
                    cached_discovered = None;
                    break;
                }
                maybe_log = log_stream.next() => {
                    let Some(log) = maybe_log else {
                        break;
                    };
                    if !log.removed {
                        if let Some(bn) = log.block_number {
                            if bn <= min_live_block {
                                continue;
                            }
                            latest_block_number.fetch_max(bn, Ordering::Relaxed);
                        }
                    }
                    if !dedup.insert_if_new(&log) {
                        continue;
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
                                "[REORG DETECTED] Removed log reversed; executing in-place zero-gap Multicall3 resync"
                            );
                            let cooled = last_reorg_resync
                                .map(|t| t.elapsed() >= Duration::from_secs(REORG_RESYNC_COOLDOWN_SECS))
                                .unwrap_or(true);
                            if cooled {
                                last_reorg_resync = Some(Instant::now());
                                if let (Ok(rpc_client), Some(ref disc)) = (
                                    build_http_rpc_client(&http_rpc_url),
                                    cached_discovered.as_ref(),
                                ) {
                                    let http_provider = ProviderBuilder::new().connect_client(rpc_client);
                                    match snapshot_while_buffering_ws(
                                        &http_provider,
                                        disc,
                                        &base_tokens,
                                        max_cycle_hops,
                                        &mut log_stream,
                                        &mut block_stream_opt,
                                        &latest_base_fee_wei,
                                        &latest_block_number,
                                        &metrics,
                                    )
                                    .await
                                    {
                                        Ok((fresh_store, fresh_graph, snap_blk, _)) => {
                                            {
                                                let mut guard = store.write().await;
                                                *guard = fresh_store;
                                            }
                                            {
                                                let mut g_guard = graph.write().await;
                                                *g_guard = Arc::new(fresh_graph);
                                            }
                                            min_live_block = snap_blk;
                                        }
                                        Err(e) => {
                                            warn!(error = %e, "In-place Reorg resync failed; reconnecting WS");
                                            break;
                                        }
                                    }
                                }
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
                            let _ = block_flush_tx.send(header.number);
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
            "WebSocket stream ended; reconnecting with zero-gap WS-first snapshot"
        );
        alerts.notify(
            "ws_disconnected",
            AlertLevel::Warn,
            "Base WebSocket Disconnected",
            format!("Stream ended; reconnecting with zero-gap snapshot in {}s", backoff_secs),
        );
        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(30);
    }
}

/// 额外冗余 WebSocket 竞速订阅循环（`EXTRA_WS_RPCS`）：
/// 与主 WS / Flashblocks 共享 `LogDedupCache`，多个 200ms 节点并行推流、谁先到就由谁率先触发更新与求解。
#[allow(clippy::too_many_arguments)]
pub async fn run_extra_ws_race_loop(
    ws_rpc_url: String,
    store: Arc<RwLock<PoolStore>>,
    event_tx: mpsc::Sender<PoolUpdateEvent>,
    block_flush_tx: watch::Sender<u64>,
    dedup: LogDedupCache,
    latest_base_fee_wei: Arc<AtomicU64>,
    latest_block_number: Arc<AtomicU64>,
    metrics: Arc<SolverMetrics>,
) {
    let mut backoff_secs = 2u64;
    loop {
        let watched_addresses: Vec<Address> = {
            let guard = store.read().await;
            let mut seen = HashSet::new();
            let mut addrs = Vec::new();
            for p in guard.all_pools() {
                let a = if p.protocol() == crate::dex::DexProtocol::UniswapV4 {
                    crate::config::base_addresses::UNISWAP_V4_POOL_MANAGER
                } else {
                    p.address()
                };
                if seen.insert(a) {
                    addrs.push(a);
                }
            }
            addrs
        };
        if watched_addresses.is_empty() {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }

        match ProviderBuilder::new()
            .connect_ws(
                WsConnect::new(&ws_rpc_url)
                    .with_max_retries(1)
                    .with_retry_interval(Duration::from_secs(3)),
            )
            .await
        {
            Ok(ws_provider) => {
                let filter = build_pool_log_filter(watched_addresses);
                let Ok(log_sub) = ws_provider.subscribe_logs(&filter).await else {
                    warn!(ws_rpc = %redact_rpc_url(&ws_rpc_url), "Extra racing WS subscribe_logs failed");
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                    backoff_secs = (backoff_secs * 2).min(30);
                    continue;
                };
                let mut block_stream_opt = ws_provider
                    .subscribe_blocks()
                    .await
                    .ok()
                    .map(|bs| bs.into_stream());
                let mut log_stream = log_sub.into_stream();
                backoff_secs = 2;
                info!(
                    ws_rpc = %redact_rpc_url(&ws_rpc_url),
                    "Connected extra racing WebSocket RPC for 200ms lowest-latency ingestion"
                );

                loop {
                    tokio::select! {
                        maybe_log = log_stream.next() => {
                            let Some(log) = maybe_log else { break; };
                            if log.removed {
                                continue; // Reorg 自愈统一由主 WS 循环处理，避免多路重复触发重同步
                            }
                            if let Some(bn) = log.block_number {
                                latest_block_number.fetch_max(bn, Ordering::Relaxed);
                            }
                            if !dedup.insert_if_new(&log) {
                                continue;
                            }
                            let update = {
                                let mut guard = store.write().await;
                                guard.apply_log(&log)
                            };
                            if let Some(ev) = update {
                                if !ev.is_reorg && event_tx.send(ev).await.is_err() {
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
                                    let _ = block_flush_tx.send(header.number);
                                    if let Some(bf) = header.base_fee_per_gas {
                                        latest_base_fee_wei.store(bf, Ordering::Relaxed);
                                        metrics.base_fee_wei.store(bf, Ordering::Relaxed);
                                    }
                                }
                                None => block_stream_opt = None,
                            }
                        }
                    }
                }
            }
            Err(e) => {
                warn!(
                    ws_rpc = %redact_rpc_url(&ws_rpc_url),
                    error = %e,
                    retry_secs = backoff_secs,
                    "Extra racing WS connection failed (will retry)"
                );
            }
        }
        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(30);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::{USDC, WETH};
    use crate::dex::{DexPool, UniV2Pool};
    use alloy::primitives::{address, aliases::U112, U256};

    fn make_v2_sync_log(
        pool: Address,
        r0: u64,
        r1: u64,
        block_number: u64,
        log_index: u64,
        removed: bool,
    ) -> Log {
        let ev = IUniswapV2Pair::Sync {
            reserve0: U112::from(r0),
            reserve1: U112::from(r1),
        };
        let prim = alloy::primitives::Log::new_unchecked(
            pool,
            vec![IUniswapV2Pair::Sync::SIGNATURE_HASH],
            ev.encode_data().into(),
        );
        Log {
            inner: prim,
            block_hash: None,
            block_number: Some(block_number),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: Some(log_index),
            removed,
        }
    }

    #[test]
    fn test_replay_buffered_logs_skips_pre_snapshot_and_orders_post_snapshot() {
        let pool = address!("1111111111111111111111111111111111111111");
        let mut store = PoolStore::new();
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            pool,
            WETH,
            USDC,
            U256::from(100u64),
            U256::from(100u64),
        )));

        // 快照在块 100；缓冲日志包含：
        // - 块 100（应跳过，不能重复应用）
        // - 块 102 log_index 5（乱序先到）
        // - 块 101 log_index 2（应先于块 102 重放）
        // - 块 103 removed=true（应跳过）
        let buffered = vec![
            make_v2_sync_log(pool, 999, 999, 100, 1, false),
            make_v2_sync_log(pool, 300, 400, 102, 5, false),
            make_v2_sync_log(pool, 200, 250, 101, 2, false),
            make_v2_sync_log(pool, 888, 888, 103, 0, true),
        ];

        let (applied, max_blk) = replay_buffered_logs(&mut store, buffered, 100);
        assert_eq!(applied, 2);
        assert_eq!(max_blk, 102);

        match store.get(&pool).unwrap() {
            DexPool::UniswapV2(v2) => {
                assert_eq!(v2.reserve0, U256::from(300u64));
                assert_eq!(v2.reserve1, U256::from(400u64));
            }
            _ => panic!("expected V2 pool"),
        }
    }
}
