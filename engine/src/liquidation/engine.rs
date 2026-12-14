use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use alloy::sol_types::{SolCall, SolEvent};
use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use crate::config::{base_addresses, AppConfig};
use crate::exec::executor::DEFAULT_BASE_L1_DATA_FEE_WEI;
use crate::liquidation::executor::{LiqExecutionOutcome, LiqExecutorClient};
use crate::liquidation::planner::{
    plan_aave_liquidation_diagnosed, plan_morpho_liquidation_diagnosed, PlanParams,
};
use crate::liquidation::store::{AaveStore, MorphoStore, AAVE_HF_ONE};
use crate::liquidation::types::{
    AaveReserveInfo, AaveUserPosition, IAaveV3DataProvider, IAaveV3Oracle, IAaveV3Pool,
    IMorphoBlue, IMorphoOracle, LendingProtocol, MorphoMarket,
};
use crate::ops::alert::{AlertClient, AlertLevel};
use crate::ops::tg_bot::LiqStatusSnapshot;
use crate::rpc::abi::IMulticall3;
use crate::rpc::store::PoolStore;
use crate::strategy::optimizer::format_eth;

/// 同一 `(protocol, borrower)` 实盘/模拟执行冷却时间（秒）
const EXEC_COOLDOWN_SECS: u64 = 15;
/// 僵尸仓位/无路由/倒挂跳过日志冷却时间（秒，5 分钟，避免刷屏）
const SKIP_COOLDOWN_SECS: u64 = 300;

/// 单次 `eth_getLogs` 分片跨度（1000 块兼容大多数 Base RPC 节点限制）
const LOG_CHUNK_BLOCKS: u64 = 1_000;

/// 并发 RPC 拉取上限（避免打爆免费节点限流，同时比串行快 10x+）
const RPC_CONCURRENCY: usize = 10;

/// 心跳日志间隔（秒）：即使行情平稳无破产单，也定期输出跟踪规模与最低健康因子
const HEARTBEAT_INTERVAL_SECS: u64 = 60;
/// Telegram 清算引擎定时汇总间隔（秒，10 分钟）
const TG_SUMMARY_INTERVAL_SECS: u64 = 1800;

/// Morpho 官方公共 GraphQL API（拉取 Base 链创世以来所有高危历史借款仓位）
const MORPHO_GRAPHQL_URL: &str = "https://api.morpho.org/graphql";

/// Aave V3 / Seamless 历史借款人本地持久化缓存路径
const AAVE_BORROWER_CACHE_PATH: &str = "./data/liq_borrowers.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedAaveBorrowers {
    aave_v3: Vec<String>,
    seamless: Vec<String>,
}

