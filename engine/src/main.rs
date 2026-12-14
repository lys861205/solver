pub mod config;
pub mod dex;
pub mod exec;
pub mod intent;
pub mod liquidation;
pub mod math;
pub mod ops;
pub mod rpc;
pub mod sim;
pub mod strategy;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::{Address, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use anyhow::Result;
use tokio::sync::{mpsc, watch, Mutex, RwLock, Semaphore};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::{base_addresses, AppConfig};
use crate::dex::{DexPool, DexProtocol, Pool};
use crate::exec::executor::{
    ArbExecutorClient, ExecutionOutcome, SignerLane, DEFAULT_BASE_L1_DATA_FEE_WEI,
};
use crate::exec::risk::{current_utc_day, RiskConfig, RiskGuard, RiskRejection};
use crate::exec::tracker::{spawn_tx_tracker, TrackedTx};
use crate::intent::solver::{
    estimate_value_in_weth, solve_intent_with_min_profit, IntentFillPlan,
};
use crate::intent::uniswapx::{
    current_unix_secs, run_intent_poll_loop, IntentOrderCache, IntentPollBatch, UniswapXClient,
};
use crate::ops::alert::{AlertClient, AlertLevel};
use crate::ops::journal::{load_today_daily_pnl, TradeJournal};
use crate::ops::metrics::{spawn_metrics_server, SolverMetrics};
use crate::ops::tg_bot::{spawn_tg_command_bot, LiqStatusSnapshot, TgBotContext};
use crate::rpc::{build_http_rpc_client, redact_rpc_url};
use crate::rpc::flashblocks::{
    run_flashblocks_ws_loop, FlashblockReceiptNotifier, LogDedupCache,
};
use crate::rpc::loader::{
    default_base_token_pairs, discover_pools_with_dynamic, fetch_base_l1_data_fee_wei,
    load_pools_snapshot_from_discovered, refresh_aerodrome_cl_fees, refresh_v3_pool_ticks,
    resync_single_pool, DynamicDiscoveryConfig,
};
use crate::rpc::store::{PoolStore, PoolUpdateEvent};
use crate::rpc::subscriber::{
    bootstrap_ws_and_snapshot, run_extra_ws_race_loop, run_ws_sync_loop,
};
use crate::rpc::verifier::{
    format_hop_diffs, verify_hops_onchain, verify_opportunity_onchain_at_block,
};
use crate::sim::{fetch_accounts_from_rpc, fetch_block_prestate_diff, HotMemDb};
use crate::strategy::graph::ArbGraph;
use crate::strategy::optimizer::{
    format_eth, format_token_amount, optimize_cycle, select_non_overlapping_top_k, ArbOpportunity,
    SpotRateTable,
};
use crate::strategy::shadow::{IntentShadowTracker, ShadowTracker};

/// V3 池子后台热补拉 Tick 最小冷却间隔（秒）
const V3_TICK_REFRESH_COOLDOWN_SECS: u64 = 30;
/// Aerodrome Slipstream 动态费率事件驱动即时刷新冷却间隔（秒，约 1 个 Base 区块）
const AERO_FEE_EVENT_COOLDOWN_SECS: u64 = 2;
/// 同块 Quoter 偏差触发单池定点状态自愈的最小冷却间隔（秒）
const POOL_RESYNC_COOLDOWN_SECS: u64 = 15;

/// 后台异步套利核验结果
enum ArbVerifyOutcome {
    Verified {
        verified_block: u64,
        onchain_out: U256,
        onchain_gross: U256,
        onchain_net: U256,
        ticks_crossed: u32,
        hop_diffs: String,
    },
    Rejected {
        verified_block: u64,
        onchain_out: U256,
        onchain_gross: U256,
        onchain_net: U256,
        ticks_crossed: u32,
        hop_diffs: String,
        /// 同块 Quoter 显著偏差（`|diff_bps| >= 10`）的池子列表 `(pool_address, diff_bps)`，供主循环触发单池定点自愈
        drifted_pools: Vec<(Address, i64)>,
    },
    Error(String),
}

/// 后台异步套利核验 Worker 回传消息（主循环用于释放防抖锁与更新统计）
struct ArbWorkerMessage {
    base_token: Address,
    route_key: Vec<Address>,
    /// 若实盘已发单并移交 `TxTracker` 等待上链终态，则此处为 `false`（由 Tracker 终态后再释放池子在途锁）
    release_pools_now: bool,
    route_desc: String,
    event_block: Option<u64>,
    events_merged: u64,
    amount_in: U256,
    offline_out: U256,
    offline_net: U256,
    queue_ms: u64,
    opt_ms: u64,
    quoter_ms: u64,
    total_ms: u64,
    outcome: ArbVerifyOutcome,
}

/// 后台异步单池定点自愈：当同块 Quoter 核验发现某池偏差 `>= 10bps` 时，立即拉取该池链上最新状态并打印精准字段对比
fn spawn_pool_state_resync<P>(
    provider: P,
    semaphore: Arc<Semaphore>,
    store: Arc<RwLock<PoolStore>>,
    pool_address: Address,
    trigger_diff_bps: i64,
) -> bool
where
    P: Provider + Clone + Send + Sync + 'static,
{
    let Ok(permit) = semaphore.try_acquire_owned() else {
        return false;
    };

    tokio::spawn(async move {
        let _permit = permit;
        let current_opt = {
            let guard = store.read().await;
            guard.get(&pool_address).cloned()
        };
        let Some(before_pool) = current_opt else {
            return;
        };

        match resync_single_pool(&provider, &before_pool).await {
            Ok((fresh_pool, synced_block)) => {
                let state_diff = match (&before_pool, &fresh_pool) {
                    (DexPool::UniswapV3(old), DexPool::UniswapV3(new)) => format!(
                        "tick:{}->{}, sqrtP:{}->{}, liq:{}->{}, fee:{}->{}",
                        old.tick,
                        new.tick,
                        old.sqrt_price_x96,
                        new.sqrt_price_x96,
                        old.liquidity,
                        new.liquidity,
                        old.fee_pips,
                        new.fee_pips
                    ),
                    (DexPool::UniswapV2(old), DexPool::UniswapV2(new)) => format!(
                        "r0:{}->{}, r1:{}->{}, fee_bps:{}->{}",
                        old.reserve0,
                        new.reserve0,
                        old.reserve1,
                        new.reserve1,
                        old.fee_bps,
                        new.fee_bps
                    ),
                    _ => "protocol-mismatch".to_string(),
                };
                let protocol = fresh_pool.protocol();
                {
                    let mut guard = store.write().await;
                    guard.update_pool_from_resync(fresh_pool, synced_block);
                }
                info!(
                    ?protocol,
                    pool = %pool_address,
                    trigger_diff_bps,
                    synced_block,
                    diff = %state_diff,
                    "[POOL SELF-HEAL] Resynced drifted pool state from chain"
                );
            }
            Err(e) => {
                warn!(
                    pool = %pool_address,
                    trigger_diff_bps,
                    error = %e,
                    "[POOL SELF-HEAL] Failed to resync drifted pool state"
                );
            }
        }
    });

    true
}

/// 后台异步热补拉指定 V3 / Aerodrome Slipstream / Uniswap V4 池的周边 Tick 与安全边界（0 阻塞主事件循环）
#[allow(clippy::too_many_arguments)]
fn spawn_v3_tick_refresh<P>(
    provider: P,
    semaphore: Arc<Semaphore>,
    store: Arc<RwLock<PoolStore>>,
    protocol: DexProtocol,
    pool_address: Address,
    v4_pool_id: Option<B256>,
    tick_spacing: i32,
    current_tick: i32,
) -> bool
where
    P: Provider + Clone + Send + Sync + 'static,
{
    let Ok(permit) = semaphore.try_acquire_owned() else {
        return false;
    };

    tokio::spawn(async move {
        let _permit = permit;
        match refresh_v3_pool_ticks(
            &provider,
            protocol,
            pool_address,
            v4_pool_id,
            tick_spacing,
            current_tick,
        )
        .await
        {
            Ok((fresh_ticks, bounds)) => {
                let tick_count = fresh_ticks.len();
                let mut guard = store.write().await;
                if let Some(DexPool::UniswapV3(v3)) = guard.get_mut(&pool_address) {
                    v3.apply_refreshed_ticks_at(fresh_ticks, bounds, current_tick);
                    info!(
                        ?protocol,
                        pool = %pool_address,
                        current_tick = v3.tick,
                        ticks_loaded = tick_count,
                        min_bound = bounds.0,
                        max_bound = bounds.1,
                        "[V3 TICK REFRESH] Hot-reloaded tick window"
                    );
                }
            }
            Err(e) => {
                warn!(
                    ?protocol,
                    pool = %pool_address,
                    error = %e,
                    "[V3 TICK REFRESH] Failed to hot-reload ticks"
                );
            }
        }
    });
    true
}

/// 后台事件驱动即时刷新活跃 Aerodrome Slipstream 池动态费率（仅就地更新 `PoolStore`，零整图深拷贝、零阻塞主循环）
fn spawn_aero_fee_refresh<P>(
    provider: P,
    semaphore: Arc<Semaphore>,
    store: Arc<RwLock<PoolStore>>,
    pools: Vec<Address>,
) -> bool
where
    P: Provider + Clone + Send + Sync + 'static,
{
    if pools.is_empty() {
        return false;
    }
    let Ok(permit) = semaphore.try_acquire_owned() else {
        return false;
    };

    tokio::spawn(async move {
        let _permit = permit;
        let updates = refresh_aerodrome_cl_fees(&provider, &pools).await;
        if updates.is_empty() {
            return;
        }
        let mut changed_count = 0usize;
        {
            let mut guard = store.write().await;
            for (addr, new_fee) in updates {
                if let Some(DexPool::UniswapV3(v3)) = guard.get_mut(&addr) {
                    if v3.fee_pips != new_fee {
                        v3.fee_pips = new_fee;
                        changed_count += 1;
                    }
                }
            }
        }
        if changed_count > 0 {
            info!(
                changed = changed_count,
                queried = pools.len(),
                "[AERO FEE FAST-REFRESH] Updated Slipstream dynamic fees on swap activity"
            );
        }
    });
    true
}

/// 后台异步执行链上 QuoterV2 复核 + 可选合约模拟/发单（主循环零网络 I/O 阻塞）
#[allow(clippy::too_many_arguments)]
fn spawn_arb_verify_and_exec<P>(
    provider: P,
    verify_sem: Arc<Semaphore>,
    next_block_sem: Arc<Semaphore>,
    next_block_tx: mpsc::Sender<NextBlockCheckResult>,
    worker_tx: mpsc::Sender<ArbWorkerMessage>,
    tx_tracker_tx: Option<mpsc::Sender<TrackedTx>>,
    store: Arc<RwLock<PoolStore>>,
    eval_snapshot: Arc<PoolStore>,
    executor_client: Option<Arc<ArbExecutorClient>>,
    risk_guard: Arc<Mutex<RiskGuard>>,
    wallet_balance_wei: Arc<RwLock<Option<U256>>>,
    route_key: Vec<Address>,
    trigger_pool: Address,
    event_block: Option<u64>,
    is_flashblock: bool,
    events_merged: u64,
    received_at: Instant,
    after_opt: Instant,
    queue_ms: u64,
    opt_ms: u64,
    current_gas_price: U256,
    l1_data_fee_wei: u128,
    min_profit_wei: U256,
    shadow_mode: bool,
    opp: ArbOpportunity,
) -> bool
where
    P: Provider + Clone + Send + Sync + 'static,
{
    let Ok(permit) = verify_sem.try_acquire_owned() else {
        return false;
    };

    tokio::spawn(async move {
        let _permit = permit;
        let route_desc = opp
            .hops
            .iter()
            .map(|h| {
                format!(
                    "{:?}({:.2}bps@{:#x})",
                    h.protocol,
                    h.fee_pips as f64 / 100.0,
                    h.pool_address
                )
            })
            .collect::<Vec<_>>()
            .join(" -> ");

        // 实盘高速通道：跳过 QuoterV2 多跳 HTTP 往返，直接用 ArbExecutor 单次原子 eth_call 预模拟并动态竞价广播
        if !shadow_mode {
            if let Some(ref client) = executor_client {
                let cur_bal = *wallet_balance_wei.read().await;
                let risk_ok = {
                    let mut rg = risk_guard.lock().await;
                    match rg.check_and_mark_pools(&route_key, current_gas_price, cur_bal) {
                        Ok(()) => true,
                        Err(RiskRejection::PoolDebounced) => false,
                        Err(reason) => {
                            warn!(?reason, "Arb execution blocked by RiskGuard");
                            false
                        }
                    }
                };

                let current_base_fee = u128::try_from(current_gas_price).unwrap_or(10_000_000);
                let exec_outcome = if risk_ok {
                    // 使用寻优同批次只读快照（绝不跨网络 .await 持有 store.read() 读锁阻塞 WS 写入）
                    client
                        .simulate_and_execute(
                            &eval_snapshot,
                            &opp,
                            Some(trigger_pool),
                            min_profit_wei,
                            false,
                            event_block,
                            is_flashblock,
                            current_base_fee,
                            l1_data_fee_wei,
                        )
                        .await
                } else {
                    Ok(ExecutionOutcome::SimulationReverted(
                        "blocked by RiskGuard".to_string(),
                    ))
                };

                let after_exec = Instant::now();
                let quoter_ms = after_exec.saturating_duration_since(after_opt).as_millis() as u64;
                let total_ms = after_exec.saturating_duration_since(received_at).as_millis() as u64;
                let verified_block = event_block.unwrap_or(0);

                let mut release_pools_now = true;
                let outcome = match exec_outcome {
                    Ok(ExecutionOutcome::Executed {
                        tx_hash,
                        nonce,
                        signer_idx,
                        max_block_number,
                        priority_fee_wei,
                        max_fee_per_gas,
                        simulated_profit_wei,
                    }) => {
                        if let Some(ref tracker) = tx_tracker_tx {
                            if tracker
                                .try_send(TrackedTx {
                                    kind: "DEX_ARB",
                                    tx_hash,
                                    nonce,
                                    signer_idx,
                                    max_block_number,
                                    priority_fee_wei,
                                    max_fee_per_gas,
                                    expected_profit_wei: simulated_profit_wei,
                                    pools: route_key.clone(),
                                    release_pools_on_settle: true,
                                    broadcast_at: Instant::now(),
                                })
                                .is_ok()
                            {
                                release_pools_now = false;
                            } else {
                                client.mark_signer_tx_settled(signer_idx);
                            }
                        } else {
                            client.mark_signer_tx_settled(signer_idx);
                        }
                        info!(
                            tx = %tx_hash,
                            signer_idx,
                            nonce,
                            sim_profit = %format_eth(simulated_profit_wei),
                            total_ms,
                            "[LIVE FAST-PATH] Arbitrage raw tx submitted (tracking receipt)"
                        );
                        ArbVerifyOutcome::Verified {
                            verified_block,
                            onchain_out: opp.amount_in.saturating_add(simulated_profit_wei),
                            onchain_gross: simulated_profit_wei,
                            onchain_net: simulated_profit_wei,
                            ticks_crossed: 0,
                            hop_diffs: "fast-path".to_string(),
                        }
                    }
                    Ok(ExecutionOutcome::ShadowSimulated { simulated_profit_wei }) => {
                        risk_guard.lock().await.record_success();
                        ArbVerifyOutcome::Verified {
                            verified_block,
                            onchain_out: opp.amount_in.saturating_add(simulated_profit_wei),
                            onchain_gross: simulated_profit_wei,
                            onchain_net: simulated_profit_wei,
                            ticks_crossed: 0,
                            hop_diffs: "fast-path".to_string(),
                        }
                    }
                    Ok(ExecutionOutcome::SimulationReverted(_)) => ArbVerifyOutcome::Rejected {
                        verified_block,
                        onchain_out: U256::ZERO,
                        onchain_gross: U256::ZERO,
                        onchain_net: U256::ZERO,
                        ticks_crossed: 0,
                        hop_diffs: "fast-path".to_string(),
                        drifted_pools: Vec::new(),
                    },
                    Err(e) => {
                        error!(error = %e, "Arbitrage execution error");
                        if risk_guard.lock().await.record_failure() {
                            warn!("RiskGuard circuit breaker TRIPPED after consecutive failures!");
                        }
                        ArbVerifyOutcome::Error(e.to_string())
                    }
                };

                let _ = worker_tx
                    .send(ArbWorkerMessage {
                        base_token: opp.base_token,
                        route_key,
                        release_pools_now,
                        route_desc,
                        event_block,
                        events_merged,
                        amount_in: opp.amount_in,
                        offline_out: opp.expected_out,
                        offline_net: opp.net_profit_wei,
                        queue_ms,
                        opt_ms,
                        quoter_ms,
                        total_ms,
                        outcome,
                    })
                    .await;
                return;
            }
        }

        // Shadow 观测通道：复用寻优同批次只读快照做逐跳偏差比对（零持锁跨网络 .await，且保证 hop_diffs 与 opp 完全同源）
        let quoter_res = verify_opportunity_onchain_at_block(
            &provider,
            Some(eval_snapshot.as_ref()),
            &opp,
            event_block,
        )
        .await;
        let after_quoter = Instant::now();
        let quoter_ms = after_quoter.saturating_duration_since(after_opt).as_millis() as u64;
        let total_ms = after_quoter.saturating_duration_since(received_at).as_millis() as u64;

        let mut release_pools_now = true;
        let outcome = match quoter_res {
            Ok(v) if v.net_profit_wei >= min_profit_wei => {
                // 异步启动 B+1 块存活率复检
                spawn_next_block_survival_check(
                    provider.clone(),
                    Arc::clone(&store),
                    next_block_sem,
                    next_block_tx,
                    opp.clone(),
                    v.verified_block,
                    v.net_profit_wei,
                    min_profit_wei,
                );

                // 若配置了执行客户端，紧接着在后台 Worker 内完成合约级 Shadow 模拟
                if let Some(ref client) = executor_client {
                    let cur_bal = *wallet_balance_wei.read().await;
                    let risk_ok = {
                        let mut rg = risk_guard.lock().await;
                        match rg.check_and_mark_pools(&route_key, current_gas_price, cur_bal) {
                            Ok(()) => true,
                            Err(RiskRejection::PoolDebounced) => false,
                            Err(reason) => {
                                warn!(?reason, "Arb execution blocked by RiskGuard");
                                false
                            }
                        }
                    };

                    if risk_ok {
                        let current_base_fee =
                            u128::try_from(current_gas_price).unwrap_or(10_000_000);
                        // 克隆只读快照后立即释放 RwLock，避免远程 eth_call 期间阻塞 WS 写锁
                        let sim_snapshot = store.read().await.clone();
                        match client
                            .simulate_and_execute(
                                &sim_snapshot,
                                &opp,
                                Some(trigger_pool),
                                min_profit_wei,
                                shadow_mode,
                                Some(v.verified_block),
                                is_flashblock,
                                current_base_fee,
                                l1_data_fee_wei,
                            )
                            .await
                        {
                            Ok(ExecutionOutcome::Executed {
                                tx_hash,
                                nonce,
                                signer_idx,
                                max_block_number,
                                priority_fee_wei,
                                max_fee_per_gas,
                                simulated_profit_wei,
                            }) => {
                                if let Some(ref tracker) = tx_tracker_tx {
                                    if tracker
                                        .try_send(TrackedTx {
                                            kind: "DEX_ARB",
                                            tx_hash,
                                            nonce,
                                            signer_idx,
                                            max_block_number,
                                            priority_fee_wei,
                                            max_fee_per_gas,
                                            expected_profit_wei: simulated_profit_wei,
                                            pools: route_key.clone(),
                                            release_pools_on_settle: true,
                                            broadcast_at: Instant::now(),
                                        })
                                        .is_ok()
                                    {
                                        release_pools_now = false;
                                    } else {
                                        client.mark_signer_tx_settled(signer_idx);
                                    }
                                } else {
                                    client.mark_signer_tx_settled(signer_idx);
                                }
                                info!(
                                    tx = %tx_hash,
                                    signer_idx,
                                    nonce,
                                    sim_profit = %format_eth(simulated_profit_wei),
                                    "Live arbitrage tx submitted"
                                );
                            }
                            Ok(ExecutionOutcome::ShadowSimulated { .. }) => {
                                risk_guard.lock().await.record_success();
                            }
                            Ok(ExecutionOutcome::SimulationReverted(_)) => {}
                            Err(e) => {
                                error!(error = %e, "Arbitrage execution error");
                                if risk_guard.lock().await.record_failure() {
                                    warn!("RiskGuard circuit breaker TRIPPED after consecutive failures!");
                                }
                            }
                        }
                    }
                }

                ArbVerifyOutcome::Verified {
                    verified_block: v.verified_block,
                    onchain_out: v.expected_out,
                    onchain_gross: v.gross_profit_wei,
                    onchain_net: v.net_profit_wei,
                    ticks_crossed: v.total_ticks_crossed,
                    hop_diffs: format_hop_diffs(&v.hop_diffs),
                }
            }
            Ok(v) => {
                let drifted_pools: Vec<(Address, i64)> = v
                    .hop_diffs
                    .iter()
                    .filter(|d| d.diff_bps.abs() >= 10)
                    .map(|d| (d.pool_address, d.diff_bps))
                    .collect();
                ArbVerifyOutcome::Rejected {
                    verified_block: v.verified_block,
                    onchain_out: v.expected_out,
                    onchain_gross: v.gross_profit_wei,
                    onchain_net: v.net_profit_wei,
                    ticks_crossed: v.total_ticks_crossed,
                    hop_diffs: format_hop_diffs(&v.hop_diffs),
                    drifted_pools,
                }
            }
            Err(e) => ArbVerifyOutcome::Error(e.to_string()),
        };

        let _ = worker_tx
            .send(ArbWorkerMessage {
                base_token: opp.base_token,
                route_key,
                release_pools_now,
                route_desc,
                event_block,
                events_merged,
                amount_in: opp.amount_in,
                offline_out: opp.expected_out,
                offline_net: opp.net_profit_wei,
                queue_ms,
                opt_ms,
                quoter_ms,
                total_ms,
                outcome,
            })
            .await;
    });

    true
}

/// 实盘原子合批执行多条不冲突套利闭环（调用合约 `executeBatchArb` 摊薄基础 Gas 与 L1 Data Fee）
#[allow(clippy::too_many_arguments)]
fn spawn_batch_arb_exec(
    verify_sem: Arc<Semaphore>,
    worker_tx: mpsc::Sender<ArbWorkerMessage>,
    tx_tracker_tx: Option<mpsc::Sender<TrackedTx>>,
    eval_snapshot: Arc<PoolStore>,
    executor_client: Arc<ArbExecutorClient>,
    risk_guard: Arc<Mutex<RiskGuard>>,
    wallet_balance_wei: Arc<RwLock<Option<U256>>>,
    route_key: Vec<Address>,
    _trigger_pool: Address,
    event_block: Option<u64>,
    is_flashblock: bool,
    events_merged: u64,
    received_at: Instant,
    after_opt: Instant,
    queue_ms: u64,
    opt_ms: u64,
    current_gas_price: U256,
    l1_data_fee_wei: u128,
    min_profit_wei: U256,
    opps: Vec<ArbOpportunity>,
) -> bool {
    let Ok(permit) = verify_sem.try_acquire_owned() else {
        return false;
    };

    tokio::spawn(async move {
        let _permit = permit;
        let route_desc = format!("BATCH({} disjoint cycles)", opps.len());
        let total_amount_in = opps
            .first()
            .map(|o| o.amount_in)
            .unwrap_or(U256::ZERO);
        let total_offline_net = opps
            .iter()
            .fold(U256::ZERO, |acc, o| acc.saturating_add(o.net_profit_wei));
        let total_offline_out = total_amount_in.saturating_add(total_offline_net);

        let cur_bal = *wallet_balance_wei.read().await;
        let risk_ok = {
            let mut rg = risk_guard.lock().await;
            match rg.check_and_mark_pools(&route_key, current_gas_price, cur_bal) {
                Ok(()) => true,
                Err(RiskRejection::PoolDebounced) => false,
                Err(reason) => {
                    warn!(?reason, "Batch arb execution blocked by RiskGuard");
                    false
                }
            }
        };

        let current_base_fee = u128::try_from(current_gas_price).unwrap_or(10_000_000);
        let exec_outcome = if risk_ok {
            // 使用寻优同批次只读快照（绝不跨网络 .await 持有 store.read() 读锁阻塞 WS 写入）
            executor_client
                .simulate_and_execute_batch(
                    &eval_snapshot,
                    &opps,
                    min_profit_wei,
                    false,
                    event_block,
                    is_flashblock,
                    current_base_fee,
                    l1_data_fee_wei,
                )
                .await
        } else {
            Ok(ExecutionOutcome::SimulationReverted(
                "blocked by RiskGuard".to_string(),
            ))
        };

        let after_exec = Instant::now();
        let quoter_ms = after_exec.saturating_duration_since(after_opt).as_millis() as u64;
        let total_ms = after_exec.saturating_duration_since(received_at).as_millis() as u64;
        let verified_block = event_block.unwrap_or(0);

        let mut release_pools_now = true;
        let outcome = match exec_outcome {
            Ok(ExecutionOutcome::Executed {
                tx_hash,
                nonce,
                signer_idx,
                max_block_number,
                priority_fee_wei,
                max_fee_per_gas,
                simulated_profit_wei,
            }) => {
                if let Some(ref tracker) = tx_tracker_tx {
                    if tracker
                        .try_send(TrackedTx {
                            kind: "DEX_BATCH_ARB",
                            tx_hash,
                            nonce,
                            signer_idx,
                            max_block_number,
                            priority_fee_wei,
                            max_fee_per_gas,
                            expected_profit_wei: simulated_profit_wei,
                            pools: route_key.clone(),
                            release_pools_on_settle: true,
                            broadcast_at: Instant::now(),
                        })
                        .is_ok()
                    {
                        release_pools_now = false;
                    } else {
                        executor_client.mark_signer_tx_settled(signer_idx);
                    }
                } else {
                    executor_client.mark_signer_tx_settled(signer_idx);
                }
                info!(
                    tx = %tx_hash,
                    signer_idx,
                    nonce,
                    batch_len = opps.len(),
                    sim_profit = %format_eth(simulated_profit_wei),
                    total_ms,
                    "[LIVE BATCH] Atomic executeBatchArb raw tx submitted"
                );
                ArbVerifyOutcome::Verified {
                    verified_block,
                    onchain_out: total_amount_in.saturating_add(simulated_profit_wei),
                    onchain_gross: simulated_profit_wei,
                    onchain_net: simulated_profit_wei,
                    ticks_crossed: 0,
                    hop_diffs: "batch-fast-path".to_string(),
                }
            }
            Ok(ExecutionOutcome::ShadowSimulated { simulated_profit_wei }) => {
                risk_guard.lock().await.record_success();
                ArbVerifyOutcome::Verified {
                    verified_block,
                    onchain_out: total_amount_in.saturating_add(simulated_profit_wei),
                    onchain_gross: simulated_profit_wei,
                    onchain_net: simulated_profit_wei,
                    ticks_crossed: 0,
                    hop_diffs: "batch-fast-path".to_string(),
                }
            }
            Ok(ExecutionOutcome::SimulationReverted(_)) => ArbVerifyOutcome::Rejected {
                verified_block,
                onchain_out: U256::ZERO,
                onchain_gross: U256::ZERO,
                onchain_net: U256::ZERO,
                ticks_crossed: 0,
                hop_diffs: "batch-fast-path".to_string(),
                drifted_pools: Vec::new(),
            },
            Err(e) => {
                error!(error = %e, "Batch arbitrage execution error");
                if risk_guard.lock().await.record_failure() {
                    warn!("RiskGuard circuit breaker TRIPPED after consecutive failures!");
                }
                ArbVerifyOutcome::Error(e.to_string())
            }
        };

        let _ = worker_tx
            .send(ArbWorkerMessage {
                base_token: opps
                    .first()
                    .map(|o| o.base_token)
                    .unwrap_or(base_addresses::WETH),
                route_key,
                release_pools_now,
                route_desc,
                event_block,
                events_merged,
                amount_in: total_amount_in,
                offline_out: total_offline_out,
                offline_net: total_offline_net,
                queue_ms,
                opt_ms,
                quoter_ms,
                total_ms,
                outcome,
            })
            .await;
    });

    true
}

/// 后台异步 UniswapX 意图核验与执行回传消息（零阻塞主事件循环）
enum IntentWorkerOutcome {
    Verified {
        real_net_eth: U256,
        submitted: bool,
    },
    Rejected,
    Error,
}

struct IntentWorkerMessage {
    order_hash: String,
    deadline: u64,
    pools: Vec<Address>,
    /// 若实盘已发单并移交 `TxTracker` 等待链上终态，则为 `false`（由 Tracker 终态后再释放池子在途锁）
    release_pools_now: bool,
    outcome: IntentWorkerOutcome,
}

/// 后台异步执行 UniswapX 意图单 QuoterV2 复核 + 合约模拟/发单（不阻塞 DEX WS 事件主循环）
#[allow(clippy::too_many_arguments)]
fn spawn_intent_verify_and_exec<P>(
    provider: P,
    intent_sem: Arc<Semaphore>,
    worker_tx: mpsc::Sender<IntentWorkerMessage>,
    tx_tracker_tx: Option<mpsc::Sender<TrackedTx>>,
    store: Arc<RwLock<PoolStore>>,
    executor_client: Option<Arc<ArbExecutorClient>>,
    risk_guard: Arc<Mutex<RiskGuard>>,
    wallet_balance_wei: Arc<RwLock<Option<U256>>>,
    latest_block_number: Arc<AtomicU64>,
    current_gas_price: U256,
    cur_l1_fee_wei: u128,
    min_profit_wei: U256,
    shadow_mode: bool,
    plan: IntentFillPlan,
) -> bool
where
    P: Provider + Clone + Send + Sync + 'static,
{
    let Ok(permit) = intent_sem.try_acquire_owned() else {
        return false;
    };

    tokio::spawn(async move {
        let _permit = permit;
        let order_hash = plan.order.order_hash.clone();
        let deadline = plan.order.deadline;
        let intent_pools: Vec<Address> = plan.hops.iter().map(|h| h.pool_address).collect();

        // 实盘高速通道：跳过多余的逐跳 QuoterV2 HTTP 往返，直接调用 ArbExecutorClient（单次原子 eth_call）
        if !shadow_mode {
            if let Some(ref client) = executor_client {
                let cur_bal = *wallet_balance_wei.read().await;
                let risk_ok = {
                    let mut rg = risk_guard.lock().await;
                    match rg.check_and_mark_pools(&intent_pools, current_gas_price, cur_bal) {
                        Ok(()) => true,
                        Err(RiskRejection::PoolDebounced) => false,
                        Err(reason) => {
                            warn!(?reason, "Intent fill blocked by RiskGuard");
                            false
                        }
                    }
                };

                if !risk_ok {
                    let _ = worker_tx
                        .send(IntentWorkerMessage {
                            order_hash,
                            deadline,
                            pools: intent_pools,
                            release_pools_now: true,
                            outcome: IntentWorkerOutcome::Rejected,
                        })
                        .await;
                    return;
                }

                let min_surplus = (plan.surplus_output_token / U256::from(2u64)).max(U256::from(1u64));
                let current_base_fee = u128::try_from(current_gas_price).unwrap_or(10_000_000);
                let cur_blk = latest_block_number.load(Ordering::Relaxed);
                let blk_hint = if cur_blk > 0 { Some(cur_blk) } else { None };
                // 克隆只读快照后立即释放 RwLock，避免远程 eth_call 期间阻塞 WS 写锁
                let sim_snapshot = store.read().await.clone();
                let mut release_pools_now = true;
                let outcome = match client
                    .simulate_and_fill_intent(
                        &sim_snapshot,
                        &plan,
                        min_surplus,
                        min_profit_wei,
                        false,
                        blk_hint,
                        current_base_fee,
                        cur_l1_fee_wei,
                    )
                    .await
                {
                    Ok(ExecutionOutcome::Executed {
                        tx_hash,
                        nonce,
                        signer_idx,
                        max_block_number,
                        priority_fee_wei,
                        max_fee_per_gas,
                        simulated_profit_wei,
                    }) => {
                        if let Some(ref tracker) = tx_tracker_tx {
                            if tracker
                                .try_send(TrackedTx {
                                    kind: "UNISWAPX_INTENT",
                                    tx_hash,
                                    nonce,
                                    signer_idx,
                                    max_block_number,
                                    priority_fee_wei,
                                    max_fee_per_gas,
                                    expected_profit_wei: simulated_profit_wei,
                                    pools: intent_pools.clone(),
                                    release_pools_on_settle: true,
                                    broadcast_at: Instant::now(),
                                })
                                .is_ok()
                            {
                                release_pools_now = false;
                            } else {
                                client.mark_signer_tx_settled(signer_idx);
                            }
                        } else {
                            client.mark_signer_tx_settled(signer_idx);
                        }
                        info!(
                            tx = %tx_hash,
                            signer_idx,
                            nonce,
                            order_hash = %order_hash,
                            sim_net = %format_eth(simulated_profit_wei),
                            "[LIVE INTENT FAST-PATH] UniswapX fill raw tx submitted (skipped redundant QuoterV2)"
                        );
                        IntentWorkerOutcome::Verified {
                            real_net_eth: simulated_profit_wei,
                            submitted: true,
                        }
                    }
                    Ok(ExecutionOutcome::ShadowSimulated { simulated_profit_wei }) => {
                        risk_guard.lock().await.record_success();
                        IntentWorkerOutcome::Verified {
                            real_net_eth: simulated_profit_wei,
                            submitted: false,
                        }
                    }
                    Ok(ExecutionOutcome::SimulationReverted(_)) => IntentWorkerOutcome::Rejected,
                    Err(e) => {
                        error!(error = %e, "UniswapX intent fill error");
                        if risk_guard.lock().await.record_failure() {
                            warn!("RiskGuard circuit breaker TRIPPED after consecutive failures!");
                        }
                        IntentWorkerOutcome::Error
                    }
                };

                let _ = worker_tx
                    .send(IntentWorkerMessage {
                        order_hash,
                        deadline,
                        pools: intent_pools,
                        release_pools_now,
                        outcome,
                    })
                    .await;
                return;
            }
        }

        // 1. Shadow 观测模式：QuoterV2 复核意图路由的链上真实输出（扣除含 priorityFee 的完整 Gas 成本）
        let verified_out = match verify_hops_onchain(&provider, &plan.hops, plan.effective_input)
            .await
        {
            Ok((out, ticks_crossed)) if out > plan.required_user_output => {
                let real_surplus = out - plan.required_user_output;
                let real_surplus_eth = {
                    let guard = store.read().await;
                    estimate_value_in_weth(&guard, plan.order.output_token, real_surplus)
                };
                // 使用 plan.estimated_gas_cost_wei（已包含 baseFee + priorityFee 竞价 + L1 Data Fee）
                let real_net_eth = real_surplus_eth.saturating_sub(plan.estimated_gas_cost_wei);
                if real_net_eth < min_profit_wei {
                    warn!(
                        order_hash = %order_hash,
                        real_net = %format_eth(real_net_eth),
                        priority_fee_wei = plan.priority_fee_wei,
                        ticks_crossed,
                        "[INTENT REJECTED] On-chain QuoterV2 net profit (after priority fee) below threshold"
                    );
                    let _ = worker_tx
                        .send(IntentWorkerMessage {
                            order_hash,
                            deadline,
                            pools: intent_pools,
                            release_pools_now: true,
                            outcome: IntentWorkerOutcome::Rejected,
                        })
                        .await;
                    return;
                }
                info!(
                    order_hash = %order_hash,
                    hops = plan.hops.len(),
                    est_net = %format_eth(plan.net_profit_eth_wei),
                    real_net = %format_eth(real_net_eth),
                    priority_fee_wei = plan.priority_fee_wei,
                    ticks_crossed,
                    "[INTENT VERIFIED] Profitable UniswapX user intent detected!"
                );
                (real_surplus, real_net_eth)
            }
            Ok((_, ticks_crossed)) => {
                warn!(
                    order_hash = %order_hash,
                    ticks_crossed,
                    "[INTENT REJECTED] On-chain QuoterV2 output <= required user output"
                );
                let _ = worker_tx
                    .send(IntentWorkerMessage {
                        order_hash,
                        deadline,
                        pools: intent_pools,
                        release_pools_now: true,
                        outcome: IntentWorkerOutcome::Rejected,
                    })
                    .await;
                return;
            }
            Err(e) => {
                warn!(order_hash = %order_hash, error = %e, "[INTENT QUOTER ERROR]");
                let _ = worker_tx
                    .send(IntentWorkerMessage {
                        order_hash,
                        deadline,
                        pools: intent_pools,
                        release_pools_now: true,
                        outcome: IntentWorkerOutcome::Error,
                    })
                    .await;
                return;
            }
        };

        let (real_surplus, real_net_eth) = verified_out;
        let mut submitted = false;
        let mut release_pools_now = true;

        // 2. 可选执行合约模拟 / 实盘发单
        if let Some(ref client) = executor_client {
            let cur_bal = *wallet_balance_wei.read().await;
            let risk_ok = {
                let mut rg = risk_guard.lock().await;
                match rg.check_and_mark_pools(&intent_pools, current_gas_price, cur_bal) {
                    Ok(()) => true,
                    Err(RiskRejection::PoolDebounced) => false,
                    Err(reason) => {
                        warn!(?reason, "Intent fill blocked by RiskGuard");
                        false
                    }
                }
            };

            if risk_ok {
                // 以 50% 复核盈余作为链上最低利润底线（允许轻微滑点同时确保盈利）
                let min_surplus = (real_surplus / U256::from(2u64)).max(U256::from(1u64));
                let current_base_fee = u128::try_from(current_gas_price).unwrap_or(10_000_000);
                let cur_blk = latest_block_number.load(Ordering::Relaxed);
                let blk_hint = if cur_blk > 0 { Some(cur_blk) } else { None };
                // 克隆只读快照后立即释放 RwLock，避免远程 eth_call 期间阻塞 WS 写锁
                let sim_snapshot = store.read().await.clone();
                match client
                    .simulate_and_fill_intent(
                        &sim_snapshot,
                        &plan,
                        min_surplus,
                        min_profit_wei,
                        shadow_mode,
                        blk_hint,
                        current_base_fee,
                        cur_l1_fee_wei,
                    )
                    .await
                {
                    Ok(ExecutionOutcome::Executed {
                        tx_hash,
                        nonce,
                        signer_idx,
                        max_block_number,
                        priority_fee_wei,
                        max_fee_per_gas,
                        simulated_profit_wei,
                    }) => {
                        submitted = true;
                        if let Some(ref tracker) = tx_tracker_tx {
                            if tracker
                                .try_send(TrackedTx {
                                    kind: "UNISWAPX_INTENT",
                                    tx_hash,
                                    nonce,
                                    signer_idx,
                                    max_block_number,
                                    priority_fee_wei,
                                    max_fee_per_gas,
                                    expected_profit_wei: simulated_profit_wei,
                                    pools: intent_pools.clone(),
                                    release_pools_on_settle: true,
                                    broadcast_at: Instant::now(),
                                })
                                .is_ok()
                            {
                                release_pools_now = false;
                            } else {
                                client.mark_signer_tx_settled(signer_idx);
                            }
                        } else {
                            client.mark_signer_tx_settled(signer_idx);
                        }
                        info!(
                            tx = %tx_hash,
                            signer_idx,
                            nonce,
                            order_hash = %order_hash,
                            "Live UniswapX intent fill raw tx submitted (tracking receipt)"
                        );
                    }
                    Ok(ExecutionOutcome::ShadowSimulated { .. }) => {
                        risk_guard.lock().await.record_success();
                    }
                    Ok(ExecutionOutcome::SimulationReverted(_)) => {}
                    Err(e) => {
                        error!(error = %e, "UniswapX intent fill error");
                        if risk_guard.lock().await.record_failure() {
                            warn!("RiskGuard circuit breaker TRIPPED after consecutive failures!");
                        }
                    }
                }
            }
        }

        let _ = worker_tx
            .send(IntentWorkerMessage {
                order_hash,
                deadline,
                pools: intent_pools,
                release_pools_now,
                outcome: IntentWorkerOutcome::Verified {
                    real_net_eth,
                    submitted,
                },
            })
            .await;
    });

    true
}

/// 同块自适应静默排空合并后的事件批次
struct DrainedEventBatch {
    batch_pools: HashSet<Address>,
    batch_block: Option<u64>,
    from_flashblock: bool,
    latest_received_at: Instant,
    stale_dropped: u64,
    events_merged: u64,
}

/// 同块 WS 日志自适应静默排空（支持 Flashblocks 零等待即时冲刷与 `newHeads` 区块边界冲刷）：
/// - 若收到来自 Flashblocks 的完整 200ms 原子批次（`flush_immediately = true`），零等待直接返回求解；
/// - 若在排空期间收到 `newHeads` 到达本块边界，立即冲刷退出，消除 8~25ms 固定等待延迟；
/// - 否则沿用自适应静默窗口，确保同块突发日志合并完整。
async fn drain_block_event_batch(
    first_ev: PoolUpdateEvent,
    event_rx: &mut mpsc::Receiver<PoolUpdateEvent>,
    block_flush_rx: &mut watch::Receiver<u64>,
    latest_seen_block: &mut u64,
    quiet_window: Duration,
    max_wait: Duration,
) -> DrainedEventBatch {
    let batch_start = Instant::now();
    let hard_deadline = batch_start + max_wait.max(quiet_window);

    let mut batch_pools: HashSet<Address> = HashSet::new();
    let mut batch_block = first_ev.block_number;
    let mut latest_received_at = first_ev.received_at;
    let mut stale_dropped = 0u64;
    let mut events_merged = 1u64;
    let mut immediate_flush = false;
    let mut from_flashblock = false;

    let ingest = |ev: PoolUpdateEvent,
                  latest_seen: &mut u64,
                  pools: &mut HashSet<Address>,
                  b_block: &mut Option<u64>,
                  last_rx: &mut Instant,
                  stale_cnt: &mut u64,
                  flush_now: &mut bool,
                  is_fb: &mut bool| {
        if ev.flush_immediately {
            *flush_now = true;
        }
        if ev.is_flashblock {
            *is_fb = true;
        }
        if let Some(nb) = ev.block_number {
            if nb < *latest_seen {
                *stale_cnt += 1;
                return;
            }
            if nb > *latest_seen {
                *latest_seen = nb;
            }
            *b_block = Some(b_block.map_or(nb, |cur| cur.max(nb)));
        }
        if ev.received_at > *last_rx {
            *last_rx = ev.received_at;
        }
        pools.insert(ev.pool_address);
    };

    ingest(
        first_ev,
        latest_seen_block,
        &mut batch_pools,
        &mut batch_block,
        &mut latest_received_at,
        &mut stale_dropped,
        &mut immediate_flush,
        &mut from_flashblock,
    );

    if !quiet_window.is_zero() && !immediate_flush {
        let mut last_event_at = batch_start;
        let mut flush_rx_open = true;
        loop {
            while let Ok(next_ev) = event_rx.try_recv() {
                events_merged += 1;
                last_event_at = Instant::now();
                ingest(
                    next_ev,
                    latest_seen_block,
                    &mut batch_pools,
                    &mut batch_block,
                    &mut latest_received_at,
                    &mut stale_dropped,
                    &mut immediate_flush,
                    &mut from_flashblock,
                );
            }
            if immediate_flush {
                break;
            }

            let now = Instant::now();
            let remaining_hard = hard_deadline.saturating_duration_since(now);
            let remaining_quiet =
                quiet_window.saturating_sub(now.saturating_duration_since(last_event_at));
            if remaining_hard.is_zero() || remaining_quiet.is_zero() {
                break;
            }
            let wait_for = remaining_quiet.min(remaining_hard);
            tokio::select! {
                res = tokio::time::timeout(wait_for, event_rx.recv()) => {
                    match res {
                        Ok(Some(next_ev)) => {
                            events_merged += 1;
                            last_event_at = Instant::now();
                            ingest(
                                next_ev,
                                latest_seen_block,
                                &mut batch_pools,
                                &mut batch_block,
                                &mut latest_received_at,
                                &mut stale_dropped,
                                &mut immediate_flush,
                                &mut from_flashblock,
                            );
                            if immediate_flush {
                                break;
                            }
                        }
                        // 连续 quiet_window 无新日志到达（本块日志推送完毕）或通道关闭
                        Err(_) | Ok(None) => break,
                    }
                }
                changed = block_flush_rx.changed(), if flush_rx_open => {
                    match changed {
                        Ok(()) => {
                            let head_blk = *block_flush_rx.borrow();
                            // 注意：Alchemy/PublicNode 的 `newHeads(B)` 往往早于或穿插在 `logs(B)` 之间到达，
                            // 仅当收到严格更新的块头 `head_blk > b`（B+1 已出块）才说明块 B 日志必然结束并立刻提前冲刷；
                            // 若 `head_blk == b`，绝不可在 0ms 处截断，否则会把同块内多笔交易/同笔多跳日志拦腰截断，制造虚假中间态价差！
                            if batch_block.is_some_and(|b| head_blk > b) {
                                break;
                            }
                        }
                        Err(_) => {
                            flush_rx_open = false;
                        }
                    }
                }
            }
        }
    }

    // 退出前再做一次零等待排空，顺手收掉最后时刻刚入队的事件
    while let Ok(next_ev) = event_rx.try_recv() {
        events_merged += 1;
        ingest(
            next_ev,
            latest_seen_block,
            &mut batch_pools,
            &mut batch_block,
            &mut latest_received_at,
            &mut stale_dropped,
            &mut immediate_flush,
            &mut from_flashblock,
        );
    }

    DrainedEventBatch {
        batch_pools,
        batch_block,
        from_flashblock,
        latest_received_at,
        stale_dropped,
        events_merged,
    }
}

/// 池子粒度在途去重锁记录（附带锁定区块号，配合多 EOA 空闲槽位与 Flashblocks 200ms 核销消除热门池长期阻塞）
#[derive(Debug, Clone, Copy)]
struct InFlightPoolLock {
    count: usize,
    locked_block: Option<u64>,
}

/// 池子粒度在途去重锁辅助函数（统一覆盖单路径与 Batch 路径，杜绝跨模式穿透）
#[inline]
fn has_inflight_pool(in_flight_pools: &HashMap<Address, InFlightPoolLock>, pools: &[Address]) -> bool {
    pools.iter().any(|p| in_flight_pools.contains_key(p))
}

/// 结合区块推进与空闲 EOA 状态判定池子是否需要跳过：
/// - 同块或无空闲 EOA 时严格互斥；
/// - 若已推进到严格更新的区块（`current_block > locked_block`）且存在空闲 EOA，则允许立即在新状态上发单，
///   彻底避免慢速 HTTP `eth_getTransactionReceipt` 轮询把热门池锁死 300ms~2s。
#[inline]
fn is_pool_locked_for_block(
    in_flight_pools: &HashMap<Address, InFlightPoolLock>,
    pools: &[Address],
    current_block: Option<u64>,
    allow_newer_block_bypass: bool,
) -> bool {
    pools.iter().any(|p| match in_flight_pools.get(p) {
        None => false,
        Some(entry) => {
            if allow_newer_block_bypass {
                if let (Some(cur), Some(locked)) = (current_block, entry.locked_block) {
                    if cur > locked {
                        return false;
                    }
                }
            }
            true
        }
    })
}

#[inline]
fn acquire_inflight_pools(
    in_flight_pools: &mut HashMap<Address, InFlightPoolLock>,
    pools: &[Address],
    block_number: Option<u64>,
) {
    for &p in pools {
        let entry = in_flight_pools.entry(p).or_insert(InFlightPoolLock {
            count: 0,
            locked_block: block_number,
        });
        entry.count += 1;
        if let Some(bn) = block_number {
            entry.locked_block = Some(entry.locked_block.map_or(bn, |cur| cur.max(bn)));
        }
    }
}

#[inline]
fn release_inflight_pools(
    in_flight_pools: &mut HashMap<Address, InFlightPoolLock>,
    pools: &[Address],
) {
    for &p in pools {
        if let Some(entry) = in_flight_pools.get_mut(&p) {
            if entry.count <= 1 {
                in_flight_pools.remove(&p);
            } else {
                entry.count -= 1;
            }
        }
    }
}

/// 后台 B+1 块存活率复检结果
struct NextBlockCheckResult {
    route_key: Vec<Address>,
    route_tokens: Vec<Address>,
    verified_block: u64,
    target_block: u64,
    initial_net_wei: U256,
    next_block_net_wei: U256,
    ticks_crossed: u32,
    survived: bool,
}

/// 方案 2（滞留假机会自动隔离）：持久化自动毒币/含税币黑名单文件路径
const AUTO_TOKEN_BLACKLIST_PATH: &str = "./data/auto_token_blacklist.json";

fn load_auto_token_blacklist() -> HashSet<Address> {
    let Ok(content) = std::fs::read_to_string(AUTO_TOKEN_BLACKLIST_PATH) else {
        return HashSet::new();
    };
    let Ok(addrs) = serde_json::from_str::<Vec<String>>(&content) else {
        return HashSet::new();
    };
    addrs
        .into_iter()
        .filter_map(|s| s.parse::<Address>().ok())
        .collect()
}

fn save_auto_token_blacklist(set: &HashSet<Address>) {
    if let Some(parent) = std::path::Path::new(AUTO_TOKEN_BLACKLIST_PATH).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let list: Vec<String> = set.iter().map(|a| format!("{a:#x}")).collect();
    if let Ok(json) = serde_json::to_string_pretty(&list) {
        let _ = std::fs::write(AUTO_TOKEN_BLACKLIST_PATH, json);
    }
}

/// 判断两个净利数值是否基本一致（差值 <= 2%，用于识别全网没人吃的滞留税币/蜜罐假机会）
fn is_nearly_same_profit(a: U256, b: U256) -> bool {
    if a.is_zero() || b.is_zero() {
        return false;
    }
    let diff = if a >= b { a - b } else { b - a };
    diff.saturating_mul(U256::from(100u64)) <= a.saturating_mul(U256::from(2u64))
}

/// 异步在下一个区块（B+1）复核同一套利路径是否仍然存活（不阻塞主事件循环）
#[allow(clippy::too_many_arguments)]
fn spawn_next_block_survival_check<P>(
    provider: P,
    store: Arc<RwLock<PoolStore>>,
    semaphore: Arc<Semaphore>,
    tx: mpsc::Sender<NextBlockCheckResult>,
    opp: ArbOpportunity,
    verified_block: u64,
    initial_net_wei: U256,
    min_profit_wei: U256,
) where
    P: Provider + Clone + Send + Sync + 'static,
{
    let Ok(permit) = semaphore.try_acquire_owned() else {
        warn!(
            verified_block,
            "[NEXT-BLOCK SKIPPED] Too many concurrent B+1 survival checks in flight"
        );
        return;
    };

    tokio::spawn(async move {
        let _permit = permit;
        let target_block = verified_block.saturating_add(1);

        // 适配 Base 200ms 出块节奏：先等待 250ms 再每 200ms 轮询（最多 6s，同样兼容 2s 区块）
        tokio::time::sleep(Duration::from_millis(250)).await;

        let mut reached = false;
        for _ in 0..30 {
            match provider.get_block_number().await {
                Ok(latest) if latest >= target_block => {
                    reached = true;
                    break;
                }
                Ok(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                Err(e) => {
                    warn!(
                        verified_block,
                        target_block,
                        error = %e,
                        "[NEXT-BLOCK ERROR] Failed to poll block number for B+1 check"
                    );
                    return;
                }
            }
        }

        if !reached {
            warn!(
                verified_block,
                target_block,
                "[NEXT-BLOCK TIMEOUT] Timed out waiting for B+1 block"
            );
            return;
        }

        // 克隆只读快照后立即释放 RwLock，避免 B+1 QuoterV2 远程调用期间阻塞 WS 写锁
        let next_snapshot = store.read().await.clone();
        let next_res = verify_opportunity_onchain_at_block(
            &provider,
            Some(&next_snapshot),
            &opp,
            Some(target_block),
        )
        .await;
        match next_res {
            Ok(v) => {
                let survived = v.net_profit_wei >= min_profit_wei;
                let route_key: Vec<Address> = opp.hops.iter().map(|h| h.pool_address).collect();
                let mut route_tokens: Vec<Address> = Vec::with_capacity(opp.hops.len() * 2);
                for h in &opp.hops {
                    if !route_tokens.contains(&h.token_in) {
                        route_tokens.push(h.token_in);
                    }
                    if !route_tokens.contains(&h.token_out) {
                        route_tokens.push(h.token_out);
                    }
                }
                let _ = tx
                    .send(NextBlockCheckResult {
                        route_key,
                        route_tokens,
                        verified_block,
                        target_block,
                        initial_net_wei,
                        next_block_net_wei: v.net_profit_wei,
                        ticks_crossed: v.total_ticks_crossed,
                        survived,
                    })
                    .await;
            }
            Err(e) => {
                warn!(
                    verified_block,
                    target_block,
                    error = %e,
                    "[NEXT-BLOCK ERROR] Failed to verify opportunity at B+1"
                );
            }
        }
    });
}

/// 安装兼容代理/中间盒环境的全局 rustls CryptoProvider：
/// 过滤掉后量子大包密钥交换组（如 X25519MLKEM768），防止 WSS/HTTPS 握手时
/// ClientHello 超过 MTU 分片引发 `BadRecordMac` 或 SNI 嗅探断连。
fn install_compatible_tls_provider() {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider
        .kx_groups
        .retain(|g| !format!("{:?}", g.name()).contains("MLKEM"));
    let _ = provider.install_default();
}

#[tokio::main]
async fn main() -> Result<()> {
    install_compatible_tls_provider();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = AppConfig::from_env()?;
    info!(
        chain_id = cfg.chain_id,
        shadow_mode = cfg.shadow_mode,
        skip_preflight_sim = cfg.skip_preflight_sim,
        enable_local_revm = cfg.enable_local_revm,
        drain_quiet_ms = cfg.block_drain_quiet_ms,
        drain_max_ms = cfg.block_drain_max_ms,
        enable_intents = cfg.enable_intents,
        min_profit = %format_eth(cfg.min_profit_wei),
        http_rpc = %redact_rpc_url(&cfg.http_rpc_url),
        ws_rpc = %redact_rpc_url(&cfg.ws_rpc_url),
        "Starting Base Dual-Engine Solver (DEX Arb + UniswapX Intents)"
    );

    let local_revm_db = cfg
        .enable_local_revm
        .then(|| Arc::new(RwLock::new(HotMemDb::new())));
    let latest_block_number = Arc::new(AtomicU64::new(0));

    // 可选初始化链上执行客户端（支持多 EOA 并发池、按池自适应竞价与块高对齐远程预模拟）
    let executor_client = match (&cfg.executor_address, &cfg.private_key) {
        (Some(addr), Some(pk)) => {
            let mut client = ArbExecutorClient::new(
                cfg.chain_id,
                cfg.http_rpc_url.clone(),
                &cfg.broadcast_rpc_urls,
                *addr,
                pk,
                cfg.estimated_gas_units,
                cfg.max_priority_fee_wei,
                cfg.profit_bribe_bps,
                cfg.skip_preflight_sim,
            )?
            .with_extra_signers(&cfg.extra_private_keys)?
            .with_adaptive_bidding(cfg.adaptive_bidding, cfg.max_bribe_bps)
            .with_max_block_offset(cfg.max_block_offset)
            .with_state_guard(cfg.enable_state_guard)
            .with_latest_block(Arc::clone(&latest_block_number));
            if let Some(ref db) = local_revm_db {
                client = client.with_local_db(Arc::clone(db));
            }
            info!(
                executor = %addr,
                primary_signer = %client.signer_address(),
                signer_pool_size = client.signer_count(),
                broadcast_nodes = client.broadcast_node_count(),
                adaptive_bidding = cfg.adaptive_bidding,
                base_bribe_bps = cfg.profit_bribe_bps,
                max_bribe_bps = cfg.max_bribe_bps,
                max_block_offset = cfg.max_block_offset,
                max_cycle_hops = cfg.max_cycle_hops,
                pool_rediscover_secs = cfg.pool_rediscover_secs,
                intent_bribe_bps = cfg.intent_bribe_bps,
                shadow_mode = cfg.shadow_mode,
                skip_preflight_sim = cfg.skip_preflight_sim,
                local_revm = local_revm_db.is_some(),
                "ArbExecutorClient ready (multi-EOA pool + adaptive PGA + raw EIP-1559 signing)"
            );
            Some(Arc::new(client))
        }
        _ => {
            if !cfg.shadow_mode {
                warn!("SHADOW_MODE=false but ARB_EXECUTOR_ADDRESS or PRIVATE_KEY missing; falling back to shadow-only");
            }
            None
        }
    };

    // 1. 初始化基础 RPC、7x24 运维组件与链上费率（先完成轻量初始化，再启动零盲窗 WS 引导）
    let http_provider =
        ProviderBuilder::new().connect_client(build_http_rpc_client(&cfg.http_rpc_url)?);
    let token_pairs = default_base_token_pairs();
    let mut allowed_tokens = HashSet::new();
    for &(a, b) in &token_pairs {
        allowed_tokens.insert(a);
        allowed_tokens.insert(b);
    }
    let base_tokens = vec![
        base_addresses::WETH,
        base_addresses::USDC,
        base_addresses::CBBTC,
        base_addresses::AERO,
    ];

    let metrics = Arc::new(SolverMetrics::new());
    if let Some(ref bind_addr) = cfg.metrics_bind_addr {
        spawn_metrics_server(bind_addr.clone(), Arc::clone(&metrics));
    }
    let journal = match &cfg.journal_path {
        Some(path) => TradeJournal::spawn(path),
        None => TradeJournal::disabled(),
    };
    let alerts = AlertClient::spawn(
        cfg.telegram_bot_token.clone(),
        cfg.telegram_chat_id.clone(),
        cfg.alert_webhook_url.clone(),
        Duration::from_secs(60),
    );
    let in_flight_txs = Arc::new(AtomicUsize::new(0));

    let initial_gas_price = http_provider.get_gas_price().await.unwrap_or(10_000_000);
    let gas_price_wei = Arc::new(AtomicU64::new(initial_gas_price as u64));
    metrics
        .base_fee_wei
        .store(initial_gas_price as u64, Ordering::Relaxed);
    let initial_l1_fee = fetch_base_l1_data_fee_wei(&http_provider, 480)
        .await
        .unwrap_or(DEFAULT_BASE_L1_DATA_FEE_WEI);
    info!(
        l1_data_fee = %format_eth(U256::from(initial_l1_fee)),
        "Initialized Base GasPriceOracle L1 data fee"
    );
    let initial_l1_u64 = initial_l1_fee.min(u64::MAX as u128) as u64;
    let l1_data_fee_wei = Arc::new(AtomicU64::new(initial_l1_u64));
    metrics
        .l1_data_fee_wei
        .store(initial_l1_u64, Ordering::Relaxed);

    // 加载并合并运行期自动发现的毒币/含税币黑名单（重启自动继承）
    let mut auto_blacklisted_tokens = load_auto_token_blacklist();
    if !auto_blacklisted_tokens.is_empty() {
        info!(
            count = auto_blacklisted_tokens.len(),
            path = AUTO_TOKEN_BLACKLIST_PATH,
            "Loaded persisted auto-blacklisted phantom/tax tokens"
        );
    }
    let mut combined_token_blacklist = cfg.token_blacklist.clone();
    combined_token_blacklist.extend(auto_blacklisted_tokens.iter().copied());
    // 14 个核心蓝筹代币保护集合：自动隔离永不误伤核心白名单币种
    let core_protected_tokens: HashSet<Address> = token_pairs
        .iter()
        .flat_map(|&(a, b)| [a, b])
        .collect();

    let dyn_cfg = DynamicDiscoveryConfig {
        enabled: cfg.dynamic_discovery_enabled,
        lookback_blocks: cfg.dynamic_discovery_lookback_blocks,
        max_pools: cfg.dynamic_max_pools,
        extra_tokens: cfg.extra_tokens.clone(),
        token_blacklist: combined_token_blacklist,
    };

    // 2. 零盲窗冷启动：先连 WS 订阅并缓冲日志 -> 锚定单一块高并发 Multicall3 快照（含 Uniswap V4 + 动态活跃长尾池） -> 重放 >snapshot_block 日志并建图
    let (initial_store, initial_graph, initial_ws_session) = match bootstrap_ws_and_snapshot(
        &cfg.http_rpc_url,
        &cfg.ws_rpc_url,
        &token_pairs,
        &base_tokens,
        cfg.max_cycle_hops,
        &dyn_cfg,
        None,
        &gas_price_wei,
        &latest_block_number,
        &metrics,
    )
    .await
    {
        Ok(sess) => {
            let st = sess.store.clone();
            let gr = sess.graph.clone();
            latest_block_number.fetch_max(sess.snapshot_block, Ordering::Relaxed);
            metrics
                .latest_block
                .fetch_max(sess.snapshot_block, Ordering::Relaxed);
            (st, gr, Some(sess))
        }
        Err(e) => {
            warn!(
                error = %e,
                "Zero-gap WS bootstrap failed on startup; falling back to concurrent HTTP snapshot (WS loop will reconnect)"
            );
            let discovered = discover_pools_with_dynamic(&http_provider, &token_pairs, &dyn_cfg).await?;
            let (st, blk) = load_pools_snapshot_from_discovered(&http_provider, &discovered).await?;
            let gr = ArbGraph::build_multi_base_with_hops(&st, &base_tokens, cfg.max_cycle_hops);
            latest_block_number.fetch_max(blk, Ordering::Relaxed);
            metrics.latest_block.fetch_max(blk, Ordering::Relaxed);
            (st, gr, None)
        }
    };

    // 合并所有动态发现的活跃代币进入共享白名单（同时覆盖 DEX 套利与 UniswapX 意图单）
    allowed_tokens.extend(initial_store.all_tokens());
    let shared_allowed_tokens = Arc::new(RwLock::new(allowed_tokens.clone()));

    info!(
        pools = initial_store.len(),
        v4_pools = initial_store.v4_pool_ids().len(),
        tokens = allowed_tokens.len(),
        base_tokens = initial_graph.base_tokens.len(),
        cycles = initial_graph.cycles.len(),
        dynamic_discovery = dyn_cfg.enabled,
        flashblocks = cfg.flashblocks_ws_url.is_some(),
        extra_ws_feeds = cfg.extra_ws_rpc_urls.len(),
        "Built multi-base arbitrage graph (UniV2/V3/V4 + Aero + PancakeV3 + SushiV3 + Dynamic Long-Tail)"
    );

    let store = Arc::new(RwLock::new(initial_store));
    let arb_graph = Arc::new(RwLock::new(Arc::new(initial_graph)));

    // 2.5 若启动 Phase 3 有极少数 V3/V4 池因分片超时未完成 Tick 加载，立即后台温和补齐，零阻塞主循环
    {
        let pending_v3: Vec<(DexProtocol, Address, Option<B256>, i32, i32)> = {
            let guard = store.read().await;
            guard
                .all_pools()
                .filter_map(|p| match p {
                    DexPool::UniswapV3(v3) if v3.ticks_uninitialized && v3.tick_spacing > 0 => {
                        Some((
                            v3.protocol,
                            v3.address,
                            v3.v4_pool_id,
                            v3.tick_spacing,
                            v3.tick,
                        ))
                    }
                    _ => None,
                })
                .collect()
        };
        if !pending_v3.is_empty() {
            warn!(
                pending_count = pending_v3.len(),
                "[V3 TICK SELF-HEAL] Spawning background hydration for V3/V4 pools missed during startup Phase 3"
            );
            let heal_provider = http_provider.clone();
            let heal_store = Arc::clone(&store);
            tokio::spawn(async move {
                for (proto, addr, v4_id, ts, cur_tick) in pending_v3 {
                    match refresh_v3_pool_ticks(&heal_provider, proto, addr, v4_id, ts, cur_tick)
                        .await
                    {
                        Ok((fresh_ticks, bounds)) => {
                            let mut guard = heal_store.write().await;
                            if let Some(DexPool::UniswapV3(v3)) = guard.get_mut(&addr) {
                                v3.apply_refreshed_ticks_at(fresh_ticks, bounds, cur_tick);
                            }
                        }
                        Err(e) => {
                            tracing::debug!(
                                ?proto,
                                pool = %addr,
                                error = %e,
                                "[V3 TICK SELF-HEAL] Retryable tick hydration failed; will retry on swap activity"
                            );
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            });
        }
    }

    // 3.5 可选启动本地 revm HotMemDb 后台状态预热与块级 prestateTracer StateDiff 同步协程
    if let Some(ref db_arc) = local_revm_db {
        let trace_rpc = cfg
            .trace_http_rpc_url
            .clone()
            .unwrap_or_else(|| cfg.http_rpc_url.clone());
        let db_bg = Arc::clone(db_arc);
        let blk_bg = Arc::clone(&latest_block_number);
        let mut watched: HashSet<Address> = {
            let guard = store.read().await;
            guard.addresses().into_iter().collect()
        };
        watched.extend(allowed_tokens.iter().copied());
        watched.insert(base_addresses::UNISWAPX_PRIORITY_ORDER_REACTOR);
        watched.insert(base_addresses::PERMIT2);
        if let Some(exec_addr) = cfg.executor_address {
            watched.insert(exec_addr);
        }
        let hydrate_list: Vec<Address> = watched.iter().copied().collect();

        tokio::spawn(async move {
            let Ok(rpc_client) = build_http_rpc_client(&trace_rpc) else {
                warn!(rpc = %trace_rpc, "[LOCAL REVM] Invalid TRACE_HTTP_RPC; falling back to remote eth_call");
                return;
            };
            let provider = ProviderBuilder::new().connect_client(rpc_client);
            let start_blk = blk_bg.load(Ordering::Relaxed);
            // 网络拉取在锁外执行，仅在微秒级内存写入时持写锁，绝不阻塞热路径 revm 模拟
            match fetch_accounts_from_rpc(
                &provider,
                &hydrate_list,
                (start_blk > 0).then_some(start_blk),
            )
            .await
            {
                Ok(accounts) => {
                    let cnt = accounts.len();
                    let mut db_guard = db_bg.write().await;
                    for acct in accounts {
                        db_guard.insert_account(
                            acct.address,
                            acct.balance,
                            acct.nonce,
                            acct.bytecode,
                        );
                    }
                    if start_blk > 0 {
                        db_guard.set_synced_block(start_blk);
                    }
                    info!(
                        accounts = cnt,
                        block = start_blk,
                        rpc = %trace_rpc,
                        "[LOCAL REVM] Hydrated initial contract bytecodes into HotMemDb"
                    );
                }
                Err(e) => warn!(
                    error = %e,
                    "[LOCAL REVM] Initial bytecode hydration failed (will retry via StateDiff)"
                ),
            }

            let mut last_synced = start_blk;
            let mut consecutive_trace_errors = 0u32;
            let mut ticker = tokio::time::interval(Duration::from_millis(250));
            loop {
                ticker.tick().await;
                let cur_blk = blk_bg.load(Ordering::Relaxed);
                if cur_blk == 0 || cur_blk <= last_synced {
                    continue;
                }
                match fetch_block_prestate_diff(&provider, cur_blk).await {
                    Ok(trace_val) => {
                        let updated = {
                            let mut db_guard = db_bg.write().await;
                            db_guard.apply_prestate_diff(cur_blk, &trace_val, Some(&watched))
                        };
                        last_synced = cur_blk;
                        consecutive_trace_errors = 0;
                        if updated > 0 {
                            tracing::debug!(
                                block = cur_blk,
                                updated,
                                "[LOCAL REVM] Synced block prestateTracer diff"
                            );
                        }
                    }
                    Err(e) => {
                        consecutive_trace_errors += 1;
                        if consecutive_trace_errors == 1 || consecutive_trace_errors % 20 == 0 {
                            warn!(
                                block = cur_blk,
                                errors = consecutive_trace_errors,
                                error = %e,
                                "[LOCAL REVM] prestateTracer diff sync unavailable; automatically falling back to remote eth_call"
                            );
                        }
                        if consecutive_trace_errors >= 5 {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                        }
                    }
                }
            }
        });
    }
    let wallet_balance_wei: Arc<RwLock<Option<U256>>> = Arc::new(RwLock::new(None));
    let signer_addr_opt = executor_client.as_ref().map(|c| c.signer_address());
    let extra_signer_addrs: Vec<Address> = executor_client
        .as_ref()
        .map(|c| c.signer_addresses().into_iter().skip(1).collect())
        .unwrap_or_default();

    let risk_cfg = RiskConfig {
        max_daily_loss_wei: cfg.max_daily_loss_wei,
        max_gas_price_wei: cfg.max_base_fee_wei,
        pool_debounce: Duration::from_millis(cfg.pool_debounce_ms),
        ..Default::default()
    };
    let min_wallet_alert_wei = risk_cfg.min_wallet_eth_wei;

    if let Some(addr) = signer_addr_opt {
        if let Ok(bal) = http_provider.get_balance(addr).await {
            info!(wallet = %addr, balance = %format_eth(bal), "Primary hot wallet initial ETH balance");
            metrics.set_wallet_eth(bal);
            *wallet_balance_wei.write().await = Some(bal);
        }
    }
    for (i, addr) in extra_signer_addrs.iter().enumerate() {
        if let Ok(bal) = http_provider.get_balance(*addr).await {
            info!(
                signer_idx = i + 1,
                wallet = %addr,
                balance = %format_eth(bal),
                "Secondary EOA pool wallet initial ETH balance"
            );
        }
    }

    {
        let gas_price_bg = Arc::clone(&gas_price_wei);
        let l1_fee_bg = Arc::clone(&l1_data_fee_wei);
        let bal_bg = Arc::clone(&wallet_balance_wei);
        let store_bg = Arc::clone(&store);
        let metrics_bg = Arc::clone(&metrics);
        let alerts_bg = alerts.clone();
        let exec_bg = executor_client.clone();
        let shadow_mode_bg = cfg.shadow_mode;
        let auto_refill_trigger_bg = cfg.auto_gas_refill_trigger_wei;
        let aero_fee_refresh_secs = cfg.aero_fee_refresh_secs;
        let http_rpc_bg = cfg.http_rpc_url.clone();
        tokio::spawn(async move {
            let Ok(rpc_client) = build_http_rpc_client(&http_rpc_bg) else {
                return;
            };
            let provider = ProviderBuilder::new().connect_client(rpc_client);
            let mut slow_ticker = tokio::time::interval(Duration::from_secs(60));
            slow_ticker.tick().await;
            let mut aero_fee_ticker = if aero_fee_refresh_secs > 0 {
                let mut t = tokio::time::interval(Duration::from_secs(aero_fee_refresh_secs.max(5)));
                t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                t.tick().await;
                Some(t)
            } else {
                None
            };
            loop {
                tokio::select! {
                    _ = slow_ticker.tick() => {
                        match provider.get_gas_price().await {
                            Ok(gp) => {
                                gas_price_bg.store(gp as u64, Ordering::Relaxed);
                                metrics_bg.base_fee_wei.store(gp as u64, Ordering::Relaxed);
                            }
                            Err(e) => warn!(error = %e, "Gas price refresh failed"),
                        }
                        match fetch_base_l1_data_fee_wei(&provider, 480).await {
                            Ok(l1) => {
                                let l1_u64 = l1.min(u64::MAX as u128) as u64;
                                l1_fee_bg.store(l1_u64, Ordering::Relaxed);
                                metrics_bg.l1_data_fee_wei.store(l1_u64, Ordering::Relaxed);
                            }
                            Err(e) => warn!(error = %e, "Base GasPriceOracle L1 fee refresh failed"),
                        }
                        if let Some(addr) = signer_addr_opt {
                            match provider.get_balance(addr).await {
                                Ok(bal) => {
                                    metrics_bg.set_wallet_eth(bal);
                                    *bal_bg.write().await = Some(bal);

                                    // 实盘热钱包余额跌破自补充触发线时，尝试通过合约 refillOperatorGas() 解包沉淀 WETH 自动补气
                                    if !shadow_mode_bg
                                        && !auto_refill_trigger_bg.is_zero()
                                        && bal < auto_refill_trigger_bg
                                    {
                                        if let Some(ref client) = exec_bg {
                                            let cur_bf = gas_price_bg.load(Ordering::Relaxed) as u128;
                                            match client.try_refill_operator_gas(cur_bf).await {
                                                Ok(Some((tx_hash, nonce, refilled_wei))) => {
                                                    alerts_bg.notify(
                                                        "operator_gas_refilled",
                                                        AlertLevel::Info,
                                                        "Hot Wallet Gas Auto-Refilled",
                                                        format!(
                                                            "Refilled {} to {} via tx {:#x} (nonce {})",
                                                            format_eth(refilled_wei),
                                                            addr,
                                                            tx_hash,
                                                            nonce
                                                        ),
                                                    );
                                                }
                                                Ok(None) => {}
                                                Err(e) => warn!(
                                                    error = %e,
                                                    "Hot wallet auto gas refill attempt failed"
                                                ),
                                            }
                                        }
                                    }

                                    if bal < min_wallet_alert_wei {
                                        alerts_bg.notify(
                                            "low_wallet_balance",
                                            AlertLevel::Warn,
                                            "Hot Wallet Low ETH Balance",
                                            format!(
                                                "Wallet {} balance {} < floor {}",
                                                addr,
                                                format_eth(bal),
                                                format_eth(min_wallet_alert_wei)
                                            ),
                                        );
                                    }
                                }
                                Err(e) => warn!(error = %e, "Hot wallet balance refresh failed"),
                            }
                        }
                        for (i, extra_addr) in extra_signer_addrs.iter().enumerate() {
                            if let Ok(bal) = provider.get_balance(*extra_addr).await {
                                if bal < min_wallet_alert_wei {
                                    alerts_bg.notify(
                                        format!("low_extra_wallet_balance_{}", i + 1),
                                        AlertLevel::Warn,
                                        "Secondary EOA Low ETH Balance",
                                        format!(
                                            "Secondary signer #{} ({}) balance {} < floor {}",
                                            i + 1,
                                            extra_addr,
                                            format_eth(bal),
                                            format_eth(min_wallet_alert_wei)
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    // 高频刷新所有 Aerodrome Slipstream 动态费率（单次 Multicall3），仅就地更新 PoolStore，零整图深拷贝
                    _ = async {
                        match aero_fee_ticker.as_mut() {
                            Some(t) => t.tick().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let aero_cl_addrs: Vec<Address> = {
                            let guard = store_bg.read().await;
                            guard
                                .all_pools()
                                .filter_map(|p| match p {
                                    DexPool::UniswapV3(v3)
                                        if v3.protocol == DexProtocol::AerodromeSlipstream =>
                                    {
                                        Some(v3.address)
                                    }
                                    _ => None,
                                })
                                .collect()
                        };
                        if !aero_cl_addrs.is_empty() {
                            let updates = refresh_aerodrome_cl_fees(&provider, &aero_cl_addrs).await;
                            let mut changed_count = 0usize;
                            {
                                let mut guard = store_bg.write().await;
                                for (addr, new_fee) in updates {
                                    if let Some(DexPool::UniswapV3(v3)) = guard.get_mut(&addr) {
                                        if v3.fee_pips != new_fee {
                                            v3.fee_pips = new_fee;
                                            changed_count += 1;
                                        }
                                    }
                                }
                            }
                            if changed_count > 0 {
                                info!(
                                    changed = changed_count,
                                    total = aero_cl_addrs.len(),
                                    interval_secs = aero_fee_refresh_secs,
                                    "Refreshed Aerodrome Slipstream dynamic fees in PoolStore"
                                );
                            }
                        }
                    }
                }
            }
        });
    }

    // 4. 启动引擎 A：零盲窗主 WS + 可选 Base 200ms Flashblocks 流 + 可选多 WS 竞速流（共享 LogDedupCache）
    let (event_tx, mut event_rx) = mpsc::channel(512);
    let (block_flush_tx, mut block_flush_rx) = watch::channel(0u64);
    let log_dedup = LogDedupCache::new(16_384);
    {
        let ws_store = Arc::clone(&store);
        let ws_graph = Arc::clone(&arb_graph);
        let ws_allowed = Arc::clone(&shared_allowed_tokens);
        let http_rpc = cfg.http_rpc_url.clone();
        let ws_rpc = cfg.ws_rpc_url.clone();
        let pairs_clone = token_pairs.clone();
        let bases_clone = base_tokens.clone();
        let ws_dyn_cfg = dyn_cfg.clone();
        let ws_event_tx = event_tx.clone();
        let ws_flush_tx = block_flush_tx.clone();
        let ws_dedup = log_dedup.clone();
        let ws_base_fee = Arc::clone(&gas_price_wei);
        let ws_block_num = Arc::clone(&latest_block_number);
        let ws_alerts = alerts.clone();
        let ws_metrics = Arc::clone(&metrics);
        tokio::spawn(async move {
            run_ws_sync_loop(
                http_rpc,
                ws_rpc,
                pairs_clone,
                bases_clone,
                cfg.max_cycle_hops,
                cfg.pool_rediscover_secs,
                ws_dyn_cfg,
                ws_store,
                ws_graph,
                ws_allowed,
                ws_event_tx,
                ws_flush_tx,
                ws_dedup,
                ws_base_fee,
                ws_block_num,
                ws_alerts,
                ws_metrics,
                initial_ws_session,
            )
            .await;
        });
    }

    // 4.1 可选启动 Base 200ms Flashblocks WebSocket 预确认流（零等待即时冲刷 + 200ms 交易回执核销）
    let fb_receipt_notifier = cfg
        .flashblocks_ws_url
        .as_ref()
        .map(|_| FlashblockReceiptNotifier::new(2_048));
    if let (Some(fb_ws_url), Some(fb_notifier)) = (
        cfg.flashblocks_ws_url.clone(),
        fb_receipt_notifier.clone(),
    ) {
        let fb_store = Arc::clone(&store);
        let fb_event_tx = event_tx.clone();
        let fb_dedup = log_dedup.clone();
        let fb_base_fee = Arc::clone(&gas_price_wei);
        let fb_block_num = Arc::clone(&latest_block_number);
        let fb_metrics = Arc::clone(&metrics);
        tokio::spawn(async move {
            run_flashblocks_ws_loop(
                fb_ws_url,
                fb_store,
                fb_event_tx,
                fb_dedup,
                fb_notifier,
                fb_base_fee,
                fb_block_num,
                fb_metrics,
            )
            .await;
        });
    }

    // 4.2 可选启动额外冗余 WS 竞速流（EXTRA_WS_RPCS），多节点并行取最快 200ms 日志
    for extra_ws in &cfg.extra_ws_rpc_urls {
        let r_url = extra_ws.clone();
        let r_store = Arc::clone(&store);
        let r_event_tx = event_tx.clone();
        let r_flush_tx = block_flush_tx.clone();
        let r_dedup = log_dedup.clone();
        let r_base_fee = Arc::clone(&gas_price_wei);
        let r_block_num = Arc::clone(&latest_block_number);
        let r_metrics = Arc::clone(&metrics);
        tokio::spawn(async move {
            run_extra_ws_race_loop(
                r_url,
                r_store,
                r_event_tx,
                r_flush_tx,
                r_dedup,
                r_base_fee,
                r_block_num,
                r_metrics,
            )
            .await;
        });
    }

    // 5. 启动引擎 B：UniswapX Base 用户意图订单流轮询循环（自动共享动态发现的代币白名单）
    let (intent_tx, mut intent_rx) = mpsc::channel::<IntentPollBatch>(64);
    if cfg.enable_intents {
        match UniswapXClient::with_shared_allowed_tokens(
            cfg.uniswapx_api_url.clone(),
            cfg.chain_id,
            Arc::clone(&shared_allowed_tokens),
        ) {
            Ok(client) => {
                let interval_ms = cfg.intent_poll_interval_ms;
                tokio::spawn(async move {
                    run_intent_poll_loop(client, interval_ms, intent_tx).await;
                });
            }
            Err(e) => warn!(error = %e, "Failed to initialize UniswapXClient; intent engine disabled"),
        }
    }

    // 5.1 启动引擎 C（零本金原子清算）与 Telegram 双向交互指令 Bot（/status /balance /liq /refill /pause /resume）
    let remote_paused = Arc::new(AtomicBool::new(false));
    let liq_snapshot = Arc::new(RwLock::new(LiqStatusSnapshot {
        enabled: cfg.enable_liquidations,
        shadow_mode: cfg.liq_shadow_mode,
        ..Default::default()
    }));

    if cfg.enable_liquidations {
        let liq_provider = http_provider.clone();
        let liq_cfg = cfg.clone();
        let liq_store = Arc::clone(&store);
        let liq_alerts = alerts.clone();
        let liq_paused = Arc::clone(&remote_paused);
        let liq_snap = Arc::clone(&liq_snapshot);
        tokio::spawn(async move {
            crate::liquidation::run_liquidation_engine(
                liq_provider,
                liq_cfg,
                liq_store,
                liq_alerts,
                liq_paused,
                liq_snap,
            )
            .await;
        });
    }

    spawn_tg_command_bot(TgBotContext {
        provider: http_provider.clone(),
        config: cfg.clone(),
        pool_store: Arc::clone(&store),
        latest_block: Arc::clone(&latest_block_number),
        paused: Arc::clone(&remote_paused),
        liq_snapshot: Arc::clone(&liq_snapshot),
    });

    // 6. 双引擎并发主事件循环（tokio::select! 共享 PoolStore + QuoterV2 + RiskGuard + TxTracker）
    let mut shadow = ShadowTracker::new();
    let mut intent_shadow = IntentShadowTracker::new();
    let mut initial_risk_guard = RiskGuard::new(risk_cfg);
    if let Some(ref jpath) = cfg.journal_path {
        let (restored_profit, restored_gas, restored_cnt) =
            load_today_daily_pnl(jpath, current_utc_day());
        if restored_cnt > 0 {
            let already_tripped =
                initial_risk_guard.record_daily_pnl(restored_profit, restored_gas);
            let daily_loss = initial_risk_guard.daily_net_loss_wei();
            info!(
                records = restored_cnt,
                restored_profit = %format_eth(restored_profit),
                restored_gas = %format_eth(restored_gas),
                daily_net_loss = %format_eth(daily_loss),
                daily_loss_tripped = already_tripped,
                "Restored UTC daily PnL into RiskGuard from TradeJournal"
            );
            if already_tripped {
                warn!(
                    daily_net_loss = %format_eth(daily_loss),
                    max_daily_loss = %format_eth(cfg.max_daily_loss_wei),
                    "Daily loss limit ALREADY reached before restart; live trading remains halted for current UTC day"
                );
            }
        }
    }
    let risk_guard = Arc::new(Mutex::new(initial_risk_guard));
    let (pool_release_tx, mut pool_release_rx) = mpsc::unbounded_channel::<Vec<Address>>();
    let tx_tracker_tx = executor_client.as_ref().map(|client| {
        spawn_tx_tracker(
            Arc::clone(client),
            Arc::clone(&store),
            Arc::clone(&risk_guard),
            Arc::clone(&latest_block_number),
            Arc::clone(&gas_price_wei),
            Arc::clone(&in_flight_txs),
            pool_release_tx.clone(),
            fb_receipt_notifier.clone(),
            journal.clone(),
            alerts.clone(),
            Arc::clone(&metrics),
        )
    });
    let mut intent_cache = IntentOrderCache::new(Duration::from_secs(2));
    let (next_block_tx, mut next_block_rx) = mpsc::channel::<NextBlockCheckResult>(64);
    let (arb_worker_tx, mut arb_worker_rx) = mpsc::channel::<ArbWorkerMessage>(64);
    let (intent_worker_tx, mut intent_worker_rx) = mpsc::channel::<IntentWorkerMessage>(64);
    let next_block_sem = Arc::new(Semaphore::new(8));
    let verify_sem = Arc::new(Semaphore::new(4));
    let intent_sem = Arc::new(Semaphore::new(4));
    let tick_refresh_sem = Arc::new(Semaphore::new(2));
    let aero_fee_sem = Arc::new(Semaphore::new(2));
    let pool_resync_sem = Arc::new(Semaphore::new(2));
    let mut in_flight_pools: HashMap<Address, InFlightPoolLock> = HashMap::new();
    let mut tick_refresh_cooldown: HashMap<Address, Instant> = HashMap::new();
    let mut aero_fee_cooldown: HashMap<Address, Instant> = HashMap::new();
    let mut pool_resync_cooldown: HashMap<Address, Instant> = HashMap::new();
    let mut latest_seen_block: u64 = 0;

    let shutdown_signal = async {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("failed to install SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => "SIGINT",
                _ = sigterm.recv() => "SIGTERM",
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "SIGINT"
        }
    };
    tokio::pin!(shutdown_signal);

    info!("Dual-Engine Solver running (SIGINT/SIGTERM for graceful shutdown)...");
    alerts.notify(
        "solver_started",
        AlertLevel::Info,
        "🚀 Base Solver 主引擎已启动",
        format!(
            "运行模式: {}\n最低净利门槛: {}\n单日止损线: {}",
            if cfg.shadow_mode { "SHADOW（影子模式）" } else { "LIVE（实盘模式）" },
            format_eth(cfg.min_profit_wei),
            format_eth(cfg.max_daily_loss_wei)
        ),
    );

    // Telegram 每 10 分钟 DEX 搬砖汇总定时器和区间快照游标
    let mut tg_summary_tick = tokio::time::interval(Duration::from_secs(1800));
    tg_summary_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tg_summary_tick.tick().await; // 跳过 t=0 立即触发
    let mut prev_tg_verified_hits: u64 = 0;
    let mut prev_tg_nb_checked: u64 = 0;
    let mut prev_tg_nb_survived: u64 = 0;
    let mut prev_tg_survived_net_wei = U256::ZERO;
    let mut last_large_survived_tg: Option<(Instant, U256)> = None;
    // 方案 2：滞留假机会追踪器 route_key -> (上次净利, 连续同净利存活次数)
    let mut phantom_tracker: HashMap<Vec<Address>, (U256, u32)> = HashMap::new();
    const PHANTOM_MIN_NET_WEI: u64 = 200_000_000_000_000; // 0.0002 ETH 以上才判滞留毒币
    const PHANTOM_CONSECUTIVE_LIMIT: u32 = 3; // 连续 3 次 B+1 同净利没人吃即自动隔离
    const TG_LARGE_SURVIVED_NET_WEI: u64 = 500_000_000_000_000; // 0.0005 ETH
    const TG_LARGE_SURVIVED_COOLDOWN_SECS: u64 = 300; // 同类大额存活提醒至少间隔 5 分钟，杜绝毒池/重复单刷屏

    loop {
        tokio::select! {
            // ---------- 优雅停机信号（SIGINT / SIGTERM） ----------
            sig = &mut shutdown_signal => {
                warn!(signal = sig, "Received shutdown signal; stopping new submissions...");
                alerts.notify(
                    "solver_shutdown",
                    AlertLevel::Warn,
                    "Base Solver Shutting Down",
                    format!("Received {}; draining in-flight transactions", sig),
                );
                break;
            }

            // ---------- Telegram 每 10 分钟 DEX 搬砖汇总卡片 ----------
            _ = tg_summary_tick.tick() => {
                let d_verified = shadow.verified_net_hits.saturating_sub(prev_tg_verified_hits);
                let d_checked = shadow.next_block_checked.saturating_sub(prev_tg_nb_checked);
                let d_survived = shadow.next_block_survived.saturating_sub(prev_tg_nb_survived);
                let d_survived_net = shadow
                    .cumulative_survived_net_profit_wei
                    .saturating_sub(prev_tg_survived_net_wei);

                prev_tg_verified_hits = shadow.verified_net_hits;
                prev_tg_nb_checked = shadow.next_block_checked;
                prev_tg_nb_survived = shadow.next_block_survived;
                prev_tg_survived_net_wei = shadow.cumulative_survived_net_profit_wei;

                let win_rate = if d_checked > 0 {
                    format!(
                        "{}/{} ({:.1}%)",
                        d_survived,
                        d_checked,
                        (d_survived as f64 / d_checked as f64) * 100.0
                    )
                } else {
                    "0/0 (0.0%)".to_string()
                };
                let total_rate = if shadow.next_block_checked > 0 {
                    format!(
                        "{}/{} ({:.1}%)",
                        shadow.next_block_survived,
                        shadow.next_block_checked,
                        (shadow.next_block_survived as f64 / shadow.next_block_checked as f64) * 100.0
                    )
                } else {
                    "0/0 (0.0%)".to_string()
                };

                alerts.notify(
                    "dex_10m_summary",
                    AlertLevel::Info,
                    "📊 DEX 套利 30 分钟汇总",
                    format!(
                        "近 30 分钟 Quoter 核验: {} 次\n近 30 分钟 B+1 存活: {}\n近 30 分钟存活净利: {}\n累计 B+1 存活: {}\n累计存活净利: {}\n历史单笔最高存活: {}",
                        d_verified,
                        win_rate,
                        format_eth(d_survived_net),
                        total_rate,
                        format_eth(shadow.cumulative_survived_net_profit_wei),
                        format_eth(shadow.best_survived_net_profit_wei),
                    ),
                );
            }

            // ---------- 分支 A：DEX 池子价格变动 -> 同块自适应/即时冲刷排空 + 纯内存微秒求解 + 异步核验 ----------
            Some(ev) = event_rx.recv() => {
                let quiet_window = Duration::from_millis(cfg.block_drain_quiet_ms);
                let max_wait = Duration::from_millis(cfg.block_drain_max_ms);
                let drained = drain_block_event_batch(
                    ev,
                    &mut event_rx,
                    &mut block_flush_rx,
                    &mut latest_seen_block,
                    quiet_window,
                    max_wait,
                )
                .await;

                metrics
                    .events_processed
                    .fetch_add(drained.events_merged, Ordering::Relaxed);
                for _ in 0..drained.stale_dropped {
                    shadow.record_stale_drop();
                }

                let batch_pools = drained.batch_pools;
                let batch_block = drained.batch_block;
                let from_flashblock = drained.from_flashblock;
                let latest_received_at = drained.latest_received_at;

                if batch_pools.is_empty() {
                    continue;
                }

                let loop_start = Instant::now();
                let queue_ms = loop_start
                    .saturating_duration_since(latest_received_at)
                    .as_millis() as u64;

                let current_gas_price = U256::from(gas_price_wei.load(Ordering::Relaxed));
                let cur_l1_fee_wei = l1_data_fee_wei.load(Ordering::Relaxed) as u128;
                let est_gas_cost = current_gas_price * U256::from(cfg.estimated_gas_units)
                    + U256::from(cur_l1_fee_wei);

                // 2. 极速拍取轻量化只读快照并立刻释放 store/graph 读锁，避免计算及后续核验期间卡死 WS 写入；
                //    将 CPU 密集型寻优卸载至 tokio::task::spawn_blocking 线程池，零阻塞异步调度器。
                let graph_arc = Arc::clone(&*arb_graph.read().await);
                let store_snapshot = Arc::new(store.read().await.clone());
                let opt_snapshot = Arc::clone(&store_snapshot);
                let batch_pools_for_opt = batch_pools.clone();
                let (evaluated_count, v3_refresh_list, aero_cl_moved_pools, top_opps) = tokio::task::spawn_blocking(
                    move || {
                        let affected =
                            graph_arc.affected_cycles_for_pools(&batch_pools_for_opt);
                        let eval_cnt = affected.len();

                        let mut refreshes = Vec::new();
                        let mut aero_cl_moved = Vec::new();
                        for &pool_addr in &batch_pools_for_opt {
                            if let Some(DexPool::UniswapV3(v3)) = opt_snapshot.get(&pool_addr) {
                                if v3.protocol == DexProtocol::AerodromeSlipstream {
                                    aero_cl_moved.push(v3.address);
                                }
                                if v3.needs_tick_refresh() {
                                    refreshes.push((
                                        v3.protocol,
                                        v3.address,
                                        v3.v4_pool_id,
                                        v3.tick_spacing,
                                        v3.tick,
                                    ));
                                }
                            }
                        }

                        // O(1) f64 边际现货汇率快筛：淘汰全部 <= 1.0 的死环路，并按边际收益率降序仅精算 Top-64 候选，
                        // 将高波动区块下的 `opt_ms` 从 ~100ms 压降至数毫秒级别。
                        const MAX_OPTIMIZE_CANDIDATES: usize = 64;
                        let spot_table = SpotRateTable::from_store(&opt_snapshot);
                        let mut scored: Vec<(f64, _)> = affected
                            .into_iter()
                            .filter_map(|cycle| {
                                spot_table
                                    .spot_edge_ratio(cycle)
                                    .map(|ratio| (ratio, cycle))
                            })
                            .collect();
                        if scored.len() > MAX_OPTIMIZE_CANDIDATES {
                            scored.sort_by(|a, b| {
                                b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)
                            });
                            scored.truncate(MAX_OPTIMIZE_CANDIDATES);
                        }
                        let candidates: Vec<_> = scored.into_iter().map(|(_, c)| c).collect();

                        let all_opps: Vec<ArbOpportunity> = if candidates.is_empty() {
                            Vec::new()
                        } else if candidates.len() >= 16 {
                            let store_ref: &PoolStore = opt_snapshot.as_ref();
                            let workers = std::thread::available_parallelism()
                                .map(|n| n.get())
                                .unwrap_or(4)
                                .clamp(2, 8);
                            let chunk_size = candidates.len().div_ceil(workers).max(8);
                            std::thread::scope(|s| {
                                let handles: Vec<_> = candidates
                                    .chunks(chunk_size)
                                    .map(|chunk| {
                                        s.spawn(move || {
                                            chunk
                                                .iter()
                                                .filter_map(|cycle| {
                                                    optimize_cycle(store_ref, cycle, est_gas_cost)
                                                })
                                                .collect::<Vec<_>>()
                                        })
                                    })
                                    .collect();
                                handles
                                    .into_iter()
                                    .filter_map(|h| h.join().ok())
                                    .flatten()
                                    .collect()
                            })
                        } else {
                            candidates
                                .iter()
                                .filter_map(|cycle| {
                                    optimize_cycle(&opt_snapshot, cycle, est_gas_cost)
                                })
                                .collect()
                        };
                        (
                            eval_cnt,
                            refreshes,
                            aero_cl_moved,
                            select_non_overlapping_top_k(all_opps, 3),
                        )
                    },
                )
                .await
                .unwrap_or_else(|_| (0, Vec::new(), Vec::new(), Vec::new()));
                shadow.record_event(evaluated_count);
                let after_opt = Instant::now();
                let opt_ms = after_opt.saturating_duration_since(loop_start).as_millis() as u64;

                // 2.5 事件驱动即时刷新本批发生交易的 Aerodrome Slipstream 动态费率（2s 冷却 = 约 1 块，消除 15s 滞后假信号）
                if !aero_cl_moved_pools.is_empty() {
                    let now_fee = Instant::now();
                    let due_pools: Vec<Address> = aero_cl_moved_pools
                        .into_iter()
                        .filter(|addr| {
                            aero_fee_cooldown
                                .get(addr)
                                .map(|t| {
                                    now_fee.duration_since(*t)
                                        >= Duration::from_secs(AERO_FEE_EVENT_COOLDOWN_SECS)
                                })
                                .unwrap_or(true)
                        })
                        .collect();
                    if !due_pools.is_empty() {
                        // 只有真正抢到刷新许可才写冷却；抢不到留待下次事件重试，避免池子被“冷却致盲”
                        let spawned = spawn_aero_fee_refresh(
                            http_provider.clone(),
                            Arc::clone(&aero_fee_sem),
                            Arc::clone(&store),
                            due_pools.clone(),
                        );
                        if spawned {
                            for &addr in &due_pools {
                                aero_fee_cooldown.insert(addr, now_fee);
                            }
                        }
                    }
                }

                // 3. 若 V3 / Aerodrome Slipstream / Uniswap V4 价格接近或越出已加载 Tick 窗口，后台异步热补拉（带每池 30s 冷却）
                for (proto, pool_addr, v4_pool_id, tick_spacing, cur_tick) in v3_refresh_list {
                    let cooled_down = tick_refresh_cooldown
                        .get(&pool_addr)
                        .map(|t| t.elapsed() >= Duration::from_secs(V3_TICK_REFRESH_COOLDOWN_SECS))
                        .unwrap_or(true);
                    if cooled_down {
                        // 只有真正抢到刷新许可才写冷却；抢不到留待下一次事件重试，
                        // 否则信号量耗尽时池子会被冷却 30s 却从未刷新（Tick 越界即被标 Dead）
                        let spawned = spawn_v3_tick_refresh(
                            http_provider.clone(),
                            Arc::clone(&tick_refresh_sem),
                            Arc::clone(&store),
                            proto,
                            pool_addr,
                            v4_pool_id,
                            tick_spacing,
                            cur_tick,
                        );
                        if spawned {
                            tick_refresh_cooldown.insert(pool_addr, Instant::now());
                            shadow.record_tick_refresh();
                        }
                    }
                }

                // 4. 对本批筛选出的 Top-K 不冲突机会记录统计：
                //    - 实盘且命中 >=2 条不冲突机会时，合并为单笔原子 `executeBatchArb` 交易摊薄 Gas 与 L1 Data Fee；
                //    - 单条机会或 Shadow 模式走常规单路径核验/执行。
                let allow_newer_block_bypass = executor_client
                    .as_ref()
                    .is_some_and(|c| c.has_idle_signer(SignerLane::DexArb));
                let mut actionable_opps: Vec<(Vec<Address>, ArbOpportunity)> = Vec::new();
                for opp in top_opps {
                    if opp.hops.iter().any(|h| {
                        auto_blacklisted_tokens.contains(&h.token_in)
                            || auto_blacklisted_tokens.contains(&h.token_out)
                    }) {
                        continue;
                    }
                    shadow.record_opportunity(&opp, cfg.min_profit_wei, batch_block);
                    if opp.net_profit_wei >= cfg.min_profit_wei {
                        let route_key: Vec<Address> =
                            opp.hops.iter().map(|h| h.pool_address).collect();
                        if is_pool_locked_for_block(
                            &in_flight_pools,
                            &route_key,
                            batch_block,
                            allow_newer_block_bypass,
                        ) {
                            shadow.record_inflight_skip();
                            continue;
                        }
                        actionable_opps.push((route_key, opp));
                    }
                }

                let effective_shadow_mode =
                    cfg.shadow_mode || remote_paused.load(Ordering::Relaxed);
                if !effective_shadow_mode && actionable_opps.len() >= 2 {
                    if let Some(ref client) = executor_client {
                        let batch_key: Vec<Address> = actionable_opps
                            .iter()
                            .flat_map(|(k, _)| k.iter().copied())
                            .collect();
                        if is_pool_locked_for_block(
                            &in_flight_pools,
                            &batch_key,
                            batch_block,
                            allow_newer_block_bypass,
                        ) {
                            shadow.record_inflight_skip();
                        } else {
                            let trigger_pool = actionable_opps[0].1.hops[0].pool_address;
                            let opps: Vec<ArbOpportunity> =
                                actionable_opps.into_iter().map(|(_, o)| o).collect();
                            let dispatched = spawn_batch_arb_exec(
                                Arc::clone(&verify_sem),
                                arb_worker_tx.clone(),
                                tx_tracker_tx.clone(),
                                Arc::clone(&store_snapshot),
                                Arc::clone(client),
                                Arc::clone(&risk_guard),
                                Arc::clone(&wallet_balance_wei),
                                batch_key.clone(),
                                trigger_pool,
                                batch_block,
                                from_flashblock,
                                drained.events_merged,
                                latest_received_at,
                                after_opt,
                                queue_ms,
                                opt_ms,
                                current_gas_price,
                                cur_l1_fee_wei,
                                cfg.min_profit_wei,
                                opps,
                            );
                            if dispatched {
                                acquire_inflight_pools(&mut in_flight_pools, &batch_key, batch_block);
                            } else {
                                shadow.record_inflight_skip();
                            }
                        }
                        continue;
                    }
                }

                for (route_key, opp) in actionable_opps {
                    // 优先将本批真实发生价格异动的池子作为合约 stateGuard 校验锚点（同行抢跑的第一目标池）
                    let trigger_pool = opp
                        .hops
                        .iter()
                        .find(|h| batch_pools.contains(&h.pool_address))
                        .map(|h| h.pool_address)
                        .unwrap_or(opp.hops[0].pool_address);
                    let dispatched = spawn_arb_verify_and_exec(
                        http_provider.clone(),
                        Arc::clone(&verify_sem),
                        Arc::clone(&next_block_sem),
                        next_block_tx.clone(),
                        arb_worker_tx.clone(),
                        tx_tracker_tx.clone(),
                        Arc::clone(&store),
                        Arc::clone(&store_snapshot),
                        executor_client.clone(),
                        Arc::clone(&risk_guard),
                        Arc::clone(&wallet_balance_wei),
                        route_key.clone(),
                        trigger_pool,
                        batch_block,
                        from_flashblock,
                        drained.events_merged,
                        latest_received_at,
                        after_opt,
                        queue_ms,
                        opt_ms,
                        current_gas_price,
                        cur_l1_fee_wei,
                        cfg.min_profit_wei,
                        effective_shadow_mode,
                        opp,
                    );

                    if dispatched {
                        acquire_inflight_pools(&mut in_flight_pools, &route_key, batch_block);
                    } else {
                        shadow.record_inflight_skip();
                    }
                }
            }

            // ---------- 分支 B：UniswapX 用户意图单 -> 主动路由吃单 ----------
            Some(batch) = intent_rx.recv() => {
                intent_shadow.record_poll(batch.raw_count, batch.orders.len());
                let now_secs = current_unix_secs();
                if intent_cache.len() > 256 {
                    intent_cache.prune_expired(now_secs);
                }
                if batch.orders.is_empty() {
                    continue;
                }

                let now_inst = Instant::now();
                let cur_blk = latest_block_number.load(Ordering::Relaxed);
                let current_gas_price = U256::from(gas_price_wei.load(Ordering::Relaxed));
                let cur_l1_fee_wei = l1_data_fee_wei.load(Ordering::Relaxed) as u128;
                let est_gas_cost = current_gas_price * U256::from(cfg.estimated_gas_units.max(240_000))
                    + U256::from(cur_l1_fee_wei);

                for order in batch.orders {
                    let (should_eval, is_first_time) = intent_cache.should_evaluate(
                        &order.order_hash,
                        order.auction_start_block,
                        cur_blk,
                        order.deadline,
                        now_secs,
                        now_inst,
                    );
                    if !should_eval {
                        continue;
                    }
                    intent_cache.mark_evaluated(
                        order.order_hash.clone(),
                        order.deadline,
                        cur_blk,
                        now_inst,
                    );
                    if is_first_time {
                        intent_shadow.record_unique_order();
                    }

                    let plan_opt = {
                        let guard = store.read().await;
                        solve_intent_with_min_profit(
                            &guard,
                            &order,
                            cfg.max_priority_fee_wei,
                            est_gas_cost,
                            cfg.intent_bribe_bps,
                            cfg.min_profit_wei,
                        )
                    };

                    let Some(plan) = plan_opt else {
                        continue;
                    };

                    if plan.net_profit_eth_wei < cfg.min_profit_wei {
                        continue;
                    }
                    intent_shadow.record_local_hit();

                    // 与引擎 A 共享池子粒度在途锁，杜绝 DEX 套利与 UniswapX 吃单同块撞击同一池子自相残杀
                    let intent_pools: Vec<Address> =
                        plan.hops.iter().map(|h| h.pool_address).collect();
                    if has_inflight_pool(&in_flight_pools, &intent_pools) {
                        shadow.record_inflight_skip();
                        continue;
                    }

                    // 异步派发 QuoterV2 复核与合约模拟/发单，绝不阻塞 DEX WS 主事件循环
                    let dispatched = spawn_intent_verify_and_exec(
                        http_provider.clone(),
                        Arc::clone(&intent_sem),
                        intent_worker_tx.clone(),
                        tx_tracker_tx.clone(),
                        Arc::clone(&store),
                        executor_client.clone(),
                        Arc::clone(&risk_guard),
                        Arc::clone(&wallet_balance_wei),
                        Arc::clone(&latest_block_number),
                        current_gas_price,
                        cur_l1_fee_wei,
                        cfg.min_profit_wei,
                        cfg.shadow_mode || remote_paused.load(Ordering::Relaxed),
                        plan,
                    );
                    if dispatched {
                        let cur_blk_opt = (cur_blk > 0).then_some(cur_blk);
                        acquire_inflight_pools(&mut in_flight_pools, &intent_pools, cur_blk_opt);
                    } else {
                        warn!(
                            order_hash = %order.order_hash,
                            "[INTENT SKIPPED] Too many concurrent intent verifications in flight"
                        );
                    }
                }
            }

            // ---------- 分支 C：B+1 区块存活率异步复检结果 ----------
            Some(res) = next_block_rx.recv() => {
                shadow.record_next_block_check(res.survived, res.next_block_net_wei);
                if res.survived {
                    // 方案 2：检测滞留假机会（连续 3 次 B+1 同净利没人吃 => 自动隔离其中的非蓝筹长尾税币/蜜罐）
                    let mut quarantined_phantom = false;
                    if res.next_block_net_wei >= U256::from(PHANTOM_MIN_NET_WEI) {
                        let entry = phantom_tracker
                            .entry(res.route_key.clone())
                            .or_insert((res.next_block_net_wei, 0));
                        if entry.1 == 0 || is_nearly_same_profit(entry.0, res.next_block_net_wei) {
                            entry.0 = res.next_block_net_wei;
                            entry.1 = entry.1.saturating_add(1);
                        } else {
                            entry.0 = res.next_block_net_wei;
                            entry.1 = 1;
                        }
                        if entry.1 >= PHANTOM_CONSECUTIVE_LIMIT {
                            let suspects: Vec<Address> = res
                                .route_tokens
                                .iter()
                                .copied()
                                .filter(|t| {
                                    !core_protected_tokens.contains(t)
                                        && !auto_blacklisted_tokens.contains(t)
                                })
                                .collect();
                            if !suspects.is_empty() {
                                for tok in &suspects {
                                    auto_blacklisted_tokens.insert(*tok);
                                }
                                save_auto_token_blacklist(&auto_blacklisted_tokens);
                                let tok_list = suspects
                                    .iter()
                                    .map(|a| format!("{a:#x}"))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                warn!(
                                    tokens = %tok_list,
                                    stuck_net = %format_eth(res.next_block_net_wei),
                                    hits = entry.1,
                                    path = AUTO_TOKEN_BLACKLIST_PATH,
                                    "[AUTO-BLACKLIST] Phantom/tax token detected (stuck across B+1); auto-quarantined"
                                );
                                alerts.notify(
                                    format!("auto_blacklist_{}", tok_list),
                                    AlertLevel::Warn,
                                    "🛡️ 毒币/税币已自动隔离",
                                    format!(
                                        "隔离代币: {}\n滞留净利: {}\n连续存活次数: {} 次\n已落盘: {}",
                                        tok_list,
                                        format_eth(res.next_block_net_wei),
                                        entry.1,
                                        AUTO_TOKEN_BLACKLIST_PATH,
                                    ),
                                );
                                phantom_tracker.remove(&res.route_key);
                                quarantined_phantom = true;
                            }
                        }
                    }

                    info!(
                        verified_block = res.verified_block,
                        target_block = res.target_block,
                        initial_net = %format_eth(res.initial_net_wei),
                        next_block_net = %format_eth(res.next_block_net_wei),
                        ticks_crossed = res.ticks_crossed,
                        "[NEXT-BLOCK SURVIVED] Opportunity STILL profitable at B+1!"
                    );
                    if !quarantined_phantom
                        && res.next_block_net_wei >= U256::from(TG_LARGE_SURVIVED_NET_WEI)
                    {
                        let should_push = match last_large_survived_tg {
                            None => true,
                            Some((prev_at, prev_net)) => {
                                // 相同净利（多为含税/异常代币滞留单）至少冷却 15 分钟；不同机会冷却 5 分钟
                                let min_gap = if prev_net == res.next_block_net_wei {
                                    Duration::from_secs(TG_LARGE_SURVIVED_COOLDOWN_SECS * 3)
                                } else {
                                    Duration::from_secs(TG_LARGE_SURVIVED_COOLDOWN_SECS)
                                };
                                prev_at.elapsed() >= min_gap
                            }
                        };
                        if should_push {
                            last_large_survived_tg = Some((Instant::now(), res.next_block_net_wei));
                            alerts.notify(
                                "large_survived_arb",
                                AlertLevel::Info,
                                "💎 大额套利存活 (B+1)",
                                format!(
                                    "验证区块: {}\n目标区块: {}\n初始预估净利: {}\nB+1 存活净利: {}\n跨 Tick 数: {}",
                                    res.verified_block,
                                    res.target_block,
                                    format_eth(res.initial_net_wei),
                                    format_eth(res.next_block_net_wei),
                                    res.ticks_crossed,
                                ),
                            );
                        }
                    }
                } else {
                    phantom_tracker.remove(&res.route_key);
                    warn!(
                        verified_block = res.verified_block,
                        target_block = res.target_block,
                        initial_net = %format_eth(res.initial_net_wei),
                        next_block_net = %format_eth(res.next_block_net_wei),
                        ticks_crossed = res.ticks_crossed,
                        "[NEXT-BLOCK GONE] Opportunity vanished by B+1 (front-run or arb'd away)"
                    );
                }
            }

            // ---------- 分支 D：后台异步套利核验 Worker 回传结果 ----------
            Some(msg) = arb_worker_rx.recv() => {
                if msg.release_pools_now {
                    release_inflight_pools(&mut in_flight_pools, &msg.route_key);
                }
                shadow.record_quoter_latency(msg.quoter_ms, msg.total_ms);

                match msg.outcome {
                    ArbVerifyOutcome::Verified {
                        verified_block,
                        onchain_out,
                        onchain_gross,
                        onchain_net,
                        ticks_crossed,
                        hop_diffs,
                    } => {
                        let block_lag = msg
                            .event_block
                            .map(|b| verified_block.saturating_sub(b));
                        shadow.record_verified_hit(onchain_net);
                        info!(
                            event_block = ?msg.event_block,
                            verified_block,
                            block_lag = ?block_lag,
                            events_merged = msg.events_merged,
                            queue_ms = msg.queue_ms,
                            opt_ms = msg.opt_ms,
                            quoter_ms = msg.quoter_ms,
                            total_ms = msg.total_ms,
                            amount_in = %format_token_amount(msg.base_token, msg.amount_in),
                            offline_out = %format_token_amount(msg.base_token, msg.offline_out),
                            onchain_out = %format_token_amount(msg.base_token, onchain_out),
                            offline_net = %format_eth(msg.offline_net),
                            onchain_gross = %format_eth(onchain_gross),
                            onchain_net = %format_eth(onchain_net),
                            ticks_crossed,
                            hop_diffs = %hop_diffs,
                            route = %msg.route_desc,
                            "[QUOTER VERIFIED] REAL on-chain profitable arbitrage!"
                        );
                    }
                    ArbVerifyOutcome::Rejected {
                        verified_block,
                        onchain_out,
                        onchain_gross,
                        onchain_net,
                        ticks_crossed,
                        hop_diffs,
                        drifted_pools,
                    } => {
                        let block_lag = msg
                            .event_block
                            .map(|b| verified_block.saturating_sub(b));
                        warn!(
                            event_block = ?msg.event_block,
                            verified_block,
                            block_lag = ?block_lag,
                            events_merged = msg.events_merged,
                            queue_ms = msg.queue_ms,
                            opt_ms = msg.opt_ms,
                            quoter_ms = msg.quoter_ms,
                            total_ms = msg.total_ms,
                            amount_in = %format_token_amount(msg.base_token, msg.amount_in),
                            offline_out = %format_token_amount(msg.base_token, msg.offline_out),
                            onchain_out = %format_token_amount(msg.base_token, onchain_out),
                            offline_net = %format_eth(msg.offline_net),
                            onchain_gross = %format_eth(onchain_gross),
                            onchain_net = %format_eth(onchain_net),
                            ticks_crossed,
                            hop_diffs = %hop_diffs,
                            route = %msg.route_desc,
                            "[QUOTER REJECTED] Offline estimate optimistic (ticks crossed or price moved)"
                        );
                        // 若同块核验（block_lag=0）仍出现单池 >= 10bps 漂移，立刻触发单池定点自愈并输出精准字段对比
                        if block_lag == Some(0) {
                            for (pool_addr, diff_bps) in drifted_pools {
                                let cooled_down = pool_resync_cooldown
                                    .get(&pool_addr)
                                    .map(|t| {
                                        t.elapsed()
                                            >= Duration::from_secs(POOL_RESYNC_COOLDOWN_SECS)
                                    })
                                    .unwrap_or(true);
                                if cooled_down
                                    && spawn_pool_state_resync(
                                        http_provider.clone(),
                                        Arc::clone(&pool_resync_sem),
                                        Arc::clone(&store),
                                        pool_addr,
                                        diff_bps,
                                    )
                                {
                                    pool_resync_cooldown.insert(pool_addr, Instant::now());
                                }
                            }
                        }
                    }
                    ArbVerifyOutcome::Error(err) => {
                        warn!(
                            event_block = ?msg.event_block,
                            queue_ms = msg.queue_ms,
                            opt_ms = msg.opt_ms,
                            quoter_ms = msg.quoter_ms,
                            total_ms = msg.total_ms,
                            route = %msg.route_desc,
                            error = %err,
                            "[QUOTER ERROR] Failed to verify arbitrage via QuoterV2"
                        );
                    }
                }
            }

            // ---------- 分支 F：实盘交易链上终态（确认/Revert/Cancel）后释放池子在途锁 ----------
            Some(settled_pools) = pool_release_rx.recv() => {
                release_inflight_pools(&mut in_flight_pools, &settled_pools);
            }

            // ---------- 分支 E：后台异步 UniswapX 意图核验 Worker 回传结果 ----------
            Some(msg) = intent_worker_rx.recv() => {
                if msg.release_pools_now {
                    release_inflight_pools(&mut in_flight_pools, &msg.pools);
                }
                match msg.outcome {
                    IntentWorkerOutcome::Verified {
                        real_net_eth,
                        submitted,
                    } => {
                        intent_shadow.record_verified_hit(real_net_eth);
                        if submitted {
                            intent_cache.mark_submitted(msg.order_hash, msg.deadline);
                        }
                    }
                    IntentWorkerOutcome::Rejected => {
                        intent_shadow.record_rejected_hit();
                    }
                    IntentWorkerOutcome::Error => {}
                }
            }
        }
    }

    // 优雅停机排空：等待在途实盘交易完成回执追踪或卡单 Cancel 自救（最长等待 20s）
    let drain_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let remaining = in_flight_txs.load(Ordering::SeqCst);
        if remaining == 0 {
            info!("All in-flight transactions settled; exiting cleanly.");
            break;
        }
        if Instant::now() >= drain_deadline {
            warn!(
                remaining,
                "Graceful shutdown drain timed out after 20s; forcing exit"
            );
            break;
        }
        info!(remaining, "Waiting for in-flight transactions to settle...");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // 给异步 JSONL 落盘与告警队列留出极短刷盘时间
    drop(tx_tracker_tx);
    drop(journal);
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn test_pool_level_inflight_lock_blocks_single_vs_batch_overlap() {
        let mut inflight: HashMap<Address, InFlightPoolLock> = HashMap::new();
        let p_a = address!("000000000000000000000000000000000000000a");
        let p_b = address!("000000000000000000000000000000000000000b");
        let p_c = address!("000000000000000000000000000000000000000c");
        let p_d = address!("000000000000000000000000000000000000000d");

        let batch = vec![p_a, p_b, p_c, p_d];
        let single_overlap = vec![p_a, p_b];
        let single_disjoint = vec![address!("000000000000000000000000000000000000000e")];

        acquire_inflight_pools(&mut inflight, &batch, Some(100));
        assert!(has_inflight_pool(&inflight, &single_overlap));
        assert!(!has_inflight_pool(&inflight, &single_disjoint));
        // 同块（100）即使有空闲 EOA 也必须拦截防重发；严格新块（101）有空闲 EOA 时允许立刻放行
        assert!(is_pool_locked_for_block(&inflight, &single_overlap, Some(100), true));
        assert!(is_pool_locked_for_block(&inflight, &single_overlap, Some(101), false));
        assert!(!is_pool_locked_for_block(&inflight, &single_overlap, Some(101), true));

        release_inflight_pools(&mut inflight, &batch);
        assert!(!has_inflight_pool(&inflight, &single_overlap));
        assert!(inflight.is_empty());
    }

    #[tokio::test]
    async fn test_adaptive_quiet_window_merges_same_block_burst_and_exits_promptly() {
        let (tx, mut rx) = mpsc::channel::<PoolUpdateEvent>(16);
        let (_flush_tx, mut flush_rx) = watch::channel(0u64);
        let p1 = address!("00000000000000000000000000000000000000a1");
        let p2 = address!("00000000000000000000000000000000000000a2");
        let p3 = address!("00000000000000000000000000000000000000a3");

        let make_ev = |pool: Address, blk: u64| PoolUpdateEvent {
            pool_address: pool,
            protocol: DexProtocol::UniswapV3,
            block_number: Some(blk),
            tx_hash: None,
            is_reorg: false,
            flush_immediately: false,
            is_flashblock: false,
            received_at: Instant::now(),
        };

        // 模拟同一区块内 3 条日志间隔 8ms 到达（旧 2ms 固定睡眠会直接切碎成 3 个块内中间态）
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(8)).await;
            let _ = tx.send(make_ev(p2, 100)).await;
            tokio::time::sleep(Duration::from_millis(8)).await;
            let _ = tx.send(make_ev(p3, 100)).await;
            // 随后保持静默，验证不会傻等到 max_wait(120ms)
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let mut latest_seen = 0u64;
        let t0 = Instant::now();
        let drained = drain_block_event_batch(
            make_ev(p1, 100),
            &mut rx,
            &mut flush_rx,
            &mut latest_seen,
            Duration::from_millis(20),
            Duration::from_millis(120),
        )
        .await;
        let elapsed = t0.elapsed();

        assert_eq!(drained.batch_block, Some(100));
        assert_eq!(drained.events_merged, 3);
        assert_eq!(drained.batch_pools.len(), 3);
        assert!(drained.batch_pools.contains(&p1));
        assert!(drained.batch_pools.contains(&p2));
        assert!(drained.batch_pools.contains(&p3));
        // 应在 ~36ms (8+8+20ms) 完成退出，远早于 120ms 上限
        assert!(
            elapsed < Duration::from_millis(100),
            "expected prompt exit after quiet window, took {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn test_flashblock_immediate_flush_bypasses_quiet_window() {
        let (_tx, mut rx) = mpsc::channel::<PoolUpdateEvent>(16);
        let (_flush_tx, mut flush_rx) = watch::channel(0u64);
        let p1 = address!("00000000000000000000000000000000000000b1");
        let ev = PoolUpdateEvent {
            pool_address: p1,
            protocol: DexProtocol::UniswapV4,
            block_number: Some(200),
            tx_hash: None,
            is_reorg: false,
            flush_immediately: true,
            is_flashblock: true,
            received_at: Instant::now(),
        };

        let mut latest_seen = 0u64;
        let t0 = Instant::now();
        let drained = drain_block_event_batch(
            ev,
            &mut rx,
            &mut flush_rx,
            &mut latest_seen,
            Duration::from_millis(50),
            Duration::from_millis(200),
        )
        .await;
        let elapsed = t0.elapsed();

        assert_eq!(drained.batch_block, Some(200));
        assert!(drained.batch_pools.contains(&p1));
        assert!(
            elapsed < Duration::from_millis(15),
            "Flashblock immediate flush must bypass quiet_window(50ms), took {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn test_same_block_new_head_does_not_prematurely_split_logs() {
        let (tx, mut rx) = mpsc::channel::<PoolUpdateEvent>(16);
        let (flush_tx, mut flush_rx) = watch::channel(0u64);
        let p1 = address!("00000000000000000000000000000000000000c1");
        let p2 = address!("00000000000000000000000000000000000000c2");

        let make_ev = |pool: Address, blk: u64| PoolUpdateEvent {
            pool_address: pool,
            protocol: DexProtocol::UniswapV3,
            block_number: Some(blk),
            tx_hash: None,
            is_reorg: false,
            flush_immediately: false,
            is_flashblock: false,
            received_at: Instant::now(),
        };

        // 模拟 Alchemy/PublicNode WS：同块 newHeads(300) 早于第二条同块日志到达
        let _ = flush_tx.send(300);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(6)).await;
            let _ = tx.send(make_ev(p2, 300)).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let mut latest_seen = 0u64;
        let drained = drain_block_event_batch(
            make_ev(p1, 300),
            &mut rx,
            &mut flush_rx,
            &mut latest_seen,
            Duration::from_millis(18),
            Duration::from_millis(100),
        )
        .await;

        assert_eq!(drained.batch_block, Some(300));
        assert_eq!(
            drained.events_merged, 2,
            "same-block newHeads(300) must NOT split block 300 logs at 0ms"
        );
        assert!(drained.batch_pools.contains(&p1));
        assert!(drained.batch_pools.contains(&p2));

        // 若收到严格更新的块头 newHeads(301)，则必须立刻冲刷而不傻等 quiet_window
        let (_tx2, mut rx2) = mpsc::channel::<PoolUpdateEvent>(16);
        let flush_tx2 = flush_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let _ = flush_tx2.send(301);
        });
        let t0 = Instant::now();
        let drained2 = drain_block_event_batch(
            make_ev(p1, 300),
            &mut rx2,
            &mut flush_rx,
            &mut latest_seen,
            Duration::from_millis(80),
            Duration::from_millis(200),
        )
        .await;
        assert_eq!(drained2.batch_block, Some(300));
        assert!(
            t0.elapsed() < Duration::from_millis(40),
            "strictly newer block header (301 > 300) should trigger early flush"
        );
    }
}
