pub mod config;
pub mod dex;
pub mod exec;
pub mod intent;
pub mod math;
pub mod ops;
pub mod rpc;
pub mod strategy;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder};
use anyhow::Result;
use tokio::sync::{mpsc, Mutex, RwLock, Semaphore};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::{base_addresses, AppConfig};
use crate::dex::{DexPool, DexProtocol};
use crate::exec::executor::{
    ArbExecutorClient, ExecutionOutcome, DEFAULT_BASE_L1_DATA_FEE_WEI,
};
use crate::exec::risk::{current_utc_day, RiskConfig, RiskGuard, RiskRejection};
use crate::exec::tracker::{spawn_tx_tracker, TrackedTx};
use crate::intent::solver::{estimate_value_in_weth, solve_intent, IntentFillPlan};
use crate::intent::uniswapx::{
    current_unix_secs, run_intent_poll_loop, IntentOrderCache, IntentPollBatch, UniswapXClient,
};
use crate::ops::alert::{AlertClient, AlertLevel};
use crate::ops::journal::{load_today_daily_pnl, TradeJournal};
use crate::ops::metrics::{spawn_metrics_server, SolverMetrics};
use crate::rpc::build_http_rpc_client;
use crate::rpc::loader::{
    default_base_token_pairs, fetch_base_l1_data_fee_wei, load_initial_pools,
    refresh_aerodrome_cl_fees, refresh_v3_pool_ticks,
};
use crate::rpc::store::PoolStore;
use crate::rpc::subscriber::run_ws_sync_loop;
use crate::rpc::verifier::{verify_hops_onchain, verify_opportunity_onchain_at_block};
use crate::strategy::graph::ArbGraph;
use crate::strategy::optimizer::{
    format_eth, optimize_cycle, select_non_overlapping_top_k, ArbOpportunity,
};
use crate::strategy::shadow::{IntentShadowTracker, ShadowTracker};

/// V3 池子后台热补拉 Tick 最小冷却间隔（秒）
const V3_TICK_REFRESH_COOLDOWN_SECS: u64 = 30;

/// 后台异步套利核验结果
enum ArbVerifyOutcome {
    Verified {
        verified_block: u64,
        onchain_out: U256,
        onchain_gross: U256,
        onchain_net: U256,
        ticks_crossed: u32,
    },
    Rejected {
        verified_block: u64,
        onchain_out: U256,
        onchain_gross: U256,
        onchain_net: U256,
        ticks_crossed: u32,
    },
    Error(String),
}

/// 后台异步套利核验 Worker 回传消息（主循环用于释放防抖锁与更新统计）
struct ArbWorkerMessage {
    route_key: Vec<Address>,
    /// 若实盘已发单并移交 `TxTracker` 等待上链终态，则此处为 `false`（由 Tracker 终态后再释放池子在途锁）
    release_pools_now: bool,
    route_desc: String,
    event_block: Option<u64>,
    amount_in: U256,
    offline_out: U256,
    offline_net: U256,
    queue_ms: u64,
    opt_ms: u64,
    quoter_ms: u64,
    total_ms: u64,
    outcome: ArbVerifyOutcome,
}