/// 引擎 C 主循环：独立异步运行，与引擎 A（DEX 套利）与引擎 B（UniswapX）共享本地 `PoolStore` 与 `AlertClient`
pub async fn run_liquidation_engine<P>(
    provider: P,
    config: AppConfig,
    pool_store: Arc<RwLock<PoolStore>>,
    alerts: AlertClient,
    paused: Arc<AtomicBool>,
    liq_snapshot: Arc<RwLock<LiqStatusSnapshot>>,
) where
    P: Provider + Clone + Send + Sync + 'static,
{
    info!(
        "[LIQ] 引擎 C 启动 | shadow={} morpho={} aave_v3={} seamless={} poll={}ms lookback={}blocks min_profit={} bribe={}bps",
        config.liq_shadow_mode,
        config.liq_enable_morpho,
        config.liq_enable_aave_v3,
        config.liq_enable_seamless,
        config.liq_poll_interval_ms,
        config.liq_lookback_blocks,
        format_eth(config.liq_min_profit_wei),
        config.liq_bribe_bps,
    );

    let executor_client = match (config.liq_executor_address, config.private_key.as_deref()) {
        (Some(addr), Some(pk)) => {
            match LiqExecutorClient::new(
                provider.clone(),
                config.chain_id,
                addr,
                pk,
                config.max_block_offset,
            ) {
                Ok(c) => {
                    info!(
                        "[LIQ] LiqExecutor 已就绪 | contract={:#x} operator={:#x}",
                        addr,
                        c.operator_address()
                    );
                    Some(c)
                }
                Err(err) => {
                    warn!("[LIQ] 初始化 LiqExecutorClient 失败（将仅做离线影子测算）: {err}");
                    None
                }
            }
        }
        _ => {
            info!("[LIQ] 未配置 LIQ_EXECUTOR_ADDRESS，进入纯离线 Shadow 测算模式（无需部署合约）");
            None
        }
    };

    let mut morpho_store = MorphoStore::default();
    let mut aave_store = AaveStore::default();
    let mut exec_cooldowns: HashMap<(LendingProtocol, Address), Instant> = HashMap::new();
    let mut skip_cooldowns: HashMap<(LendingProtocol, Address), Instant> = HashMap::new();

    // 加载本地持久化的 Aave / Seamless 历史借款人（重启不丢老仓位）
    let cached_count = load_aave_borrower_cache(&mut aave_store);
    if cached_count > 0 {
        info!(
            "[LIQ] 已从 {} 恢复 {} 个历史 Aave/Seamless 借款人",
            AAVE_BORROWER_CACHE_PATH, cached_count
        );
    }

    // 1. 冷启动：发现活跃借贷市场与借款人（Morpho GraphQL 历史高危 + 链上最近事件）
    let mut last_scanned_block = match provider.get_block_number().await {
        Ok(b) => b,
        Err(err) => {
            warn!("[LIQ] 获取当前区块号失败，退出清算引擎: {err}");
            return;
        }
    };
    let from_block = last_scanned_block.saturating_sub(config.liq_lookback_blocks);
    info!(
        "[LIQ] 开始冷启动扫描历史借款事件 | blocks={}..={}",
        from_block, last_scanned_block
    );

    if config.liq_enable_morpho {
        bootstrap_morpho(&provider, &mut morpho_store, from_block, last_scanned_block).await;
    }
    if config.liq_enable_aave_v3 {
        bootstrap_aave_protocol(
            &provider,
            &mut aave_store,
            LendingProtocol::AaveV3,
            base_addresses::AAVE_V3_POOL,
            base_addresses::AAVE_V3_ORACLE,
            base_addresses::AAVE_V3_DATA_PROVIDER,
            from_block,
            last_scanned_block,
        )
        .await;
    }
    if config.liq_enable_seamless {
        bootstrap_aave_protocol(
            &provider,
            &mut aave_store,
            LendingProtocol::Seamless,
            base_addresses::SEAMLESS_POOL,
            base_addresses::SEAMLESS_ORACLE,
            base_addresses::SEAMLESS_DATA_PROVIDER,
            from_block,
            last_scanned_block,
        )
        .await;
    }
    save_aave_borrower_cache(&aave_store);

    let total_aave_borrowers = aave_store
        .tracked_borrowers
        .values()
        .map(|s| s.len())
        .sum::<usize>();
    info!(
        "[LIQ] 冷启动完成 | morpho_markets={} morpho_positions={} aave_borrowers={} aave_positions={}",
        morpho_store.markets.len(),
        morpho_store.positions.len(),
        total_aave_borrowers,
        aave_store.positions.len(),
    );
    alerts.notify(
        "liq_startup",
        AlertLevel::Info,
        "⚡ 清算引擎 C 已启动",
        format!(
            "运行模式: {}\nMorpho Blue: {} 市场 / {} 仓位\nAave + Seamless: {} 借款人 / {} 活跃仓位\n最低净利门槛: {}\n竞价比例: {}%",
            if config.liq_shadow_mode { "SHADOW（影子模式）" } else { "LIVE（实盘模式）" },
            morpho_store.markets.len(),
            morpho_store.positions.len(),
            total_aave_borrowers,
            aave_store.positions.len(),
            format_eth(config.liq_min_profit_wei),
            config.liq_bribe_bps / 100,
        ),
    );

    // 2. 周期增量同步 + 同行清算雷达 + 预言机刷新 + 破产仓位扫描 + 变现寻优与执行
    let poll_interval = Duration::from_millis(config.liq_poll_interval_ms);
    let mut tick_count: u64 = 0;
    let mut last_heartbeat = Instant::now();
    let mut last_tg_summary = Instant::now();
    let mut last_saved_aave_borrowers = aave_store
        .tracked_borrowers
        .values()
        .map(|s| s.len())
        .sum::<usize>();

    loop {
        tokio::time::sleep(poll_interval).await;
        tick_count = tick_count.wrapping_add(1);

        let Ok(head_block) = provider.get_block_number().await else {
            continue;
        };

        // 同块跳过重复轮询：Base 出块间隔 2s，区块未推进时不重复打预言机与日志 RPC
        if head_block <= last_scanned_block {
            continue;
        }

        // 增量拉取新块借贷事件 + 同行清算成交雷达
        let scan_from = last_scanned_block + 1;
        if config.liq_enable_morpho {
            sync_morpho_events(&provider, &mut morpho_store, scan_from, head_block, &alerts).await;
        }
        if config.liq_enable_aave_v3 {
            sync_aave_events(
                &provider,
                &mut aave_store,
                LendingProtocol::AaveV3,
                base_addresses::AAVE_V3_POOL,
                scan_from,
                head_block,
                &alerts,
            )
            .await;
        }
        if config.liq_enable_seamless {
            sync_aave_events(
                &provider,
                &mut aave_store,
                LendingProtocol::Seamless,
                base_addresses::SEAMLESS_POOL,
                scan_from,
                head_block,
                &alerts,
            )
            .await;
        }
        last_scanned_block = head_block;

        let cur_aave_borrowers = aave_store
            .tracked_borrowers
            .values()
            .map(|s| s.len())
            .sum::<usize>();
        if cur_aave_borrowers > last_saved_aave_borrowers {
            save_aave_borrower_cache(&aave_store);
            last_saved_aave_borrowers = cur_aave_borrowers;
        }

        // 刷新 Morpho 预言机价格 & 市场总债务（每轮刷价格，每 10 轮刷市场复利）
        if config.liq_enable_morpho {
            refresh_morpho_oracles(&provider, &mut morpho_store, tick_count % 10 == 0).await;
        }
        // 刷新 Aave / Seamless 高危用户 HF（每轮刷高危，每 30 轮全量巡检）
        if config.liq_enable_aave_v3 {
            refresh_aave_positions(
                &provider,
                &mut aave_store,
                LendingProtocol::AaveV3,
                base_addresses::AAVE_V3_POOL,
                base_addresses::AAVE_V3_ORACLE,
                base_addresses::AAVE_V3_DATA_PROVIDER,
                tick_count % 30 == 0,
            )
            .await;
        }
        if config.liq_enable_seamless {
            refresh_aave_positions(
                &provider,
                &mut aave_store,
                LendingProtocol::Seamless,
                base_addresses::SEAMLESS_POOL,
                base_addresses::SEAMLESS_ORACLE,
                base_addresses::SEAMLESS_DATA_PROVIDER,
                tick_count % 30 == 0,
            )
            .await;
        }

        let morpho_liqs = if config.liq_enable_morpho {
            morpho_store.find_all_liquidatable()
        } else {
            Vec::new()
        };
        let aave_liqs = aave_store.find_liquidatable();

        let min_hf_str = aave_store
            .positions
            .values()
            .map(|p| p.health_factor)
            .min()
            .map(|hf| {
                let scaled: u128 = (hf / U256::from(1_000_000_000_000_000u64))
                    .try_into()
                    .unwrap_or(999_999);
                format!("{:.4}", scaled as f64 / 1000.0)
            })
            .unwrap_or_else(|| "N/A".to_string());
        let critical_aave = aave_store.critical_borrowers(LendingProtocol::AaveV3).len()
            + aave_store.critical_borrowers(LendingProtocol::Seamless).len();

        // 实时刷新 Telegram `/liq` 指令共享快照
        {
            let mut snap = liq_snapshot.write().await;
            snap.enabled = true;
            snap.shadow_mode = config.liq_shadow_mode;
            snap.head_block = head_block;
            snap.morpho_markets = morpho_store.markets.len();
            snap.morpho_positions = morpho_store.positions.len();
            snap.morpho_liq = morpho_liqs.len();
            snap.aave_positions = aave_store.positions.len();
            snap.aave_critical = critical_aave;
            snap.aave_liq = aave_liqs.len();
            snap.min_hf_str = min_hf_str.clone();
        }

        // 每 60 秒输出一次心跳
        if last_heartbeat.elapsed() >= Duration::from_secs(HEARTBEAT_INTERVAL_SECS) {
            info!(
                "[LIQ][HEARTBEAT] block={} morpho_markets={} morpho_pos={} morpho_liq={} | aave_pos={} aave_critical={} aave_liq={} min_hf={}",
                head_block,
                morpho_store.markets.len(),
                morpho_store.positions.len(),
                morpho_liqs.len(),
                aave_store.positions.len(),
                critical_aave,
                aave_liqs.len(),
                min_hf_str,
            );
            last_heartbeat = Instant::now();
        }

        // 每 10 分钟向 Telegram 推送一次清算引擎运行汇总卡片
        if last_tg_summary.elapsed() >= Duration::from_secs(TG_SUMMARY_INTERVAL_SECS) {
            alerts.notify(
                "liq_10m_summary",
                AlertLevel::Info,
                "📊 清算引擎 30 分钟汇总",
                format!(
                    "当前区块: {}\nMorpho Blue: {} 市场 / {} 仓位 (可清算 {})\nAave + Seamless: {} 活跃 / {} 高危 (可清算 {})\n全库最低健康因子: {}",
                    head_block,
                    morpho_store.markets.len(),
                    morpho_store.positions.len(),
                    morpho_liqs.len(),
                    aave_store.positions.len(),
                    critical_aave,
                    aave_liqs.len(),
                    min_hf_str,
                ),
            );
            last_tg_summary = Instant::now();
        }

        if morpho_liqs.is_empty() && aave_liqs.is_empty() {
            continue;
        }

        let base_fee_wei = provider.get_gas_price().await.unwrap_or(5_000_000);
        let plan_params = PlanParams {
            base_fee_wei,
            l1_data_fee_wei: DEFAULT_BASE_L1_DATA_FEE_WEI,
            estimated_gas_units: config.liq_estimated_gas_units,
            max_priority_fee_wei: config.max_priority_fee_wei,
            liq_bribe_bps: config.liq_bribe_bps,
            min_profit_wei: config.liq_min_profit_wei,
        };

        // 3. O(log N) 筛选可清算仓位 -> 复用 PoolStore 计算最优变现路由（未通过则打印 [LIQ][SKIP] 诊断原因）
        let mut candidate_plans = Vec::new();
        {
            let store_guard = pool_store.read().await;
            for (market, pos) in morpho_liqs {
                if is_on_cooldown(
                    &exec_cooldowns,
                    LendingProtocol::MorphoBlue,
                    pos.borrower,
                    EXEC_COOLDOWN_SECS,
                ) || is_on_cooldown(
                    &skip_cooldowns,
                    LendingProtocol::MorphoBlue,
                    pos.borrower,
                    SKIP_COOLDOWN_SECS,
                ) {
                    continue;
                }
                match plan_morpho_liquidation_diagnosed(&store_guard, &market, &pos, plan_params) {
                    Ok(plan) => candidate_plans.push(plan),
                    Err(reason) => {
                        skip_cooldowns
                            .insert((LendingProtocol::MorphoBlue, pos.borrower), Instant::now());
                        info!(
                            "[LIQ][SKIP] proto=MorphoBlue borrower={:#x} col={:#x} debt={:#x} reason={}",
                            pos.borrower, market.collateral_token, market.loan_token, reason
                        );
                    }
                }
            }
            for user in aave_liqs {
                if is_on_cooldown(
                    &exec_cooldowns,
                    user.protocol,
                    user.borrower,
                    EXEC_COOLDOWN_SECS,
                ) || is_on_cooldown(
                    &skip_cooldowns,
                    user.protocol,
                    user.borrower,
                    SKIP_COOLDOWN_SECS,
                ) {
                    continue;
                }
                match plan_aave_liquidation_diagnosed(&store_guard, &aave_store, &user, plan_params)
                {
                    Ok(plan) => candidate_plans.push(plan),
                    Err(reason) => {
                        skip_cooldowns.insert((user.protocol, user.borrower), Instant::now());
                        info!(
                            "[LIQ][SKIP] proto={} borrower={:#x} hf={} reason={}",
                            user.protocol, user.borrower, user.health_factor, reason
                        );
                    }
                }
            }
        }

        if candidate_plans.is_empty() {
            continue;
        }

        // 按预估净利润降序优先执行最肥的清算单
        candidate_plans.sort_by(|a, b| b.net_profit_eth_wei.cmp(&a.net_profit_eth_wei));

        for plan in candidate_plans.into_iter().take(3) {
            exec_cooldowns.insert((plan.protocol, plan.borrower), Instant::now());

            info!(
                "[LIQ] 发现可盈利清算 | proto={} borrower={:#x} col={:#x} debt={:#x} cover={} hops={} est_net={}",
                plan.protocol,
                plan.borrower,
                plan.collateral_token,
                plan.debt_token,
                plan.debt_to_cover,
                plan.hops.len(),
                format_eth(plan.net_profit_eth_wei),
            );
            alerts.notify(
                format!("liq_opp_{}_{:#x}", plan.protocol, plan.borrower),
                AlertLevel::Info,
                format!("💰 发现可盈利清算 · {}", plan.protocol),
                format!(
                    "预估净利润: {}\n清算偿还量: {}\nDEX 变现跳数: {} 跳\n借款人: {:#x}\n抵押品: {:#x}\n债务币: {:#x}",
                    format_eth(plan.net_profit_eth_wei),
                    plan.debt_to_cover,
                    plan.hops.len(),
                    plan.borrower,
                    plan.collateral_token,
                    plan.debt_token,
                ),
            );

            if let Some(ref client) = executor_client {
                let effective_shadow = config.liq_shadow_mode || paused.load(Ordering::Relaxed);
                let store_guard = pool_store.read().await;
                match client
                    .simulate_and_execute(
                        &store_guard,
                        &plan,
                        head_block,
                        base_fee_wei,
                        config.liq_estimated_gas_units.saturating_add(120_000),
                        effective_shadow,
                    )
                    .await
                {
                    Ok(LiqExecutionOutcome::Submitted { tx_hash, .. }) => {
                        info!("[LIQ] 清算交易已上链广播: {:#x}", tx_hash);
                        alerts.notify(
                            format!("liq_tx_{:#x}", tx_hash),
                            AlertLevel::Info,
                            format!("🚀 清算实盘交易已广播 · {}", plan.protocol),
                            format!(
                                "预估净利润: {}\n借款人: {:#x}\n交易详情: https://basescan.org/tx/{:#x}",
                                format_eth(plan.net_profit_eth_wei),
                                plan.borrower,
                                tx_hash,
                            ),
                        );
                    }
                    Ok(LiqExecutionOutcome::SimulatedOnly { .. }) => {}
                    Ok(LiqExecutionOutcome::SimReverted { reason }) => {
                        debug!(
                            "[LIQ] eth_call 预模拟回退 | proto={} borrower={:#x} reason={}",
                            plan.protocol, plan.borrower, reason
                        );
                    }
                    Err(err) => {
                        warn!("[LIQ] 执行清算异常: {err}");
                        alerts.notify(
                            format!("liq_err_{}", plan.protocol),
                            AlertLevel::Warn,
                            format!("⚠️ 清算执行异常 · {}", plan.protocol),
                            format!("借款人: {:#x}\n错误原因: {}", plan.borrower, err),
                        );
                    }
                }
            }
        }
    }
}

fn is_on_cooldown(
    cooldowns: &HashMap<(LendingProtocol, Address), Instant>,
    proto: LendingProtocol,
    borrower: Address,
    secs: u64,
) -> bool {
    cooldowns
        .get(&(proto, borrower))
        .map(|t| t.elapsed() < Duration::from_secs(secs))
        .unwrap_or(false)
}

fn build_block_chunks(from_block: u64, to_block: u64) -> Vec<(u64, u64)> {
    let mut chunks = Vec::new();
    let mut cursor = from_block;
    while cursor <= to_block {
        let end = (cursor + LOG_CHUNK_BLOCKS - 1).min(to_block);
        chunks.push((cursor, end));
        cursor = end + 1;
    }
    chunks
}

/// 从本地持久化文件恢复历史 Aave V3 / Seamless 借款人
fn load_aave_borrower_cache(store: &mut AaveStore) -> usize {
    let Ok(content) = std::fs::read_to_string(AAVE_BORROWER_CACHE_PATH) else {
        return 0;
    };
    let Ok(parsed) = serde_json::from_str::<PersistedAaveBorrowers>(&content) else {
        return 0;
    };
    let mut count = 0usize;
    for s in parsed.aave_v3 {
        if let Ok(addr) = Address::from_str(&s) {
            store.register_borrower(LendingProtocol::AaveV3, addr);
            count += 1;
        }
    }
    for s in parsed.seamless {
        if let Ok(addr) = Address::from_str(&s) {
            store.register_borrower(LendingProtocol::Seamless, addr);
            count += 1;
        }
    }
    count
}