/// 后台异步热补拉指定 V3 / Aerodrome Slipstream 池的周边 Tick 与安全边界（0 阻塞主事件循环）
fn spawn_v3_tick_refresh<P>(
    provider: P,
    semaphore: Arc<Semaphore>,
    store: Arc<RwLock<PoolStore>>,
    protocol: DexProtocol,
    pool_address: Address,
    tick_spacing: i32,
    current_tick: i32,
) where
    P: Provider + Clone + Send + Sync + 'static,
{
    let Ok(permit) = semaphore.try_acquire_owned() else {
        return;
    };

    tokio::spawn(async move {
        let _permit = permit;
        match refresh_v3_pool_ticks(&provider, protocol, pool_address, tick_spacing, current_tick)
            .await
        {
            Ok((fresh_ticks, bounds)) => {
                let tick_count = fresh_ticks.len();
                let mut guard = store.write().await;
                if let Some(DexPool::UniswapV3(v3)) = guard.get_mut(&pool_address) {
                    v3.apply_refreshed_ticks(fresh_ticks, bounds);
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
    executor_client: Option<Arc<ArbExecutorClient>>,
    risk_guard: Arc<Mutex<RiskGuard>>,
    wallet_balance_wei: Arc<RwLock<Option<U256>>>,
    route_key: Vec<Address>,
    _trigger_pool: Address,
    event_block: Option<u64>,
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
                    let guard = store.read().await;
                    client
                        .simulate_and_execute(
                            &guard,
                            &opp,
                            min_profit_wei,
                            false,
                            event_block,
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
                            }
                        }
                        info!(
                            tx = %tx_hash,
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
                        }
                    }
                    Ok(ExecutionOutcome::SimulationReverted(_)) => ArbVerifyOutcome::Rejected {
                        verified_block,
                        onchain_out: U256::ZERO,
                        onchain_gross: U256::ZERO,
                        onchain_net: U256::ZERO,
                        ticks_crossed: 0,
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
                        route_key,
                        release_pools_now,
                        route_desc,
                        event_block,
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

        // Shadow 观测通道：直接复用事件块号 B 锁定 QuoterV2 复核（省掉 1 次 get_block_number RTT）+ B+1 存活率检测
        let quoter_res = {
            let guard = store.read().await;
            verify_opportunity_onchain_at_block(&provider, Some(&guard), &opp, event_block).await
        };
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
                        let guard = store.read().await;
                        match client
                            .simulate_and_execute(
                                &guard,
                                &opp,
                                min_profit_wei,
                                shadow_mode,
                                Some(v.verified_block),
                                current_base_fee,
                                l1_data_fee_wei,
                            )
                            .await
                        {
                            Ok(ExecutionOutcome::Executed {
                                tx_hash,
                                nonce,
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
                                    }
                                }
                                info!(
                                    tx = %tx_hash,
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
                }
            }
            Ok(v) => ArbVerifyOutcome::Rejected {
                verified_block: v.verified_block,
                onchain_out: v.expected_out,
                onchain_gross: v.gross_profit_wei,
                onchain_net: v.net_profit_wei,
                ticks_crossed: v.total_ticks_crossed,
            },
            Err(e) => ArbVerifyOutcome::Error(e.to_string()),
        };

        let _ = worker_tx
            .send(ArbWorkerMessage {
                route_key,
                release_pools_now,
                route_desc,
                event_block,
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
    store: Arc<RwLock<PoolStore>>,
    executor_client: Arc<ArbExecutorClient>,
    risk_guard: Arc<Mutex<RiskGuard>>,
    wallet_balance_wei: Arc<RwLock<Option<U256>>>,
    route_key: Vec<Address>,
    _trigger_pool: Address,
    event_block: Option<u64>,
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
            let guard = store.read().await;
            executor_client
                .simulate_and_execute_batch(
                    &guard,
                    &opps,
                    min_profit_wei,
                    false,
                    event_block,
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
                    }
                }
                info!(
                    tx = %tx_hash,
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
                }
            }
            Ok(ExecutionOutcome::SimulationReverted(_)) => ArbVerifyOutcome::Rejected {
                verified_block,
                onchain_out: U256::ZERO,
                onchain_gross: U256::ZERO,
                onchain_net: U256::ZERO,
                ticks_crossed: 0,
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
                route_key,
                release_pools_now,
                route_desc,
                event_block,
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

        // 1. QuoterV2 复核意图路由的链上真实输出（扣除含 priorityFee 的完整 Gas 成本）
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
                        outcome: IntentWorkerOutcome::Error,
                    })
                    .await;
                return;
            }
        };

        let (real_surplus, real_net_eth) = verified_out;
        let mut submitted = false;

        // 2. 可选执行合约模拟 / 实盘发单
        if let Some(ref client) = executor_client {
            let intent_pools: Vec<Address> = plan.hops.iter().map(|h| h.pool_address).collect();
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
                let guard = store.read().await;
                match client
                    .simulate_and_fill_intent(
                        &guard,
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
                        max_block_number,
                        priority_fee_wei,
                        max_fee_per_gas,
                        simulated_profit_wei,
                    }) => {
                        submitted = true;
                        if let Some(ref tracker) = tx_tracker_tx {
                            let _ = tracker.try_send(TrackedTx {
                                kind: "UNISWAPX_INTENT",
                                tx_hash,
                                nonce,
                                max_block_number,
                                priority_fee_wei,
                                max_fee_per_gas,
                                expected_profit_wei: simulated_profit_wei,
                                pools: intent_pools,
                                release_pools_on_settle: false,
                                broadcast_at: Instant::now(),
                            });
                        }
                        info!(
                            tx = %tx_hash,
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
                outcome: IntentWorkerOutcome::Verified {
                    real_net_eth,
                    submitted,
                },
            })
            .await;
    });

    true
}