/// 将已发现的 Aave V3 / Seamless 借款人持久化到本地 JSON（重启不丢老仓位）
fn save_aave_borrower_cache(store: &AaveStore) {
    let payload = PersistedAaveBorrowers {
        aave_v3: store
            .tracked_borrowers
            .get(&LendingProtocol::AaveV3)
            .map(|s| s.iter().map(|a| format!("{a:#x}")).collect())
            .unwrap_or_default(),
        seamless: store
            .tracked_borrowers
            .get(&LendingProtocol::Seamless)
            .map(|s| s.iter().map(|a| format!("{a:#x}")).collect())
            .unwrap_or_default(),
    };
    if let Some(parent) = Path::new(AAVE_BORROWER_CACHE_PATH).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string(&payload) {
        let _ = std::fs::write(AAVE_BORROWER_CACHE_PATH, json);
    }
}

/// 通过 Morpho 官方 GraphQL API 拉取 Base 全网历史高危借款仓位（0.85 <= healthFactor <= 1.35，排除 0 抵押死账）
async fn fetch_morpho_graphql_high_risk_pairs() -> Vec<(B256, Address)> {
    let query_body = serde_json::json!({
        "query": "{ marketPositions(first: 500, orderBy: HealthFactor, orderDirection: Asc, where: { chainId_in: [8453], borrowShares_gte: 1, healthFactor_gte: 0.85, healthFactor_lte: 1.35 }) { items { market { marketId } user { address } } } }"
    })
    .to_string();

    let Ok(client) = reqwest::Client::builder()
        .http1_only()
        .tls_version_max(reqwest::tls::Version::TLS_1_2)
        .local_address(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
        .timeout(Duration::from_secs(12))
        .build()
    else {
        return Vec::new();
    };

    let resp = match client
        .post(MORPHO_GRAPHQL_URL)
        .header("content-type", "application/json")
        .body(query_body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            warn!("[LIQ] Morpho GraphQL 历史高危仓位拉取失败（回退至纯链上扫描）: {err}");
            return Vec::new();
        }
    };

    let Ok(text) = resp.text().await else {
        return Vec::new();
    };
    let Ok(body) = serde_json::from_str::<serde_json::Value>(&text) else {
        warn!("[LIQ] Morpho GraphQL 返回非 JSON 响应");
        return Vec::new();
    };
    if let Some(errs) = body.get("errors") {
        warn!("[LIQ] Morpho GraphQL 查询返回错误: {}", errs);
    }

    let mut pairs = Vec::new();
    if let Some(items) = body
        .pointer("/data/marketPositions/items")
        .and_then(|v| v.as_array())
    {
        for item in items {
            let Some(mk) = item.pointer("/market/marketId").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(u) = item.pointer("/user/address").and_then(|v| v.as_str()) else {
                continue;
            };
            if let (Ok(mid), Ok(addr)) = (B256::from_str(mk), Address::from_str(u)) {
                pairs.push((mid, addr));
            }
        }
    }
    info!(
        "[LIQ] Morpho GraphQL 成功导入 {} 个 Base 全网历史高危借款仓位（0.85 <= HF <= 1.35）",
        pairs.len()
    );
    pairs
}

async fn bootstrap_morpho<P: Provider + Clone>(
    provider: &P,
    store: &mut MorphoStore,
    from_block: u64,
    to_block: u64,
) {
    let mut discovered_pairs: HashSet<(B256, Address)> = HashSet::new();

    // 1) 先通过 Morpho 官方 GraphQL 拉取全网历史高危老仓位
    for pair in fetch_morpho_graphql_high_risk_pairs().await {
        discovered_pairs.insert(pair);
    }

    // 2) 再叠加最近区块的链上 Borrow 日志（捕捉 GraphQL 尚未索引的极新仓位）
    let chunks = build_block_chunks(from_block, to_block);
    let mut log_errors = 0usize;

    let chunk_results: Vec<_> = stream::iter(chunks)
        .map(|(start, end)| {
            let p = provider.clone();
            async move {
                let filter = Filter::new()
                    .address(base_addresses::MORPHO_BLUE)
                    .event_signature(IMorphoBlue::Borrow::SIGNATURE_HASH)
                    .from_block(start)
                    .to_block(end);
                p.get_logs(&filter).await
            }
        })
        .buffer_unordered(RPC_CONCURRENCY)
        .collect()
        .await;

    for res in chunk_results {
        match res {
            Ok(logs) => {
                for log in logs {
                    if let Ok(ev) = log.log_decode::<IMorphoBlue::Borrow>() {
                        discovered_pairs.insert((ev.inner.id, ev.inner.onBehalf));
                    }
                }
            }
            Err(err) => {
                log_errors += 1;
                if log_errors <= 2 {
                    warn!("[LIQ] Morpho eth_getLogs 分片失败（可调小 LIQ_LOOKBACK_BLOCKS）: {err}");
                }
            }
        }
    }

    let market_ids: Vec<B256> = discovered_pairs
        .iter()
        .map(|(id, _)| *id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    // 并发拉取市场参数与初始预言机价格
    let markets: Vec<Option<MorphoMarket>> = stream::iter(market_ids)
        .map(|mid| {
            let p = provider.clone();
            async move {
                let morpho = IMorphoBlue::new(base_addresses::MORPHO_BLUE, p.clone());
                let mp = morpho.idToMarketParams(mid).call().await.ok()?;
                if mp.oracle == Address::ZERO || mp.lltv.is_zero() {
                    return None;
                }
                let m_state = morpho.market(mid).call().await.ok()?;
                let oracle = IMorphoOracle::new(mp.oracle, p);
                let price = oracle.price().call().await.unwrap_or(U256::ZERO);
                Some(MorphoMarket {
                    id: mid,
                    loan_token: mp.loanToken,
                    collateral_token: mp.collateralToken,
                    oracle: mp.oracle,
                    irm: mp.irm,
                    lltv: mp.lltv,
                    total_borrow_assets: m_state.totalBorrowAssets,
                    total_borrow_shares: m_state.totalBorrowShares,
                    last_update: m_state.lastUpdate,
                    oracle_price_e36: price,
                })
            }
        })
        .buffer_unordered(RPC_CONCURRENCY)
        .collect()
        .await;

    for m in markets.into_iter().flatten() {
        store.upsert_market(m);
    }

    // 并发拉取活跃借款仓位
    let valid_pairs: Vec<(B256, Address)> = discovered_pairs
        .into_iter()
        .filter(|(mid, _)| store.markets.contains_key(mid))
        .collect();

    let pos_results: Vec<_> = stream::iter(valid_pairs)
        .map(|(mid, borrower)| {
            let p = provider.clone();
            async move {
                let morpho = IMorphoBlue::new(base_addresses::MORPHO_BLUE, p);
                let pos = morpho.position(mid, borrower).call().await.ok()?;
                Some((mid, borrower, pos.borrowShares, pos.collateral))
            }
        })
        .buffer_unordered(RPC_CONCURRENCY)
        .collect()
        .await;

    for (mid, borrower, borrow_shares, collateral) in pos_results.into_iter().flatten() {
        store.upsert_position(mid, borrower, borrow_shares, collateral);
    }
}

async fn sync_morpho_events<P: Provider + Clone>(
    provider: &P,
    store: &mut MorphoStore,
    from_block: u64,
    to_block: u64,
    alerts: &AlertClient,
) {
    let filter = Filter::new()
        .address(base_addresses::MORPHO_BLUE)
        .from_block(from_block)
        .to_block(to_block);
    let Ok(logs) = provider.get_logs(&filter).await else {
        return;
    };

    let mut dirty_positions: HashSet<(B256, Address)> = HashSet::new();
    for log in logs {
        if let Ok(ev) = log.log_decode::<IMorphoBlue::Borrow>() {
            dirty_positions.insert((ev.inner.id, ev.inner.onBehalf));
        } else if let Ok(ev) = log.log_decode::<IMorphoBlue::Repay>() {
            dirty_positions.insert((ev.inner.id, ev.inner.onBehalf));
        } else if let Ok(ev) = log.log_decode::<IMorphoBlue::SupplyCollateral>() {
            dirty_positions.insert((ev.inner.id, ev.inner.onBehalf));
        } else if let Ok(ev) = log.log_decode::<IMorphoBlue::WithdrawCollateral>() {
            dirty_positions.insert((ev.inner.id, ev.inner.onBehalf));
        } else if let Ok(ev) = log.log_decode::<IMorphoBlue::Liquidate>() {
            let in_store = store.positions.contains_key(&(ev.inner.id, ev.inner.borrower));
            info!(
                "[LIQ][COMPETITOR] MorphoBlue 链上发生清算 | block={:?} market={:#x} borrower={:#x} caller={:#x} repaid={} seized={} in_our_store={}",
                log.block_number,
                ev.inner.id,
                ev.inner.borrower,
                ev.inner.caller,
                ev.inner.repaidAssets,
                ev.inner.seizedAssets,
                in_store,
            );
            alerts.notify(
                format!("liq_comp_morpho_{:#x}", ev.inner.borrower),
                AlertLevel::Info,
                "📡 同行清算雷达 · MorphoBlue",
                format!(
                    "覆盖状态: {}\n区块号: {}\n借款人: {:#x}\n清算人: {:#x}\n偿还资产: {}\n扣押抵押: {}",
                    if in_store { "✅ 已在监控库" } else { "❌ 未覆盖" },
                    log.block_number.map(|b| b.to_string()).unwrap_or_else(|| "-".into()),
                    ev.inner.borrower,
                    ev.inner.caller,
                    ev.inner.repaidAssets,
                    ev.inner.seizedAssets,
                ),
            );
            dirty_positions.insert((ev.inner.id, ev.inner.borrower));
        }
    }

    if dirty_positions.is_empty() {
        return;
    }
    let morpho = IMorphoBlue::new(base_addresses::MORPHO_BLUE, provider.clone());
    for (mid, borrower) in dirty_positions {
        if !store.markets.contains_key(&mid) {
            if let Ok(mp) = morpho.idToMarketParams(mid).call().await {
                if mp.oracle != Address::ZERO && !mp.lltv.is_zero() {
                    if let Ok(m_state) = morpho.market(mid).call().await {
                        let oracle = IMorphoOracle::new(mp.oracle, provider.clone());
                        let price = oracle.price().call().await.unwrap_or(U256::ZERO);
                        store.upsert_market(MorphoMarket {
                            id: mid,
                            loan_token: mp.loanToken,
                            collateral_token: mp.collateralToken,
                            oracle: mp.oracle,
                            irm: mp.irm,
                            lltv: mp.lltv,
                            total_borrow_assets: m_state.totalBorrowAssets,
                            total_borrow_shares: m_state.totalBorrowShares,
                            last_update: m_state.lastUpdate,
                            oracle_price_e36: price,
                        });
                    }
                }
            }
        }
        if let Ok(pos) = morpho.position(mid, borrower).call().await {
            store.upsert_position(mid, borrower, pos.borrowShares, pos.collateral);
        }
    }
}

/// 通过 Multicall3 单次 RPC 批量刷新所有 Morpho 市场预言机价格（可选同时刷新市场总借贷复利），
/// 将 45+ 次独立 HTTP 请求压缩为 1 次请求，彻底避免公共 RPC 429 限流。
async fn refresh_morpho_oracles<P: Provider + Clone>(
    provider: &P,
    store: &mut MorphoStore,
    refresh_market_totals: bool,
) {
    let market_list: Vec<(B256, Address)> = store
        .markets
        .values()
        .map(|m| (m.id, m.oracle))
        .collect();
    if market_list.is_empty() {
        return;
    }

    let price_calldata = IMorphoOracle::priceCall {}.abi_encode();
    let mut calls = Vec::with_capacity(if refresh_market_totals {
        market_list.len() * 2
    } else {
        market_list.len()
    });
    for &(_, oracle_addr) in &market_list {
        calls.push(IMulticall3::Call3 {
            target: oracle_addr,
            allowFailure: true,
            callData: price_calldata.clone().into(),
        });
    }
    if refresh_market_totals {
        for &(mid, _) in &market_list {
            calls.push(IMulticall3::Call3 {
                target: base_addresses::MORPHO_BLUE,
                allowFailure: true,
                callData: IMorphoBlue::marketCall { id: mid }.abi_encode().into(),
            });
        }
    }

    let mc = IMulticall3::new(base_addresses::MULTICALL3, provider.clone());
    let Ok(results) = mc.aggregate3(calls).call().await else {
        return;
    };

    let n = market_list.len();
    for (idx, &(mid, _)) in market_list.iter().enumerate() {
        if let Some(res) = results.get(idx) {
            if res.success && res.returnData.len() >= 32 {
                let price = U256::from_be_slice(&res.returnData[..32]);
                store.update_oracle_price(mid, price);
            }
        }
        if refresh_market_totals {
            if let Some(res) = results.get(n + idx) {
                if res.success {
                    if let Ok(decoded) =
                        IMorphoBlue::marketCall::abi_decode_returns(&res.returnData)
                    {
                        if let Some(mut m) = store.markets.get(&mid).cloned() {
                            m.total_borrow_assets = decoded.totalBorrowAssets;
                            m.total_borrow_shares = decoded.totalBorrowShares;
                            m.last_update = decoded.lastUpdate;
                            store.upsert_market(m);
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn bootstrap_aave_protocol<P: Provider + Clone>(
    provider: &P,
    store: &mut AaveStore,
    protocol: LendingProtocol,
    pool_addr: Address,
    oracle_addr: Address,
    data_provider_addr: Address,
    from_block: u64,
    to_block: u64,
) {
    let pool = IAaveV3Pool::new(pool_addr, provider.clone());
    let oracle = IAaveV3Oracle::new(oracle_addr, provider.clone());
    let dp = IAaveV3DataProvider::new(data_provider_addr, provider.clone());

    if let Ok(reserves) = pool.getReservesList().call().await {
        let prices = oracle
            .getAssetsPrices(reserves.clone())
            .call()
            .await
            .unwrap_or_default();
        for (idx, asset) in reserves.into_iter().enumerate() {
            if let Ok(cfg) = dp.getReserveConfigurationData(asset).call().await {
                let price_base = prices.get(idx).copied().unwrap_or(U256::ZERO);
                store.upsert_reserve(
                    protocol,
                    AaveReserveInfo {
                        asset,
                        decimals: cfg.decimals.to::<u8>(),
                        liquidation_bonus_bps: cfg.liquidationBonus.to::<u64>(),
                        liquidation_threshold_bps: cfg.liquidationThreshold.to::<u64>(),
                        usage_as_collateral_enabled: cfg.usageAsCollateralEnabled,
                        is_active: cfg.isActive,
                        is_frozen: cfg.isFrozen,
                        price_base,
                    },
                );
            }
        }
    }

    let chunks = build_block_chunks(from_block, to_block);
    let mut log_errors = 0usize;
    let chunk_results: Vec<_> = stream::iter(chunks)
        .map(|(start, end)| {
            let p = provider.clone();
            async move {
                let filter = Filter::new()
                    .address(pool_addr)
                    .event_signature(IAaveV3Pool::Borrow::SIGNATURE_HASH)
                    .from_block(start)
                    .to_block(end);
                p.get_logs(&filter).await
            }
        })
        .buffer_unordered(RPC_CONCURRENCY)
        .collect()
        .await;

    for res in chunk_results {
        match res {
            Ok(logs) => {
                for log in logs {
                    if let Ok(ev) = log.log_decode::<IAaveV3Pool::Borrow>() {
                        store.register_borrower(protocol, ev.inner.onBehalfOf);
                    }
                }
            }
            Err(err) => {
                log_errors += 1;
                if log_errors <= 2 {
                    warn!("[LIQ] {} eth_getLogs 分片失败: {err}", protocol);
                }
            }
        }
    }

    refresh_aave_positions(
        provider,
        store,
        protocol,
        pool_addr,
        oracle_addr,
        data_provider_addr,
        true,
    )
    .await;
}

/// 增量监听 Aave V3 / Seamless 的 Borrow（新借款人）与 LiquidationCall（同行清算雷达）
async fn sync_aave_events<P: Provider + Clone>(
    provider: &P,
    store: &mut AaveStore,
    protocol: LendingProtocol,
    pool_addr: Address,
    from_block: u64,
    to_block: u64,
    alerts: &AlertClient,
) {
    let filter = Filter::new()
        .address(pool_addr)
        .event_signature(vec![
            IAaveV3Pool::Borrow::SIGNATURE_HASH,
            IAaveV3Pool::LiquidationCall::SIGNATURE_HASH,
        ])
        .from_block(from_block)
        .to_block(to_block);
    if let Ok(logs) = provider.get_logs(&filter).await {
        for log in logs {
            if let Ok(ev) = log.log_decode::<IAaveV3Pool::Borrow>() {
                store.register_borrower(protocol, ev.inner.onBehalfOf);
            } else if let Ok(ev) = log.log_decode::<IAaveV3Pool::LiquidationCall>() {
                let in_store = store
                    .tracked_borrowers
                    .get(&protocol)
                    .map(|s| s.contains(&ev.inner.user))
                    .unwrap_or(false);
                info!(
                    "[LIQ][COMPETITOR] {} 链上发生清算 | block={:?} borrower={:#x} liquidator={:#x} col={:#x} debt={:#x} cover={} seized={} in_our_store={}",
                    protocol,
                    log.block_number,
                    ev.inner.user,
                    ev.inner.liquidator,
                    ev.inner.collateralAsset,
                    ev.inner.debtAsset,
                    ev.inner.debtToCover,
                    ev.inner.liquidatedCollateralAmount,
                    in_store,
                );
                alerts.notify(
                    format!("liq_comp_{}_{:#x}", protocol, ev.inner.user),
                    AlertLevel::Info,
                    format!("📡 同行清算雷达 · {}", protocol),
                    format!(
                        "覆盖状态: {}\n区块号: {}\n借款人: {:#x}\n清算人: {:#x}\n抵押品: {:#x}\n债务币: {:#x}\n偿还量: {} | 扣押量: {}",
                        if in_store { "✅ 已在监控库" } else { "❌ 未覆盖" },
                        log.block_number.map(|b| b.to_string()).unwrap_or_else(|| "-".into()),
                        ev.inner.user,
                        ev.inner.liquidator,
                        ev.inner.collateralAsset,
                        ev.inner.debtAsset,
                        ev.inner.debtToCover,
                        ev.inner.liquidatedCollateralAmount,
                    ),
                );
                store.register_borrower(protocol, ev.inner.user);
            }
        }
    }
}

async fn refresh_aave_positions<P: Provider + Clone>(
    provider: &P,
    store: &mut AaveStore,
    protocol: LendingProtocol,
    pool_addr: Address,
    oracle_addr: Address,
    data_provider_addr: Address,
    full_scan: bool,
) {
    let reserve_assets: Vec<Address> = store
        .reserves
        .keys()
        .filter(|(p, _)| *p == protocol)
        .map(|(_, a)| *a)
        .collect();
    if reserve_assets.is_empty() {
        return;
    }

    let oracle = IAaveV3Oracle::new(oracle_addr, provider.clone());
    if let Ok(prices) = oracle.getAssetsPrices(reserve_assets.clone()).call().await {
        for (asset, price) in reserve_assets.iter().zip(prices.into_iter()) {
            if let Some(res) = store.reserves.get_mut(&(protocol, *asset)) {
                res.price_base = price;
            }
        }
    }

    let targets: Vec<Address> = if full_scan {
        store
            .tracked_borrowers
            .get(&protocol)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    } else {
        store.critical_borrowers(protocol)
    };
    if targets.is_empty() {
        return;
    }

    // 通过 Multicall3 批量拉取所有目标借款人的 getUserAccountData（每批 120 人仅需 1 次 RPC）
    let mc = IMulticall3::new(base_addresses::MULTICALL3, provider.clone());
    let mut near_liq_borrowers: Vec<(Address, U256, U256, U256)> = Vec::new();

    for chunk in targets.chunks(120) {
        let calls: Vec<IMulticall3::Call3> = chunk
            .iter()
            .map(|&borrower| IMulticall3::Call3 {
                target: pool_addr,
                allowFailure: true,
                callData: IAaveV3Pool::getUserAccountDataCall { user: borrower }
                    .abi_encode()
                    .into(),
            })
            .collect();
        let Ok(results) = mc.aggregate3(calls).call().await else {
            continue;
        };
        for (&borrower, res) in chunk.iter().zip(results.into_iter()) {
            if !res.success {
                continue;
            }
            let Ok(acct) = IAaveV3Pool::getUserAccountDataCall::abi_decode_returns(&res.returnData)
            else {
                continue;
            };
            if acct.totalDebtBase.is_zero() {
                store.positions.remove(&(protocol, borrower));
                continue;
            }
            if acct.healthFactor < AAVE_HF_ONE + U256::from(50_000_000_000_000_000u128) {
                near_liq_borrowers.push((
                    borrower,
                    acct.healthFactor,
                    acct.totalCollateralBase,
                    acct.totalDebtBase,
                ));
            } else {
                store.upsert_position(AaveUserPosition {
                    protocol,
                    pool: pool_addr,
                    borrower,
                    health_factor: acct.healthFactor,
                    total_collateral_base: acct.totalCollateralBase,
                    total_debt_base: acct.totalDebtBase,
                    collaterals: Vec::new(),
                    debts: Vec::new(),
                });
            }
        }
    }

    // 仅对 HF < 1.05 的极少数高危用户，用 Multicall3 一次拉齐逐资产抵押/债务明细
    for (borrower, health_factor, total_collateral_base, total_debt_base) in near_liq_borrowers {
        let calls: Vec<IMulticall3::Call3> = reserve_assets
            .iter()
            .map(|&asset| IMulticall3::Call3 {
                target: data_provider_addr,
                allowFailure: true,
                callData: IAaveV3DataProvider::getUserReserveDataCall {
                    asset,
                    user: borrower,
                }
                .abi_encode()
                .into(),
            })
            .collect();
        let mut collaterals = Vec::new();
        let mut debts = Vec::new();
        if let Ok(results) = mc.aggregate3(calls).call().await {
            for (&asset, res) in reserve_assets.iter().zip(results.into_iter()) {
                if !res.success {
                    continue;
                }
                if let Ok(ud) =
                    IAaveV3DataProvider::getUserReserveDataCall::abi_decode_returns(&res.returnData)
                {
                    if ud.usageAsCollateralEnabled && !ud.currentATokenBalance.is_zero() {
                        collaterals.push((asset, ud.currentATokenBalance));
                    }
                    let total_debt = ud.currentVariableDebt + ud.currentStableDebt;
                    if !total_debt.is_zero() {
                        debts.push((asset, total_debt));
                    }
                }
            }
        }
        store.upsert_position(AaveUserPosition {
            protocol,
            pool: pool_addr,
            borrower,
            health_factor,
            total_collateral_base,
            total_debt_base,
            collaterals,
            debts,
        });
    }
}