/// 池子粒度在途去重锁辅助函数（统一覆盖单路径与 Batch 路径，杜绝跨模式穿透）
#[inline]
fn has_inflight_pool(in_flight_pools: &HashMap<Address, usize>, pools: &[Address]) -> bool {
    pools.iter().any(|p| in_flight_pools.contains_key(p))
}

#[inline]
fn acquire_inflight_pools(in_flight_pools: &mut HashMap<Address, usize>, pools: &[Address]) {
    for &p in pools {
        *in_flight_pools.entry(p).or_insert(0) += 1;
    }
}

#[inline]
fn release_inflight_pools(in_flight_pools: &mut HashMap<Address, usize>, pools: &[Address]) {
    for &p in pools {
        if let Some(cnt) = in_flight_pools.get_mut(&p) {
            if *cnt <= 1 {
                in_flight_pools.remove(&p);
            } else {
                *cnt -= 1;
            }
        }
    }
}

/// 后台 B+1 块存活率复检结果
struct NextBlockCheckResult {
    verified_block: u64,
    target_block: u64,
    initial_net_wei: U256,
    next_block_net_wei: U256,
    ticks_crossed: u32,
    survived: bool,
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

        // Base 出块约 2 秒：先等待 1.5s 再轮询，减少无效 get_block_number RPC
        tokio::time::sleep(Duration::from_millis(1500)).await;

        let mut reached = false;
        for _ in 0..16 {
            match provider.get_block_number().await {
                Ok(latest) if latest >= target_block => {
                    reached = true;
                    break;
                }
                Ok(_) => tokio::time::sleep(Duration::from_millis(500)).await,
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

        let next_res = {
            let guard = store.read().await;
            verify_opportunity_onchain_at_block(&provider, Some(&guard), &opp, Some(target_block))
                .await
        };
        match next_res {
            Ok(v) => {
                let survived = v.net_profit_wei >= min_profit_wei;
                let _ = tx
                    .send(NextBlockCheckResult {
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
        enable_intents = cfg.enable_intents,
        min_profit = %format_eth(cfg.min_profit_wei),
        http_rpc = %cfg.http_rpc_url,
        ws_rpc = %cfg.ws_rpc_url,
        "Starting Base Dual-Engine Solver (DEX Arb + UniswapX Intents)"
    );

    // 可选初始化链上执行客户端（若配置了合约地址与热钱包私钥，即使在 Shadow Mode 下也可做真实 eth_call 预模拟）
    let executor_client = match (&cfg.executor_address, &cfg.private_key) {
        (Some(addr), Some(pk)) => {
            let client = ArbExecutorClient::new(
                cfg.chain_id,
                cfg.http_rpc_url.clone(),
                &cfg.broadcast_rpc_urls,
                *addr,
                pk,
                cfg.estimated_gas_units,
                cfg.max_priority_fee_wei,
                cfg.profit_bribe_bps,
                cfg.skip_preflight_sim,
            )?;
            info!(
                executor = %addr,
                signer = %client.signer_address(),
                broadcast_nodes = client.broadcast_node_count(),
                shadow_mode = cfg.shadow_mode,
                skip_preflight_sim = cfg.skip_preflight_sim,
                "ArbExecutorClient ready (persistent pool + raw EIP-1559 signing)"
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

    // 1. 一次性拉取白名单池子初始状态（含 V3 周边 Tick 深度）
    let http_provider =
        ProviderBuilder::new().connect_client(build_http_rpc_client(&cfg.http_rpc_url)?);
    let token_pairs = default_base_token_pairs();
    let mut allowed_tokens = HashSet::new();
    for &(a, b) in &token_pairs {
        allowed_tokens.insert(a);
        allowed_tokens.insert(b);
    }

    let initial_store = load_initial_pools(&http_provider, &token_pairs).await?;

    // 2. 构建多本位（WETH / USDC / cbBTC / AERO）2~3 跳套利路径图（自动旋转去重）
    let base_tokens = vec![
        base_addresses::WETH,
        base_addresses::USDC,
        base_addresses::CBBTC,
        base_addresses::AERO,
    ];
    let initial_graph = ArbGraph::build_multi_base(&initial_store, &base_tokens);
    info!(
        pools = initial_store.len(),
        base_tokens = initial_graph.base_tokens.len(),
        cycles = initial_graph.cycles.len(),
        "Built multi-base arbitrage graph (WETH/USDC/cbBTC/AERO, 2-hop & 3-hop)"
    );

    let store = Arc::new(RwLock::new(initial_store));
    let arb_graph = Arc::new(RwLock::new(Arc::new(initial_graph)));

    // 2.5 初始化 7x24 运维组件：Prometheus 指标、JSONL 持久化账本与外部告警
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

    // 3. 初始化实时 Base Fee（后续由 WS newHeads 每块 2s 推送刷新）、OP Stack L1 Data Fee、最新块号与热钱包余额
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
    let initial_block = http_provider.get_block_number().await.unwrap_or(0);
    let latest_block_number = Arc::new(AtomicU64::new(initial_block));
    metrics.latest_block.store(initial_block, Ordering::Relaxed);
    let wallet_balance_wei: Arc<RwLock<Option<U256>>> = Arc::new(RwLock::new(None));
    let signer_addr_opt = executor_client.as_ref().map(|c| c.signer_address());

    let risk_cfg = RiskConfig {
        max_daily_loss_wei: cfg.max_daily_loss_wei,
        ..Default::default()
    };
    let min_wallet_alert_wei = risk_cfg.min_wallet_eth_wei;

    if let Some(addr) = signer_addr_opt {
        if let Ok(bal) = http_provider.get_balance(addr).await {
            info!(wallet = %addr, balance = %format_eth(bal), "Hot wallet initial ETH balance");
            metrics.set_wallet_eth(bal);
            *wallet_balance_wei.write().await = Some(bal);
        }
    }

    {
        let gas_price_bg = Arc::clone(&gas_price_wei);
        let l1_fee_bg = Arc::clone(&l1_data_fee_wei);
        let bal_bg = Arc::clone(&wallet_balance_wei);
        let store_bg = Arc::clone(&store);
        let metrics_bg = Arc::clone(&metrics);
        let alerts_bg = alerts.clone();
        let http_rpc_bg = cfg.http_rpc_url.clone();
        tokio::spawn(async move {
            let Ok(rpc_client) = build_http_rpc_client(&http_rpc_bg) else {
                return;
            };
            let provider = ProviderBuilder::new().connect_client(rpc_client);
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            let mut tick_count: u64 = 0;
            ticker.tick().await;
            loop {
                ticker.tick().await;
                tick_count += 1;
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

                // 每 5 分钟刷新一次所有 Aerodrome Slipstream 池子的动态费率（Multicall3 批量）
                if tick_count % 5 == 0 {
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
                        let mut changed = 0usize;
                        let mut guard = store_bg.write().await;
                        for (addr, new_fee) in updates {
                            if let Some(DexPool::UniswapV3(v3)) = guard.get_mut(&addr) {
                                if v3.fee_pips != new_fee {
                                    v3.fee_pips = new_fee;
                                    changed += 1;
                                }
                            }
                        }
                        if changed > 0 {
                            info!(changed, total = aero_cl_addrs.len(), "Refreshed Aerodrome Slipstream dynamic fees");
                        }
                    }
                }
            }
        });
    }

    // 4. 启动引擎 A：WebSocket 事件驱动池子同步 + Reorg 自愈 + newHeads 实时 baseFee 追踪循环
    let (event_tx, mut event_rx) = mpsc::channel(256);
    {
        let ws_store = Arc::clone(&store);
        let ws_graph = Arc::clone(&arb_graph);
        let http_rpc = cfg.http_rpc_url.clone();
        let ws_rpc = cfg.ws_rpc_url.clone();
        let pairs_clone = token_pairs.clone();
        let bases_clone = base_tokens.clone();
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
                ws_store,
                ws_graph,
                event_tx,
                ws_base_fee,
                ws_block_num,
                ws_alerts,
                ws_metrics,
            )
            .await;
        });
    }

    // 5. 启动引擎 B：UniswapX Base 用户意图订单流轮询循环
    let (intent_tx, mut intent_rx) = mpsc::channel::<IntentPollBatch>(64);
    if cfg.enable_intents {
        match UniswapXClient::new(cfg.uniswapx_api_url.clone(), cfg.chain_id, allowed_tokens) {
            Ok(client) => {
                let interval_ms = cfg.intent_poll_interval_ms;
                tokio::spawn(async move {
                    run_intent_poll_loop(client, interval_ms, intent_tx).await;
                });
            }
            Err(e) => warn!(error = %e, "Failed to initialize UniswapXClient; intent engine disabled"),
        }
    }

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
    let mut in_flight_pools: HashMap<Address, usize> = HashMap::new();
    let mut tick_refresh_cooldown: HashMap<Address, Instant> = HashMap::new();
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
        "Base Dual-Engine Solver Started",
        format!(
            "shadow_mode={}, min_profit={}, max_daily_loss={}",
            cfg.shadow_mode,
            format_eth(cfg.min_profit_wei),
            format_eth(cfg.max_daily_loss_wei)
        ),
    );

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

            // ---------- 分支 A：DEX 池子价格变动 -> 同块合批排空 + 纯内存微秒求解 + 异步核验 ----------
            Some(ev) = event_rx.recv() => {
                metrics.events_processed.fetch_add(1, Ordering::Relaxed);
                // 1. 极短等待 2ms 排空同一网络包突发到达的同块 WS 日志并完成 apply_log，
                //    在避免「块内中间态」与压低端到端触发延迟之间取得平衡。
                tokio::time::sleep(Duration::from_millis(2)).await;

                let loop_start = Instant::now();
                let mut batch_pools: HashSet<Address> = HashSet::new();
                let mut batch_block = ev.block_number;
                let mut latest_received_at = ev.received_at;

                if let Some(ev_block) = ev.block_number {
                    if ev_block < latest_seen_block {
                        shadow.record_stale_drop();
                    } else {
                        if ev_block > latest_seen_block {
                            latest_seen_block = ev_block;
                        }
                        batch_pools.insert(ev.pool_address);
                    }
                } else {
                    batch_pools.insert(ev.pool_address);
                }

                // 排空通道中所有已就绪事件，合并受影响池子
                while let Ok(next_ev) = event_rx.try_recv() {
                    if let Some(nb) = next_ev.block_number {
                        if nb < latest_seen_block {
                            shadow.record_stale_drop();
                            continue;
                        }
                        if nb > latest_seen_block {
                            latest_seen_block = nb;
                        }
                        batch_block = Some(batch_block.map_or(nb, |cur| cur.max(nb)));
                    }
                    if next_ev.received_at > latest_received_at {
                        latest_received_at = next_ev.received_at;
                    }
                    batch_pools.insert(next_ev.pool_address);
                }

                if batch_pools.is_empty() {
                    continue;
                }

                let queue_ms = loop_start
                    .saturating_duration_since(latest_received_at)
                    .as_millis() as u64;

                let current_gas_price = U256::from(gas_price_wei.load(Ordering::Relaxed));
                let cur_l1_fee_wei = l1_data_fee_wei.load(Ordering::Relaxed) as u128;
                let est_gas_cost = current_gas_price * U256::from(cfg.estimated_gas_units)
                    + U256::from(cur_l1_fee_wei);

                // 2. 极速拍取轻量化只读快照并立刻释放 store/graph 读锁，避免计算期间卡死 WS 写入；
                //    将 CPU 密集型寻优卸载至 tokio::task::spawn_blocking 线程池，零阻塞异步调度器。
                let graph_arc = Arc::clone(&*arb_graph.read().await);
                let store_snapshot = store.read().await.clone();
                let batch_pools_for_opt = batch_pools;
                let (evaluated_count, v3_refresh_list, top_opps) = tokio::task::spawn_blocking(
                    move || {
                        let affected =
                            graph_arc.affected_cycles_for_pools(&batch_pools_for_opt);
                        let eval_cnt = affected.len();

                        let mut refreshes = Vec::new();
                        for &pool_addr in &batch_pools_for_opt {
                            if let Some(DexPool::UniswapV3(v3)) = store_snapshot.get(&pool_addr) {
                                if v3.needs_tick_refresh() {
                                    refreshes.push((
                                        v3.protocol,
                                        v3.address,
                                        v3.tick_spacing,
                                        v3.tick,
                                    ));
                                }
                            }
                        }

                        let all_opps: Vec<ArbOpportunity> = if affected.is_empty() {
                            Vec::new()
                        } else if affected.len() >= 128 {
                            let store_ref = &store_snapshot;
                            let workers = std::thread::available_parallelism()
                                .map(|n| n.get())
                                .unwrap_or(4)
                                .clamp(2, 8);
                            let chunk_size = affected.len().div_ceil(workers).max(64);
                            std::thread::scope(|s| {
                                let handles: Vec<_> = affected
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
                            affected
                                .iter()
                                .filter_map(|cycle| {
                                    optimize_cycle(&store_snapshot, cycle, est_gas_cost)
                                })
                                .collect()
                        };
                        (eval_cnt, refreshes, select_non_overlapping_top_k(all_opps, 3))
                    },
                )
                .await
                .unwrap_or_else(|_| (0, Vec::new(), Vec::new()));
                shadow.record_event(evaluated_count);
                let after_opt = Instant::now();
                let opt_ms = after_opt.saturating_duration_since(loop_start).as_millis() as u64;

                // 3. 若 V3 / Aerodrome Slipstream 价格接近或越出已加载 Tick 窗口，后台异步热补拉（带每池 30s 冷却）
                for (proto, pool_addr, tick_spacing, cur_tick) in v3_refresh_list {
                    let cooled_down = tick_refresh_cooldown
                        .get(&pool_addr)
                        .map(|t| t.elapsed() >= Duration::from_secs(V3_TICK_REFRESH_COOLDOWN_SECS))
                        .unwrap_or(true);
                    if cooled_down {
                        tick_refresh_cooldown.insert(pool_addr, Instant::now());
                        shadow.record_tick_refresh();
                        spawn_v3_tick_refresh(
                            http_provider.clone(),
                            Arc::clone(&tick_refresh_sem),
                            Arc::clone(&store),
                            proto,
                            pool_addr,
                            tick_spacing,
                            cur_tick,
                        );
                    }
                }

                // 4. 对本批筛选出的 Top-K 不冲突机会记录统计：
                //    - 实盘且命中 >=2 条不冲突机会时，合并为单笔原子 `executeBatchArb` 交易摊薄 Gas 与 L1 Data Fee；
                //    - 单条机会或 Shadow 模式走常规单路径核验/执行。
                let mut actionable_opps: Vec<(Vec<Address>, ArbOpportunity)> = Vec::new();
                for opp in top_opps {
                    shadow.record_opportunity(&opp, cfg.min_profit_wei, batch_block);
                    if opp.net_profit_wei >= cfg.min_profit_wei {
                        let route_key: Vec<Address> =
                            opp.hops.iter().map(|h| h.pool_address).collect();
                        if has_inflight_pool(&in_flight_pools, &route_key) {
                            shadow.record_inflight_skip();
                            continue;
                        }
                        actionable_opps.push((route_key, opp));
                    }
                }

                if !cfg.shadow_mode && actionable_opps.len() >= 2 {
                    if let Some(ref client) = executor_client {
                        let batch_key: Vec<Address> = actionable_opps
                            .iter()
                            .flat_map(|(k, _)| k.iter().copied())
                            .collect();
                        if has_inflight_pool(&in_flight_pools, &batch_key) {
                            shadow.record_inflight_skip();
                        } else {
                            let trigger_pool = actionable_opps[0].1.hops[0].pool_address;
                            let opps: Vec<ArbOpportunity> =
                                actionable_opps.into_iter().map(|(_, o)| o).collect();
                            let dispatched = spawn_batch_arb_exec(
                                Arc::clone(&verify_sem),
                                arb_worker_tx.clone(),
                                tx_tracker_tx.clone(),
                                Arc::clone(&store),
                                Arc::clone(client),
                                Arc::clone(&risk_guard),
                                Arc::clone(&wallet_balance_wei),
                                batch_key.clone(),
                                trigger_pool,
                                batch_block,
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
                                acquire_inflight_pools(&mut in_flight_pools, &batch_key);
                            } else {
                                shadow.record_inflight_skip();
                            }
                        }
                        continue;
                    }
                }

                for (route_key, opp) in actionable_opps {
                    let trigger_pool = opp.hops[0].pool_address;
                    let dispatched = spawn_arb_verify_and_exec(
                        http_provider.clone(),
                        Arc::clone(&verify_sem),
                        Arc::clone(&next_block_sem),
                        next_block_tx.clone(),
                        arb_worker_tx.clone(),
                        tx_tracker_tx.clone(),
                        Arc::clone(&store),
                        executor_client.clone(),
                        Arc::clone(&risk_guard),
                        Arc::clone(&wallet_balance_wei),
                        route_key.clone(),
                        trigger_pool,
                        batch_block,
                        latest_received_at,
                        after_opt,
                        queue_ms,
                        opt_ms,
                        current_gas_price,
                        cur_l1_fee_wei,
                        cfg.min_profit_wei,
                        cfg.shadow_mode,
                        opp,
                    );

                    if dispatched {
                        acquire_inflight_pools(&mut in_flight_pools, &route_key);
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
                    intent_cache.mark_evaluated(order.order_hash.clone(), order.deadline, now_inst);
                    if is_first_time {
                        intent_shadow.record_unique_order();
                    }

                    let plan_opt = {
                        let guard = store.read().await;
                        solve_intent(
                            &guard,
                            &order,
                            cfg.max_priority_fee_wei,
                            est_gas_cost,
                            cfg.profit_bribe_bps,
                        )
                    };

                    let Some(plan) = plan_opt else {
                        continue;
                    };

                    if plan.net_profit_eth_wei < cfg.min_profit_wei {
                        continue;
                    }
                    intent_shadow.record_local_hit();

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
                        cfg.shadow_mode,
                        plan,
                    );
                    if !dispatched {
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
                    info!(
                        verified_block = res.verified_block,
                        target_block = res.target_block,
                        initial_net = %format_eth(res.initial_net_wei),
                        next_block_net = %format_eth(res.next_block_net_wei),
                        ticks_crossed = res.ticks_crossed,
                        "[NEXT-BLOCK SURVIVED] Opportunity STILL profitable at B+1!"
                    );
                } else {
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
                    } => {
                        let block_lag = msg
                            .event_block
                            .map(|b| verified_block.saturating_sub(b));
                        shadow.record_verified_hit(onchain_net);
                        info!(
                            event_block = ?msg.event_block,
                            verified_block,
                            block_lag = ?block_lag,
                            queue_ms = msg.queue_ms,
                            opt_ms = msg.opt_ms,
                            quoter_ms = msg.quoter_ms,
                            total_ms = msg.total_ms,
                            amount_in = %format_eth(msg.amount_in),
                            offline_out = %format_eth(msg.offline_out),
                            onchain_out = %format_eth(onchain_out),
                            offline_net = %format_eth(msg.offline_net),
                            onchain_gross = %format_eth(onchain_gross),
                            onchain_net = %format_eth(onchain_net),
                            ticks_crossed,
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
                    } => {
                        let block_lag = msg
                            .event_block
                            .map(|b| verified_block.saturating_sub(b));
                        warn!(
                            event_block = ?msg.event_block,
                            verified_block,
                            block_lag = ?block_lag,
                            queue_ms = msg.queue_ms,
                            opt_ms = msg.opt_ms,
                            quoter_ms = msg.quoter_ms,
                            total_ms = msg.total_ms,
                            amount_in = %format_eth(msg.amount_in),
                            offline_out = %format_eth(msg.offline_out),
                            onchain_out = %format_eth(onchain_out),
                            offline_net = %format_eth(msg.offline_net),
                            onchain_gross = %format_eth(onchain_gross),
                            onchain_net = %format_eth(onchain_net),
                            ticks_crossed,
                            route = %msg.route_desc,
                            "[QUOTER REJECTED] Offline estimate optimistic (ticks crossed or price moved)"
                        );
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
        let mut inflight: HashMap<Address, usize> = HashMap::new();
        let p_a = address!("000000000000000000000000000000000000000a");
        let p_b = address!("000000000000000000000000000000000000000b");
        let p_c = address!("000000000000000000000000000000000000000c");
        let p_d = address!("000000000000000000000000000000000000000d");

        let batch = vec![p_a, p_b, p_c, p_d];
        let single_overlap = vec![p_a, p_b];
        let single_disjoint = vec![address!("000000000000000000000000000000000000000e")];

        acquire_inflight_pools(&mut inflight, &batch);
        assert!(has_inflight_pool(&inflight, &single_overlap));
        assert!(!has_inflight_pool(&inflight, &single_disjoint));

        release_inflight_pools(&mut inflight, &batch);
        assert!(!has_inflight_pool(&inflight, &single_overlap));
        assert!(inflight.is_empty());
    }
}
