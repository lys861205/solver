use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use alloy::eips::BlockId;
use alloy::primitives::{aliases::I24, aliases::U24, Address, Bytes, B256, U256};
use alloy::providers::Provider;
use alloy::rpc::types::Filter;
use alloy::sol_types::{SolCall, SolEvent};
use anyhow::Result;
use futures_util::stream::{self, StreamExt};
use tracing::{debug, info, warn};

use crate::config::base_addresses::{
    AERO, AERODROME_CL_FACTORY, AERODROME_V2_FACTORY, BNKR, BRETT, CBBTC, CBETH, CLANKER, DEGEN,
    ELSA, EURC, GAS_PRICE_ORACLE, ICNT, KTA, MORPHO, MULTICALL3, NVDAC, PANCAKE_V3_FACTORY, REPPO,
    SUSHI_V3_FACTORY, TOSHI, UNISWAP_V2_FACTORY, UNISWAP_V3_FACTORY, UNISWAP_V4_POOL_MANAGER,
    UNISWAP_V4_STATE_VIEW, USDBC, USDC, USOL, VIRTUAL, VVV, WELL, WETH, WSTETH,
};
use crate::dex::{DexPool, DexProtocol, Pool, UniV2Pool, UniV3Pool, V4PoolKey};
use crate::math::v3::{MAX_TICK, MIN_TICK};
use crate::rpc::abi::{
    IAerodromeCLFactory, IAerodromeCLPool, IAerodromeV2Factory, IAerodromeV2Pool, IGasPriceOracle,
    IMulticall3, IPancakeV3Pool, IUniswapV2Factory, IUniswapV2Pair, IUniswapV3Factory,
    IUniswapV3Pool, IUniswapV4PoolManager, IUniswapV4StateView,
};
use crate::rpc::store::PoolStore;

/// Uniswap V3 / SushiSwap V3 标准费率档位（pips: 0.01%, 0.05%, 0.30%, 1.00%）
const UNI_V3_FEE_TIERS: [u32; 4] = [100, 500, 3000, 10_000];

/// Uniswap V4 标准无 Hook `(fee_pips, tick_spacing)` 档位
const UNI_V4_TIERS: [(u32, i32); 4] = [(100, 1), (500, 10), (3000, 60), (10_000, 200)];

/// PancakeSwap V3 标准费率档位（pips: 0.01%, 0.05%, 0.25%, 1.00%）
const PANCAKE_V3_FEE_TIERS: [u32; 4] = [100, 500, 2500, 10_000];

/// Aerodrome Slipstream 标准 TickSpacing 档位（涵盖稳定币 1、主流币 50/100/200 及高波动 2000）
const AERO_CL_TICK_SPACINGS: [i32; 5] = [1, 50, 100, 200, 2000];

/// 动态池发现单次 `eth_getLogs` 区块分片上限（兼容公共/商业 Base RPC 限制）
const DYNAMIC_LOG_CHUNK_BLOCKS: u64 = 500;

/// Base 核心枢纽代币（动态发现的长尾代币须至少与其中之一存在流动池，才能并入主流闭环图）
pub fn base_hub_tokens() -> HashSet<Address> {
    HashSet::from([WETH, USDC, USDBC, CBBTC, AERO, CBETH, WSTETH, EURC])
}

/// 动态链上活跃池与长尾代币发现配置
#[derive(Debug, Clone)]
pub struct DynamicDiscoveryConfig {
    pub enabled: bool,
    pub lookback_blocks: u64,
    pub max_pools: usize,
    pub extra_tokens: Vec<Address>,
    pub token_blacklist: HashSet<Address>,
}

impl Default for DynamicDiscoveryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            lookback_blocks: 1_500,
            max_pools: 120,
            extra_tokens: Vec::new(),
            token_blacklist: HashSet::new(),
        }
    }
}

/// 按集中流动性 `tick_spacing` 动态返回 `(单侧最大加载初始化 Tick 数, bitmap word 扫描半径)`：
/// - 窄间距活跃池（tick_spacing=1/10，如 WETH/USDC 0.05% 与稳定币 0.01%）LP 挂单极密集，需更宽窗口避免频繁撞边界漏单；
/// - 宽间距池（tick_spacing=200/2000）单跳价差已很大，32 档/侧即可覆盖极深流动性。
#[inline]
pub fn tick_window_params_for_spacing(tick_spacing: i32) -> (usize, i16) {
    if tick_spacing <= 1 {
        (64, 2) // 5 words (±2) & 最多 64 ticks/side（128 total）
    } else if tick_spacing <= 10 {
        (48, 1) // 3 words (±1) & 最多 48 ticks/side（96 total）
    } else if tick_spacing <= 100 {
        (40, 1) // 3 words (±1) & 最多 40 ticks/side（80 total）
    } else {
        (32, 1) // 3 words (±1) & 最多 32 ticks/side（64 total）
    }
}

/// 生成以 `center_word` 为中心、半径 `word_radius` 的有序去重 `tickBitmap` word 列表
fn build_bitmap_word_window(center_word: i16, word_radius: i16) -> Vec<i16> {
    let mut words = Vec::with_capacity((word_radius as usize) * 2 + 1);
    for delta in -word_radius..=word_radius {
        let w = center_word.saturating_add(delta);
        if words.last().copied() != Some(w) {
            words.push(w);
        }
    }
    words
}

/// Multicall3 单批子调用上限（兼顾 Alchemy/公共 RPC gas limit 与单请求延迟，避免大包超时）
const MULTICALL_CHUNK_SIZE: usize = 60;
/// Multicall3 分片最大并发数（4 并发兼顾快速启动与避免瞬时打满 Alchemy CU/s 限流）
const MULTICALL_CONCURRENCY: usize = 4;

/// V2/AeroV2 过滤尘埃池的最低 WETH 储备（0.05 ETH）与最低 6 位稳定币储备（100 USDC/USDbC/EURC）
const MIN_V2_WETH_RESERVE: u128 = 50_000_000_000_000_000;
const MIN_V2_STABLE_RESERVE: u128 = 100_000_000;

/// V3/CL 过滤僵尸池的最低当前活跃流动性阈值（过滤掉仅有极微量残留流动性的空壳池）
const MIN_V3_ACTIVE_LIQUIDITY: u128 = 10_000;

#[inline]
fn mc_call(target: Address, call_data: Vec<u8>) -> IMulticall3::Call3 {
    IMulticall3::Call3 {
        target,
        allowFailure: true,
        callData: Bytes::from(call_data),
    }
}

#[inline]
fn is_block_not_ready_err(err: &str) -> bool {
    let lower = err.to_lowercase();
    lower.contains("header not found")
        || lower.contains("block not found")
        || lower.contains("unknown block")
        || lower.contains("missing trie node")
        || lower.contains("beyond current head")
}

#[inline]
fn is_retryable_multicall_err(err: &str) -> bool {
    if is_block_not_ready_err(err) {
        return true;
    }
    let lower = err.to_lowercase();
    lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("rate limit")
        || lower.contains("compute units")
        || lower.contains("error sending request")
        || lower.contains("connection")
        || lower.contains("temporarily unavailable")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
}

async fn execute_multicall_chunk_with_retry<P: Provider>(
    provider: &P,
    chunk: Vec<IMulticall3::Call3>,
    block_id: Option<BlockId>,
) -> Result<Vec<IMulticall3::Result>> {
    const RETRY_DELAYS_MS: [u64; 3] = [150, 400, 900];
    let mc = IMulticall3::new(MULTICALL3, provider);
    let mut last_err = None;
    for attempt in 0..=RETRY_DELAYS_MS.len() {
        let res = match block_id {
            Some(bid) => mc.aggregate3(chunk.clone()).block(bid).call().await,
            None => mc.aggregate3(chunk.clone()).call().await,
        };
        match res {
            Ok(out) => return Ok(out),
            Err(e) => {
                let err_str = e.to_string();
                if attempt < RETRY_DELAYS_MS.len() && is_retryable_multicall_err(&err_str) {
                    tokio::time::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt])).await;
                    last_err = Some(e);
                    continue;
                }
                return Err(e.into());
            }
        }
    }
    Err(last_err
        .map(Into::into)
        .unwrap_or_else(|| anyhow::anyhow!("multicall3 chunk failed after retries")))
}

/// 并发分片执行 Multicall3 `aggregate3`，支持锚定单一 `BlockId` 与瞬态超时/429 自动退避重试
pub async fn multicall3_aggregate_at_block<P: Provider + Clone>(
    provider: &P,
    calls: Vec<IMulticall3::Call3>,
    block_id: Option<BlockId>,
) -> Result<Vec<IMulticall3::Result>> {
    if calls.is_empty() {
        return Ok(Vec::new());
    }

    let chunks: Vec<Vec<IMulticall3::Call3>> = calls
        .chunks(MULTICALL_CHUNK_SIZE)
        .map(|c| c.to_vec())
        .collect();

    let total_len = calls.len();
    let chunk_results: Vec<Result<Vec<IMulticall3::Result>>> = stream::iter(chunks)
        .map(|chunk| {
            let prov = provider.clone();
            async move { execute_multicall_chunk_with_retry(&prov, chunk, block_id).await }
        })
        .buffered(MULTICALL_CONCURRENCY)
        .collect()
        .await;

    let mut results = Vec::with_capacity(total_len);
    for res in chunk_results {
        results.extend(res?);
    }
    Ok(results)
}

/// 容错分片并发执行 Multicall3 `aggregate3`（供 Phase 3 批量拉取 Tick 使用）：
/// 每个分片自带 3 次退避重试；若极少数分片仍失败，仅将该分片内子调用标 `success=false`，
/// 绝不连坐丢弃其余数百个健康池的 Tick 深度。返回 `(合并结果, 失败分片数)`。
async fn multicall3_aggregate_best_effort_at_block<P: Provider + Clone>(
    provider: &P,
    calls: Vec<IMulticall3::Call3>,
    block_id: Option<BlockId>,
) -> (Vec<IMulticall3::Result>, usize) {
    if calls.is_empty() {
        return (Vec::new(), 0);
    }

    let chunks: Vec<Vec<IMulticall3::Call3>> = calls
        .chunks(MULTICALL_CHUNK_SIZE)
        .map(|c| c.to_vec())
        .collect();

    let total_len = calls.len();
    let chunk_results: Vec<(usize, Result<Vec<IMulticall3::Result>>)> = stream::iter(chunks)
        .map(|chunk| {
            let prov = provider.clone();
            let chunk_len = chunk.len();
            async move {
                let res = execute_multicall_chunk_with_retry(&prov, chunk, block_id).await;
                (chunk_len, res)
            }
        })
        .buffered(MULTICALL_CONCURRENCY)
        .collect()
        .await;

    let mut results = Vec::with_capacity(total_len);
    let mut failed_chunks = 0usize;
    for (chunk_len, res) in chunk_results {
        match res {
            Ok(out) => results.extend(out),
            Err(e) => {
                failed_chunks += 1;
                warn!(
                    chunk_len,
                    error = %e,
                    "Best-effort Multicall3 chunk failed after retries (isolating chunk without dropping healthy pools)"
                );
                for _ in 0..chunk_len {
                    results.push(IMulticall3::Result {
                        success: false,
                        returnData: Bytes::new(),
                    });
                }
            }
        }
    }
    (results, failed_chunks)
}

/// 分片并发执行 Multicall3 `aggregate3`（默认最新块）
pub async fn multicall3_aggregate<P: Provider + Clone>(
    provider: &P,
    calls: Vec<IMulticall3::Call3>,
) -> Result<Vec<IMulticall3::Result>> {
    multicall3_aggregate_at_block(provider, calls, None).await
}

/// 查询 Base 官方 OP Stack `GasPriceOracle.getL1Fee` 实时估算典型套利交易的 L1 数据费（wei）
pub async fn fetch_base_l1_data_fee_wei<P: Provider>(
    provider: &P,
    sample_tx_bytes_len: usize,
) -> Result<u128> {
    // 构造代表性非零字节负载（避免全零字节被 Brotli/FastLZ 过度压缩导致低估真实 L1 费用）
    let mut sample = Vec::with_capacity(sample_tx_bytes_len);
    for i in 0..sample_tx_bytes_len {
        sample.push(((i.wrapping_mul(37)).wrapping_add(0x5a) & 0xff) as u8);
    }
    let oracle = IGasPriceOracle::new(GAS_PRICE_ORACLE, provider);
    let l1_fee = oracle.getL1Fee(Bytes::from(sample)).call().await?;
    Ok(u128::try_from(l1_fee).unwrap_or(u128::MAX))
}

/// 过滤极低流动性的 V2/AeroV2 尘埃池，减少无效环路膨胀
fn is_viable_v2_pool(pool: &UniV2Pool) -> bool {
    if !pool.has_liquidity() {
        return false;
    }
    let check_side = |token: Address, reserve: U256| -> bool {
        if token == WETH {
            reserve >= U256::from(MIN_V2_WETH_RESERVE)
        } else if token == USDC || token == USDBC || token == EURC {
            reserve >= U256::from(MIN_V2_STABLE_RESERVE)
        } else {
            true
        }
    };
    check_side(pool.token0, pool.reserve0) && check_side(pool.token1, pool.reserve1)
}

/// 过滤无当前活跃流动性的 V3/CL 僵尸池
fn is_viable_v3_pool(pool: &UniV3Pool) -> bool {
    !pool.sqrt_price_x96.is_zero() && pool.liquidity >= MIN_V3_ACTIVE_LIQUIDITY
}

/// 通过 Multicall3 一次性批量刷新所有 Aerodrome Slipstream 池子的真实生效动态费率（CLFactory.getSwapFee）
pub async fn refresh_aerodrome_cl_fees<P: Provider + Clone>(
    provider: &P,
    pool_addresses: &[Address],
) -> Vec<(Address, u32)> {
    if pool_addresses.is_empty() {
        return Vec::new();
    }
    let calls: Vec<IMulticall3::Call3> = pool_addresses
        .iter()
        .map(|&addr| {
            mc_call(
                AERODROME_CL_FACTORY,
                IAerodromeCLFactory::getSwapFeeCall { pool: addr }.abi_encode(),
            )
        })
        .collect();

    let Ok(results) = multicall3_aggregate(provider, calls).await else {
        return Vec::new();
    };

    let mut updated = Vec::new();
    for (&addr, res) in pool_addresses.iter().zip(results.iter()) {
        if res.success {
            if let Ok(fee) = IAerodromeCLFactory::getSwapFeeCall::abi_decode_returns(&res.returnData)
            {
                updated.push((addr, fee.to::<u32>()));
            }
        }
    }
    updated
}

/// 默认 Base 零税活跃蓝筹 + 高波动中盘代币对白名单（覆盖主要跨 DEX 2 跳与三角套利路径）
pub fn default_base_token_pairs() -> Vec<(Address, Address)> {
    vec![
        // 蓝筹与稳定币交叉对
        (WETH, USDC),
        (WETH, USDBC),
        (WETH, CBBTC),
        (WETH, CBETH),
        (WETH, WSTETH),
        (WETH, EURC),
        (USDC, CBBTC),
        (USDC, USDBC),
        (USDC, EURC),
        // Base 高波动热门中盘活跃币（WETH + USDC 双边，构建低竞争跨 DEX 2~3 跳路径）
        (WETH, AERO),
        (USDC, AERO),
        (WETH, VIRTUAL),
        (USDC, VIRTUAL),
        (WETH, BRETT),
        (USDC, BRETT),
        (WETH, DEGEN),
        (USDC, DEGEN),
        (WETH, TOSHI),
        (USDC, TOSHI),
        (WETH, MORPHO),
        (USDC, MORPHO),
        (WETH, WELL),
        (USDC, WELL),
        // 经链上多池分散度 + 零转账税验证的高波动跨所长尾币对（覆盖 UniV3/V4 ↔ AeroV2/Slipstream ↔ PancakeV3）
        (WETH, VVV),
        (USDC, VVV),
        (WETH, USOL),
        (USDC, USOL),
        (CBBTC, USOL), // 连通 Aero Slipstream 与 PancakeV3 的高成交量 SOL/cbBTC 池
        (USDC, ICNT),  // UniV3 ↔ PancakeV3 双边百万刀成交量对冲池
        (WETH, ICNT),
        (USDC, ELSA),  // PancakeV3 ↔ UniV3 跨所活跃池
        (WETH, REPPO), // UniV3 (USDC/WETH) ↔ AeroV2 (WETH) 纯链上定价 AI 长尾池
        (USDC, REPPO),
        (WETH, CLANKER),
        (USDC, CLANKER),
        (WETH, NVDAC), // Aero Slipstream ↔ UniV3 ↔ UniV4 美股映射高换手池
        (USDC, NVDAC),
        (WETH, BNKR),
        (WETH, KTA),
        (USDC, KTA),
    ]
}

#[derive(Debug, Clone, Copy)]
enum DiscoveredKind {
    UniV2,
    UniV3 { fee_pips: u32 },
    AeroV2 { stable: bool },
    AeroCL,
    PancakeV3 { fee_pips: u32 },
    SushiV3 { fee_pips: u32 },
    UniV4 { key: V4PoolKey },
}

/// Phase 1 工厂发现得到的池子句柄（地址在链上永久不可变，可先用于 WS 订阅再拍取块高锚定状态快照）
#[derive(Debug, Clone, Copy)]
pub struct DiscoveredPool {
    pub address: Address,
    kind: DiscoveredKind,
}

impl DiscoveredPool {
    #[inline]
    pub fn is_v4(&self) -> bool {
        matches!(self.kind, DiscoveredKind::UniV4 { .. })
    }

    /// 返回 WebSocket `eth_subscribe("logs")` 应监听的真实合约地址（V4 统一为单例 `PoolManager`）
    #[inline]
    pub fn ws_subscribe_address(&self) -> Address {
        if self.is_v4() {
            UNISWAP_V4_POOL_MANAGER
        } else {
            self.address
        }
    }
}

/// 为指定代币对构建所有无 Hook Uniswap V4 候选池键（若一侧为 WETH 则同时探测原生 ETH `address(0)` 池）
pub fn build_v4_candidate_keys(token_pairs: &[(Address, Address)]) -> Vec<V4PoolKey> {
    let mut seen_ids = HashSet::new();
    let mut keys = Vec::new();
    for &(token_a, token_b) in token_pairs {
        let mut currency_pairs = vec![(token_a, token_b)];
        if token_a == WETH && token_b != Address::ZERO {
            currency_pairs.push((Address::ZERO, token_b));
        } else if token_b == WETH && token_a != Address::ZERO {
            currency_pairs.push((Address::ZERO, token_a));
        }
        for (c0, c1) in currency_pairs {
            for (fee, ts) in UNI_V4_TIERS {
                if let Some(k) = V4PoolKey::hookless(c0, c1, fee, ts) {
                    if seen_ids.insert(k.pool_id()) {
                        keys.push(k);
                    }
                }
            }
        }
    }
    keys
}

/// Phase 1：通过并发 Multicall3 批量发现白名单代币对在各 DEX 工厂与 Uniswap V4 StateView 的池子地址
pub async fn discover_pools<P: Provider + Clone>(
    provider: &P,
    token_pairs: &[(Address, Address)],
) -> Result<Vec<DiscoveredPool>> {
    let mut discovery_meta: Vec<DiscoveredKind> = Vec::new();
    let mut discovery_calls: Vec<IMulticall3::Call3> = Vec::new();

    for &(token_a, token_b) in token_pairs {
        // 1. UniV2
        discovery_meta.push(DiscoveredKind::UniV2);
        discovery_calls.push(mc_call(
            UNISWAP_V2_FACTORY,
            IUniswapV2Factory::getPairCall {
                tokenA: token_a,
                tokenB: token_b,
            }
            .abi_encode(),
        ));

        // 2. UniV3
        for fee in UNI_V3_FEE_TIERS {
            discovery_meta.push(DiscoveredKind::UniV3 { fee_pips: fee });
            discovery_calls.push(mc_call(
                UNISWAP_V3_FACTORY,
                IUniswapV3Factory::getPoolCall {
                    tokenA: token_a,
                    tokenB: token_b,
                    fee: U24::from(fee),
                }
                .abi_encode(),
            ));
        }

        // 3. AeroV2 Volatile & Stable
        for stable in [false, true] {
            discovery_meta.push(DiscoveredKind::AeroV2 { stable });
            discovery_calls.push(mc_call(
                AERODROME_V2_FACTORY,
                IAerodromeV2Factory::getPoolCall {
                    tokenA: token_a,
                    tokenB: token_b,
                    stable,
                }
                .abi_encode(),
            ));
        }

        // 4. AeroCL Slipstream
        for ts in AERO_CL_TICK_SPACINGS {
            if let Ok(ts_i24) = I24::try_from(ts) {
                discovery_meta.push(DiscoveredKind::AeroCL);
                discovery_calls.push(mc_call(
                    AERODROME_CL_FACTORY,
                    IAerodromeCLFactory::getPoolCall {
                        tokenA: token_a,
                        tokenB: token_b,
                        tickSpacing: ts_i24,
                    }
                    .abi_encode(),
                ));
            }
        }

        // 5. PancakeV3
        for fee in PANCAKE_V3_FEE_TIERS {
            discovery_meta.push(DiscoveredKind::PancakeV3 { fee_pips: fee });
            discovery_calls.push(mc_call(
                PANCAKE_V3_FACTORY,
                IUniswapV3Factory::getPoolCall {
                    tokenA: token_a,
                    tokenB: token_b,
                    fee: U24::from(fee),
                }
                .abi_encode(),
            ));
        }

        // 6. SushiV3
        for fee in UNI_V3_FEE_TIERS {
            discovery_meta.push(DiscoveredKind::SushiV3 { fee_pips: fee });
            discovery_calls.push(mc_call(
                SUSHI_V3_FACTORY,
                IUniswapV3Factory::getPoolCall {
                    tokenA: token_a,
                    tokenB: token_b,
                    fee: U24::from(fee),
                }
                .abi_encode(),
            ));
        }
    }

    // 7. Uniswap V4 无 Hook 池（含原生 ETH address(0) 与 ERC20 池，通过 StateView.getSlot0 一次性并发探测）
    let v4_candidates = build_v4_candidate_keys(token_pairs);
    for key in v4_candidates {
        let pool_id = key.pool_id();
        discovery_meta.push(DiscoveredKind::UniV4 { key });
        discovery_calls.push(mc_call(
            UNISWAP_V4_STATE_VIEW,
            IUniswapV4StateView::getSlot0Call { poolId: pool_id }.abi_encode(),
        ));
    }

    let discovery_results = multicall3_aggregate(provider, discovery_calls).await?;
    let mut seen_pools: HashSet<Address> = HashSet::new();
    let mut discovered_pools: Vec<DiscoveredPool> = Vec::new();

    for (kind, res) in discovery_meta.into_iter().zip(discovery_results.into_iter()) {
        if !res.success || res.returnData.len() < 32 {
            continue;
        }
        match kind {
            DiscoveredKind::UniV4 { key } => {
                if let Ok(slot0) = IUniswapV4StateView::getSlot0Call::abi_decode_returns(&res.returnData) {
                    if !U256::from(slot0.sqrtPriceX96).is_zero() {
                        let synth_addr = key.synthetic_address();
                        if seen_pools.insert(synth_addr) {
                            discovered_pools.push(DiscoveredPool {
                                address: synth_addr,
                                kind,
                            });
                        }
                    }
                }
            }
            _ => {
                let addr_opt = match kind {
                    DiscoveredKind::UniV2 => {
                        IUniswapV2Factory::getPairCall::abi_decode_returns(&res.returnData).ok()
                    }
                    DiscoveredKind::UniV3 { .. }
                    | DiscoveredKind::PancakeV3 { .. }
                    | DiscoveredKind::SushiV3 { .. } => {
                        IUniswapV3Factory::getPoolCall::abi_decode_returns(&res.returnData).ok()
                    }
                    DiscoveredKind::AeroV2 { .. } => {
                        IAerodromeV2Factory::getPoolCall::abi_decode_returns(&res.returnData).ok()
                    }
                    DiscoveredKind::AeroCL => {
                        IAerodromeCLFactory::getPoolCall::abi_decode_returns(&res.returnData).ok()
                    }
                    DiscoveredKind::UniV4 { .. } => None,
                };
                if let Some(addr) = addr_opt {
                    if !addr.is_zero() && seen_pools.insert(addr) {
                        discovered_pools.push(DiscoveredPool { address: addr, kind });
                    }
                }
            }
        }
    }

    Ok(discovered_pools)
}

/// 合并种子币对与动态发现/手动追加代币，并自动过滤黑名单代币
pub fn build_expanded_token_pairs(
    seed_pairs: &[(Address, Address)],
    extra_tokens: &[Address],
    blacklist: &HashSet<Address>,
) -> Vec<(Address, Address)> {
    let mut seen: HashSet<(Address, Address)> = HashSet::new();
    let mut pairs = Vec::new();

    let mut push_pair = |a: Address, b: Address| {
        if a == b || a.is_zero() || b.is_zero() || blacklist.contains(&a) || blacklist.contains(&b)
        {
            return;
        }
        let canon = if a < b { (a, b) } else { (b, a) };
        if seen.insert(canon) {
            pairs.push(canon);
        }
    };

    for &(a, b) in seed_pairs {
        push_pair(a, b);
    }
    for &tok in extra_tokens {
        push_pair(WETH, tok);
        push_pair(USDC, tok);
    }
    pairs
}

/// 动态扫描近期 Base 链上活跃 `Swap`/`Sync` 与 Uniswap V4 `Initialize` 日志，
/// 自动发现高活跃长尾代币与官方工厂白名单池子（严格校验 `pool.factory()` 杜绝假池/蜜罐合约）。
pub async fn discover_pools_with_dynamic<P: Provider + Clone>(
    provider: &P,
    seed_pairs: &[(Address, Address)],
    dyn_cfg: &DynamicDiscoveryConfig,
) -> Result<Vec<DiscoveredPool>> {
    let base_pairs =
        build_expanded_token_pairs(seed_pairs, &dyn_cfg.extra_tokens, &dyn_cfg.token_blacklist);
    let mut discovered = discover_pools(provider, &base_pairs).await?;

    if !dyn_cfg.enabled || dyn_cfg.max_pools == 0 {
        return Ok(discovered);
    }

    let latest_block = match provider.get_block_number().await {
        Ok(b) if b > 0 => b,
        Ok(_) => return Ok(discovered),
        Err(e) => {
            warn!(error = %e, "[DYNAMIC DISCOVERY] Failed to fetch latest block; using seed pools only");
            return Ok(discovered);
        }
    };

    let from_block = latest_block.saturating_sub(dyn_cfg.lookback_blocks);
    let hub_tokens = base_hub_tokens();
    let mut existing_addrs: HashSet<Address> = discovered.iter().map(|p| p.address).collect();
    let mut pool_activity: HashMap<Address, u32> = HashMap::new();
    let mut v4_init_keys: Vec<V4PoolKey> = Vec::new();
    let mut v4_seen_ids: HashSet<B256> = discovered
        .iter()
        .filter_map(|p| match p.kind {
            DiscoveredKind::UniV4 { key } => Some(key.pool_id()),
            _ => None,
        })
        .collect();

    // 分块拉取近期活跃 DEX 日志（安全兼容公共/商业 RPC 500-block getLogs 限制）
    let mut cursor = from_block;
    while cursor <= latest_block {
        let chunk_end = (cursor + DYNAMIC_LOG_CHUNK_BLOCKS - 1).min(latest_block);
        let dex_filter = Filter::new()
            .from_block(cursor)
            .to_block(chunk_end)
            .event_signature(vec![
                IUniswapV3Pool::Swap::SIGNATURE_HASH,
                IPancakeV3Pool::Swap::SIGNATURE_HASH,
                IUniswapV2Pair::Sync::SIGNATURE_HASH,
                IAerodromeV2Pool::Sync::SIGNATURE_HASH,
            ]);

        match provider.get_logs(&dex_filter).await {
            Ok(logs) => {
                for log in logs {
                    if log.removed {
                        continue;
                    }
                    let addr = log.address();
                    if !existing_addrs.contains(&addr) {
                        *pool_activity.entry(addr).or_insert(0) += 1;
                    }
                }
            }
            Err(e) => {
                debug!(
                    from = cursor,
                    to = chunk_end,
                    error = %e,
                    "[DYNAMIC DISCOVERY] Chunk get_logs failed; continuing"
                );
            }
        }

        // 同步扫描 Uniswap V4 PoolManager::Initialize 事件，捕获非标费率/间距的无 Hook 新池
        let v4_filter = Filter::new()
            .from_block(cursor)
            .to_block(chunk_end)
            .address(UNISWAP_V4_POOL_MANAGER)
            .event_signature(IUniswapV4PoolManager::Initialize::SIGNATURE_HASH);
        if let Ok(v4_logs) = provider.get_logs(&v4_filter).await {
            for log in v4_logs {
                if log.removed {
                    continue;
                }
                if let Ok(ev) = IUniswapV4PoolManager::Initialize::decode_log(&log.inner) {
                    if !ev.hooks.is_zero() {
                        continue; // 仅纳入无 Hook 池，杜绝恶意 Hook 与自定义曲线偏差
                    }
                    let c0 = ev.currency0;
                    let c1 = ev.currency1;
                    let t0 = if c0.is_zero() { WETH } else { c0 };
                    if t0 == c1
                        || dyn_cfg.token_blacklist.contains(&t0)
                        || dyn_cfg.token_blacklist.contains(&c1)
                    {
                        continue;
                    }
                    if !hub_tokens.contains(&t0) && !hub_tokens.contains(&c1) {
                        continue;
                    }
                    if let Some(key) =
                        V4PoolKey::hookless(c0, c1, ev.fee.to::<u32>(), ev.tickSpacing.as_i32())
                    {
                        if v4_seen_ids.insert(key.pool_id()) {
                            v4_init_keys.push(key);
                        }
                    }
                }
            }
        }

        cursor = chunk_end.saturating_add(1);
    }

    // 1. 按近期活跃度降序选取候选池，批量 Multicall3 严格校验 factory() 是否属于官方 6 大工厂
    let mut ranked: Vec<(Address, u32)> = pool_activity.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));
    ranked.truncate(dyn_cfg.max_pools.saturating_mul(2));

    let mut verified_dynamic_tokens: HashSet<Address> = HashSet::new();
    let mut dynamic_added = 0usize;
    // 预留一半动态配额给 Step 3 跨所联动扩展，防止 Step 1 被单池代币占满导致无法补齐第 2 个 DEX 池形成套利闭环
    let primary_scan_cap = (dyn_cfg.max_pools / 2).max(1);

    if !ranked.is_empty() {
        let mut probe_calls = Vec::with_capacity(ranked.len() * 5);
        for &(addr, _) in &ranked {
            probe_calls.push(mc_call(addr, IUniswapV3Pool::factoryCall {}.abi_encode()));
            probe_calls.push(mc_call(addr, IUniswapV3Pool::token0Call {}.abi_encode()));
            probe_calls.push(mc_call(addr, IUniswapV3Pool::token1Call {}.abi_encode()));
            probe_calls.push(mc_call(addr, IUniswapV3Pool::feeCall {}.abi_encode()));
            probe_calls.push(mc_call(addr, IAerodromeV2Pool::stableCall {}.abi_encode()));
        }

        if let Ok(probe_res) = multicall3_aggregate(provider, probe_calls).await {
            for (idx, &(addr, _hits)) in ranked.iter().enumerate() {
                if dynamic_added >= primary_scan_cap {
                    break;
                }
                let base = idx * 5;
                if base + 4 >= probe_res.len()
                    || !probe_res[base].success
                    || !probe_res[base + 1].success
                    || !probe_res[base + 2].success
                {
                    continue;
                }
                let (Ok(factory), Ok(t0), Ok(t1)) = (
                    IUniswapV3Pool::factoryCall::abi_decode_returns(&probe_res[base].returnData),
                    IUniswapV3Pool::token0Call::abi_decode_returns(&probe_res[base + 1].returnData),
                    IUniswapV3Pool::token1Call::abi_decode_returns(&probe_res[base + 2].returnData),
                ) else {
                    continue;
                };
                if t0 == t1
                    || t0.is_zero()
                    || t1.is_zero()
                    || dyn_cfg.token_blacklist.contains(&t0)
                    || dyn_cfg.token_blacklist.contains(&t1)
                {
                    continue;
                }
                // 至少一侧连接到核心枢纽币，才能形成可定价、可跨所闭环
                if !hub_tokens.contains(&t0) && !hub_tokens.contains(&t1) {
                    continue;
                }

                let kind_opt = if factory == UNISWAP_V2_FACTORY {
                    Some(DiscoveredKind::UniV2)
                } else if factory == AERODROME_V2_FACTORY {
                    let stable = probe_res[base + 4]
                        .success
                        .then(|| {
                            IAerodromeV2Pool::stableCall::abi_decode_returns(
                                &probe_res[base + 4].returnData,
                            )
                            .ok()
                        })
                        .flatten()
                        .unwrap_or(false);
                    Some(DiscoveredKind::AeroV2 { stable })
                } else if factory == AERODROME_CL_FACTORY {
                    Some(DiscoveredKind::AeroCL)
                } else if factory == UNISWAP_V3_FACTORY
                    || factory == PANCAKE_V3_FACTORY
                    || factory == SUSHI_V3_FACTORY
                {
                    let fee_opt = probe_res[base + 3]
                        .success
                        .then(|| {
                            IUniswapV3Pool::feeCall::abi_decode_returns(
                                &probe_res[base + 3].returnData,
                            )
                            .ok()
                            .map(|f| f.to::<u32>())
                        })
                        .flatten();
                    fee_opt.map(|fee_pips| {
                        if factory == PANCAKE_V3_FACTORY {
                            DiscoveredKind::PancakeV3 { fee_pips }
                        } else if factory == SUSHI_V3_FACTORY {
                            DiscoveredKind::SushiV3 { fee_pips }
                        } else {
                            DiscoveredKind::UniV3 { fee_pips }
                        }
                    })
                } else {
                    None // 非官方白名单工厂池一律拒绝，防范伪造合约
                };

                if let Some(kind) = kind_opt {
                    if existing_addrs.insert(addr) {
                        discovered.push(DiscoveredPool { address: addr, kind });
                        dynamic_added += 1;
                        if !hub_tokens.contains(&t0) {
                            verified_dynamic_tokens.insert(t0);
                        }
                        if !hub_tokens.contains(&t1) {
                            verified_dynamic_tokens.insert(t1);
                        }
                    }
                }
            }
        }
    }

    // 2. 纳入动态发现的 Uniswap V4 无 Hook 池（严格遵守 max_pools 总上限）
    for key in v4_init_keys {
        if dynamic_added >= dyn_cfg.max_pools {
            break;
        }
        let synth_addr = key.synthetic_address();
        if existing_addrs.insert(synth_addr) {
            discovered.push(DiscoveredPool {
                address: synth_addr,
                kind: DiscoveredKind::UniV4 { key },
            });
            let t0 = key.graph_token0();
            let t1 = key.graph_token1();
            if !hub_tokens.contains(&t0) {
                verified_dynamic_tokens.insert(t0);
            }
            if !hub_tokens.contains(&t1) {
                verified_dynamic_tokens.insert(t1);
            }
            dynamic_added += 1;
        }
    }

    // 3. 跨所联动扩展：对每个动态发现的新活跃长尾代币，补全其在全 7 所（含 Uniswap V4）的 WETH/USDC 对应池（受 max_pools 上限约束）
    if !verified_dynamic_tokens.is_empty() && dynamic_added < dyn_cfg.max_pools {
        let new_tokens: Vec<Address> = verified_dynamic_tokens.into_iter().take(40).collect();
        let extra_pairs = build_expanded_token_pairs(&[], &new_tokens, &dyn_cfg.token_blacklist);
        if let Ok(cross_dex_pools) = discover_pools(provider, &extra_pairs).await {
            for p in cross_dex_pools {
                if dynamic_added >= dyn_cfg.max_pools {
                    break;
                }
                if existing_addrs.insert(p.address) {
                    discovered.push(p);
                    dynamic_added += 1;
                }
            }
        }
    }

    info!(
        total_discovered = discovered.len(),
        dynamic_added,
        lookback_blocks = dyn_cfg.lookback_blocks,
        "[DYNAMIC DISCOVERY] Completed active pool & long-tail token discovery across 7 DEX protocols (incl. Uniswap V4)"
    );

    Ok(discovered)
}

/// 清理仅存在单个活跃池的孤立动态代币（单池代币无法形成任何套利闭环，清理后可防止冷门孤立池污染图规模）
pub fn prune_isolated_dynamic_tokens(
    store: &mut PoolStore,
    core_tokens: &HashSet<Address>,
) -> usize {
    let mut removed_total = 0usize;
    loop {
        let mut token_degree: HashMap<Address, usize> = HashMap::new();
        for pool in store.all_pools() {
            *token_degree.entry(pool.token0()).or_insert(0) += 1;
            *token_degree.entry(pool.token1()).or_insert(0) += 1;
        }
        let before = store.len();
        store.retain(|_, pool| {
            let t0 = pool.token0();
            let t1 = pool.token1();
            let t0_ok = core_tokens.contains(&t0) || token_degree.get(&t0).copied().unwrap_or(0) >= 2;
            let t1_ok = core_tokens.contains(&t1) || token_degree.get(&t1).copied().unwrap_or(0) >= 2;
            t0_ok && t1_ok
        });
        let dropped = before.saturating_sub(store.len());
        removed_total += dropped;
        if dropped == 0 {
            break;
        }
    }
    removed_total
}

/// Phase 2 + Phase 3：锚定单一链上块高 `snapshot_block`，并发拉取全部池子状态（Reserves/slot0/liquidity）与 V3/CL 周边 Tick 深度，
/// 返回 `(PoolStore, snapshot_block)` 供 WS 缓冲日志精确重放（彻底消灭跨块不一致与启动盲窗）。
pub async fn load_pools_snapshot_from_discovered<P: Provider + Clone>(
    provider: &P,
    discovered_pools: &[DiscoveredPool],
) -> Result<(PoolStore, u64)> {
    let snapshot_block = provider.get_block_number().await?;
    let pin_block = Some(BlockId::number(snapshot_block));

    // -------------------- Phase 2: 并发拉取所有池子核心状态（锚定 snapshot_block） --------------------
    let mut state_calls: Vec<IMulticall3::Call3> = Vec::new();
    let mut state_spans: Vec<(Address, DiscoveredKind, usize, usize)> = Vec::new();

    for &DiscoveredPool { address: addr, kind } in discovered_pools {
        let start = state_calls.len();
        match kind {
            DiscoveredKind::UniV2 => {
                state_calls.push(mc_call(addr, IUniswapV2Pair::token0Call {}.abi_encode()));
                state_calls.push(mc_call(addr, IUniswapV2Pair::token1Call {}.abi_encode()));
                state_calls.push(mc_call(addr, IUniswapV2Pair::getReservesCall {}.abi_encode()));
            }
            DiscoveredKind::AeroV2 { stable } => {
                state_calls.push(mc_call(addr, IAerodromeV2Pool::metadataCall {}.abi_encode()));
                state_calls.push(mc_call(
                    AERODROME_V2_FACTORY,
                    IAerodromeV2Factory::getFeeCall { pool: addr, stable }.abi_encode(),
                ));
            }
            DiscoveredKind::UniV3 { .. } | DiscoveredKind::SushiV3 { .. } => {
                state_calls.push(mc_call(addr, IUniswapV3Pool::token0Call {}.abi_encode()));
                state_calls.push(mc_call(addr, IUniswapV3Pool::token1Call {}.abi_encode()));
                state_calls.push(mc_call(addr, IUniswapV3Pool::tickSpacingCall {}.abi_encode()));
                state_calls.push(mc_call(addr, IUniswapV3Pool::liquidityCall {}.abi_encode()));
                state_calls.push(mc_call(addr, IUniswapV3Pool::slot0Call {}.abi_encode()));
            }
            DiscoveredKind::AeroCL => {
                state_calls.push(mc_call(addr, IAerodromeCLPool::token0Call {}.abi_encode()));
                state_calls.push(mc_call(addr, IAerodromeCLPool::token1Call {}.abi_encode()));
                state_calls.push(mc_call(
                    AERODROME_CL_FACTORY,
                    IAerodromeCLFactory::getSwapFeeCall { pool: addr }.abi_encode(),
                ));
                state_calls.push(mc_call(addr, IAerodromeCLPool::feeCall {}.abi_encode()));
                state_calls.push(mc_call(addr, IAerodromeCLPool::tickSpacingCall {}.abi_encode()));
                state_calls.push(mc_call(addr, IAerodromeCLPool::liquidityCall {}.abi_encode()));
                state_calls.push(mc_call(addr, IAerodromeCLPool::slot0Call {}.abi_encode()));
            }
            DiscoveredKind::PancakeV3 { .. } => {
                state_calls.push(mc_call(addr, IPancakeV3Pool::token0Call {}.abi_encode()));
                state_calls.push(mc_call(addr, IPancakeV3Pool::token1Call {}.abi_encode()));
                state_calls.push(mc_call(addr, IPancakeV3Pool::tickSpacingCall {}.abi_encode()));
                state_calls.push(mc_call(addr, IPancakeV3Pool::liquidityCall {}.abi_encode()));
                state_calls.push(mc_call(addr, IPancakeV3Pool::slot0Call {}.abi_encode()));
            }
            DiscoveredKind::UniV4 { key } => {
                let pool_id = key.pool_id();
                state_calls.push(mc_call(
                    UNISWAP_V4_STATE_VIEW,
                    IUniswapV4StateView::getSlot0Call { poolId: pool_id }.abi_encode(),
                ));
                state_calls.push(mc_call(
                    UNISWAP_V4_STATE_VIEW,
                    IUniswapV4StateView::getLiquidityCall { poolId: pool_id }.abi_encode(),
                ));
            }
        }
        state_spans.push((addr, kind, start, state_calls.len()));
    }

    let state_results = multicall3_aggregate_at_block(provider, state_calls, pin_block).await?;
    let mut store = PoolStore::new();
    let mut v3_tick_targets: Vec<(Address, DexProtocol, i32, i32, Option<B256>)> = Vec::new();

    for (addr, kind, start, end) in state_spans {
        let slice = &state_results[start..end];
        match kind {
            DiscoveredKind::UniV2 => {
                if slice.len() == 3 && slice.iter().all(|r| r.success) {
                    let (Ok(t0), Ok(t1), Ok(res)) = (
                        IUniswapV2Pair::token0Call::abi_decode_returns(&slice[0].returnData),
                        IUniswapV2Pair::token1Call::abi_decode_returns(&slice[1].returnData),
                        IUniswapV2Pair::getReservesCall::abi_decode_returns(&slice[2].returnData),
                    ) else {
                        continue;
                    };
                    let pool = UniV2Pool::new(
                        addr,
                        t0,
                        t1,
                        U256::from(res.reserve0),
                        U256::from(res.reserve1),
                    );
                    if is_viable_v2_pool(&pool) {
                        debug!(protocol = "UniV2", pool = %addr, "Loaded active pool");
                        store.upsert(DexPool::UniswapV2(pool));
                    }
                }
            }
            DiscoveredKind::AeroV2 { stable } => {
                if slice.len() == 2 && slice[0].success {
                    let Ok(meta) =
                        IAerodromeV2Pool::metadataCall::abi_decode_returns(&slice[0].returnData)
                    else {
                        continue;
                    };
                    let default_fee = if stable { 5 } else { 30 };
                    let fee_bps = if slice[1].success {
                        IAerodromeV2Factory::getFeeCall::abi_decode_returns(&slice[1].returnData)
                            .ok()
                            .and_then(|f| u32::try_from(f).ok())
                            .unwrap_or(default_fee)
                    } else {
                        default_fee
                    };
                    let pool = if stable {
                        UniV2Pool::new_aerodrome_stable(
                            addr, meta.t0, meta.t1, meta.r0, meta.r1, meta.dec0, meta.dec1, fee_bps,
                        )
                    } else {
                        UniV2Pool::new_aerodrome_v2(addr, meta.t0, meta.t1, meta.r0, meta.r1, fee_bps)
                    };
                    if is_viable_v2_pool(&pool) {
                        debug!(
                            protocol = if stable { "AeroStable" } else { "AeroV2" },
                            pool = %addr,
                            fee_bps,
                            "Loaded active pool"
                        );
                        store.upsert(DexPool::UniswapV2(pool));
                    }
                }
            }
            DiscoveredKind::UniV3 { fee_pips } | DiscoveredKind::SushiV3 { fee_pips } => {
                if slice.len() == 5 && slice.iter().all(|r| r.success) {
                    let (Ok(t0), Ok(t1), Ok(ts), Ok(liq), Ok(s0)) = (
                        IUniswapV3Pool::token0Call::abi_decode_returns(&slice[0].returnData),
                        IUniswapV3Pool::token1Call::abi_decode_returns(&slice[1].returnData),
                        IUniswapV3Pool::tickSpacingCall::abi_decode_returns(&slice[2].returnData),
                        IUniswapV3Pool::liquidityCall::abi_decode_returns(&slice[3].returnData),
                        IUniswapV3Pool::slot0Call::abi_decode_returns(&slice[4].returnData),
                    ) else {
                        continue;
                    };
                    let proto = match kind {
                        DiscoveredKind::SushiV3 { .. } => DexProtocol::SushiV3,
                        _ => DexProtocol::UniswapV3,
                    };
                    let tick_spacing = ts.as_i32();
                    let cur_tick = s0.tick.as_i32();
                    let mut pool = UniV3Pool::new_with_protocol(
                        proto,
                        addr,
                        t0,
                        t1,
                        fee_pips,
                        tick_spacing,
                        U256::from(s0.sqrtPriceX96),
                        cur_tick,
                        liq,
                    );
                    if is_viable_v3_pool(&pool) {
                        if tick_spacing > 0 {
                            pool.ticks_uninitialized = true;
                            v3_tick_targets.push((addr, proto, tick_spacing, cur_tick, None));
                        }
                        store.upsert(DexPool::UniswapV3(pool));
                    }
                }
            }
            DiscoveredKind::AeroCL => {
                if slice.len() == 7
                    && slice[0].success
                    && slice[1].success
                    && slice[4].success
                    && slice[5].success
                    && slice[6].success
                {
                    let (Ok(t0), Ok(t1), Ok(ts), Ok(liq), Ok(s0)) = (
                        IAerodromeCLPool::token0Call::abi_decode_returns(&slice[0].returnData),
                        IAerodromeCLPool::token1Call::abi_decode_returns(&slice[1].returnData),
                        IAerodromeCLPool::tickSpacingCall::abi_decode_returns(&slice[4].returnData),
                        IAerodromeCLPool::liquidityCall::abi_decode_returns(&slice[5].returnData),
                        IAerodromeCLPool::slot0Call::abi_decode_returns(&slice[6].returnData),
                    ) else {
                        continue;
                    };
                    let fee_pips = if slice[2].success {
                        IAerodromeCLFactory::getSwapFeeCall::abi_decode_returns(
                            &slice[2].returnData,
                        )
                        .ok()
                        .map(|f| f.to::<u32>())
                    } else {
                        None
                    }
                    .or_else(|| {
                        if slice[3].success {
                            IAerodromeCLPool::feeCall::abi_decode_returns(&slice[3].returnData)
                                .ok()
                                .map(|f| f.to::<u32>())
                        } else {
                            None
                        }
                    });
                    let Some(fee_pips) = fee_pips else {
                        continue;
                    };
                    let tick_spacing = ts.as_i32();
                    let cur_tick = s0.tick.as_i32();
                    let mut pool = UniV3Pool::new_aerodrome_cl(
                        addr,
                        t0,
                        t1,
                        fee_pips,
                        tick_spacing,
                        U256::from(s0.sqrtPriceX96),
                        cur_tick,
                        liq,
                    );
                    if is_viable_v3_pool(&pool) {
                        if tick_spacing > 0 {
                            pool.ticks_uninitialized = true;
                            v3_tick_targets.push((
                                addr,
                                DexProtocol::AerodromeSlipstream,
                                tick_spacing,
                                cur_tick,
                                None,
                            ));
                        }
                        store.upsert(DexPool::UniswapV3(pool));
                    }
                }
            }
            DiscoveredKind::PancakeV3 { fee_pips } => {
                if slice.len() == 5 && slice.iter().all(|r| r.success) {
                    let (Ok(t0), Ok(t1), Ok(ts), Ok(liq), Ok(s0)) = (
                        IPancakeV3Pool::token0Call::abi_decode_returns(&slice[0].returnData),
                        IPancakeV3Pool::token1Call::abi_decode_returns(&slice[1].returnData),
                        IPancakeV3Pool::tickSpacingCall::abi_decode_returns(&slice[2].returnData),
                        IPancakeV3Pool::liquidityCall::abi_decode_returns(&slice[3].returnData),
                        IPancakeV3Pool::slot0Call::abi_decode_returns(&slice[4].returnData),
                    ) else {
                        continue;
                    };
                    let tick_spacing = ts.as_i32();
                    let cur_tick = s0.tick.as_i32();
                    let mut pool = UniV3Pool::new_with_protocol(
                        DexProtocol::PancakeV3,
                        addr,
                        t0,
                        t1,
                        fee_pips,
                        tick_spacing,
                        U256::from(s0.sqrtPriceX96),
                        cur_tick,
                        liq,
                    );
                    if is_viable_v3_pool(&pool) {
                        if tick_spacing > 0 {
                            pool.ticks_uninitialized = true;
                            v3_tick_targets.push((
                                addr,
                                DexProtocol::PancakeV3,
                                tick_spacing,
                                cur_tick,
                                None,
                            ));
                        }
                        store.upsert(DexPool::UniswapV3(pool));
                    }
                }
            }
            DiscoveredKind::UniV4 { key } => {
                if slice.len() == 2 && slice[0].success && slice[1].success {
                    let (Ok(s0), Ok(liq)) = (
                        IUniswapV4StateView::getSlot0Call::abi_decode_returns(&slice[0].returnData),
                        IUniswapV4StateView::getLiquidityCall::abi_decode_returns(
                            &slice[1].returnData,
                        ),
                    ) else {
                        continue;
                    };
                    let cur_tick = s0.tick.as_i32();
                    let lp_fee = s0.lpFee.to::<u32>();
                    let eff_fee = if lp_fee > 0 && lp_fee < 1_000_000 {
                        lp_fee
                    } else {
                        key.fee
                    };
                    let mut pool = UniV3Pool::new_uniswap_v4(
                        key,
                        eff_fee,
                        U256::from(s0.sqrtPriceX96),
                        cur_tick,
                        liq,
                    );
                    if is_viable_v3_pool(&pool) {
                        let pool_id = key.pool_id();
                        if key.tick_spacing > 0 {
                            pool.ticks_uninitialized = true;
                            v3_tick_targets.push((
                                pool.address,
                                DexProtocol::UniswapV4,
                                key.tick_spacing,
                                cur_tick,
                                Some(pool_id),
                            ));
                        }
                        debug!(
                            protocol = "UniV4",
                            pool_id = %pool_id,
                            native0 = key.is_native0(),
                            fee = eff_fee,
                            tick_spacing = key.tick_spacing,
                            "Loaded active Uniswap V4 pool"
                        );
                        store.upsert(DexPool::UniswapV3(pool));
                    }
                }
            }
        }
    }

    // 清理仅存在 1 个活跃池的孤立长尾动态代币（无法形成闭环，提前裁剪降低 Tick 拉取与寻优开销）
    let mut core_tokens = base_hub_tokens();
    for (a, b) in default_base_token_pairs() {
        core_tokens.insert(a);
        core_tokens.insert(b);
    }
    let pruned_isolated = prune_isolated_dynamic_tokens(&mut store, &core_tokens);
    if pruned_isolated > 0 {
        v3_tick_targets.retain(|(addr, _, _, _, _)| store.get(addr).is_some());
        debug!(
            pruned_isolated,
            remaining_pools = store.len(),
            "Pruned single-pool isolated dynamic tokens before V3/V4 tick loading"
        );
    }

    // -------------------- Phase 3: 容错分片并发 Multicall3 批量拉取全部 V3/CL/V4 池周边 TickBitmap 与 ticks()（同块锚定） --------------------
    let mut ticks_loaded_pools = 0usize;
    if !v3_tick_targets.is_empty() {
        ticks_loaded_pools =
            batch_load_v3_ticks_multicall(provider, &mut store, &v3_tick_targets, pin_block).await;
    }

    store.set_snapshot_block(snapshot_block);

    info!(
        snapshot_block,
        total_pools = store.len(),
        v3_cl_v4_pools = v3_tick_targets.len(),
        v3_ticks_loaded_pools = ticks_loaded_pools,
        v4_pools = store.v4_pool_ids().len(),
        "Concurrent block-pinned Multicall3 pool snapshot completed (UniV2/V3/V4 + Aerodrome + PancakeV3 + SushiV3)"
    );
    Ok((store, snapshot_block))
}

/// 一步完成白名单池发现与块高锚定快照拉取（向后兼容入口）
pub async fn load_initial_pools<P: Provider + Clone>(
    provider: &P,
    token_pairs: &[(Address, Address)],
) -> Result<PoolStore> {
    let discovered = discover_pools(provider, token_pairs).await?;
    let (store, _) = load_pools_snapshot_from_discovered(provider, &discovered).await?;
    Ok(store)
}

/// 通过容错并发 Multicall3 两阶段批量加载一组 V3/CL/V4 池子的周边 Tick 深度与安全边界（支持块高锚定）。
/// 单个分片超时/失败仅隔离对应池（保留 `ticks_uninitialized = true` 待后台自愈），绝不连坐清空其余健康池。
/// 返回成功完成完整 Tick 加载的池子数量。
async fn batch_load_v3_ticks_multicall<P: Provider + Clone>(
    provider: &P,
    store: &mut PoolStore,
    targets: &[(Address, DexProtocol, i32, i32, Option<B256>)],
    block_id: Option<BlockId>,
) -> usize {
    // Stage 3a: 按 tick_spacing 动态扫描周边 3~5 个 tickBitmap word
    let mut bitmap_calls = Vec::with_capacity(targets.len() * 3);
    let mut bitmap_meta = Vec::with_capacity(targets.len());

    for &(addr, proto, tick_spacing, current_tick, v4_pool_id) in targets {
        let compressed = current_tick.div_euclid(tick_spacing);
        let center_word = (compressed >> 8) as i16;
        let (max_per_side, word_radius) = tick_window_params_for_spacing(tick_spacing);
        let words = build_bitmap_word_window(center_word, word_radius);
        let start = bitmap_calls.len();
        for &w in &words {
            match (proto, v4_pool_id) {
                (DexProtocol::UniswapV4, Some(pool_id)) => {
                    let call_data = IUniswapV4StateView::getTickBitmapCall {
                        poolId: pool_id,
                        tick: w,
                    }
                    .abi_encode();
                    bitmap_calls.push(mc_call(UNISWAP_V4_STATE_VIEW, call_data));
                }
                (DexProtocol::AerodromeSlipstream, _) => {
                    let call_data = IAerodromeCLPool::tickBitmapCall { wordPosition: w }.abi_encode();
                    bitmap_calls.push(mc_call(addr, call_data));
                }
                _ => {
                    let call_data = IUniswapV3Pool::tickBitmapCall { wordPosition: w }.abi_encode();
                    bitmap_calls.push(mc_call(addr, call_data));
                }
            }
        }
        bitmap_meta.push((
            addr,
            proto,
            v4_pool_id,
            tick_spacing,
            current_tick,
            center_word,
            max_per_side,
            words,
            start,
        ));
    }

    let (bitmap_results, bm_failed_chunks) =
        multicall3_aggregate_best_effort_at_block(provider, bitmap_calls, block_id).await;

    // Stage 3b: 解码全部 bitmap 并合并所有 ticks(int24) / StateView.getTickInfo 查询进下一批容错并发 Multicall3
    let mut tick_calls: Vec<IMulticall3::Call3> = Vec::new();
    let mut pool_tick_spans: Vec<(Address, DexProtocol, i32, (i32, i32), Vec<i32>, usize)> =
        Vec::new();

    for (
        addr,
        proto,
        v4_pool_id,
        tick_spacing,
        current_tick,
        center_word,
        max_per_side,
        words,
        start,
    ) in bitmap_meta
    {
        let mut bitmaps = Vec::with_capacity(words.len());
        for (offset, &w) in words.iter().enumerate() {
            let r = &bitmap_results[start + offset];
            if r.success {
                let decoded = match proto {
                    DexProtocol::UniswapV4 => {
                        IUniswapV4StateView::getTickBitmapCall::abi_decode_returns(&r.returnData)
                            .ok()
                    }
                    DexProtocol::AerodromeSlipstream => {
                        IAerodromeCLPool::tickBitmapCall::abi_decode_returns(&r.returnData).ok()
                    }
                    _ => IUniswapV3Pool::tickBitmapCall::abi_decode_returns(&r.returnData).ok(),
                };
                bitmaps.push(decoded.map(|bm| (w, bm)));
            } else {
                bitmaps.push(None);
            }
        }

        let (target_ticks, Some(bounds)) = select_nearby_ticks_and_bounds(
            bitmaps,
            center_word,
            tick_spacing,
            current_tick,
            max_per_side,
        ) else {
            // center_word 读取失败：保持 ticks_uninitialized = true，绝不写入虚假边界
            continue;
        };

        let span_start = tick_calls.len();
        let mut valid_ticks = Vec::with_capacity(target_ticks.len());
        for t in target_ticks {
            let Ok(tick_i24) = I24::try_from(t) else {
                continue;
            };
            match (proto, v4_pool_id) {
                (DexProtocol::UniswapV4, Some(pool_id)) => {
                    let call_data = IUniswapV4StateView::getTickInfoCall {
                        poolId: pool_id,
                        tick: tick_i24,
                    }
                    .abi_encode();
                    tick_calls.push(mc_call(UNISWAP_V4_STATE_VIEW, call_data));
                }
                (DexProtocol::AerodromeSlipstream, _) => {
                    let call_data = IAerodromeCLPool::ticksCall { tick: tick_i24 }.abi_encode();
                    tick_calls.push(mc_call(addr, call_data));
                }
                _ => {
                    let call_data = IUniswapV3Pool::ticksCall { tick: tick_i24 }.abi_encode();
                    tick_calls.push(mc_call(addr, call_data));
                }
            }
            valid_ticks.push(t);
        }
        pool_tick_spans.push((addr, proto, current_tick, bounds, valid_ticks, span_start));
    }

    let (tick_results, tick_failed_chunks) =
        multicall3_aggregate_best_effort_at_block(provider, tick_calls, block_id).await;

    let mut loaded_pools = 0usize;
    for (addr, proto, current_tick, bounds, valid_ticks, span_start) in pool_tick_spans {
        let mut fresh_ticks = BTreeMap::new();
        let mut all_ticks_ok = true;
        for (idx, &t) in valid_ticks.iter().enumerate() {
            let r = &tick_results[span_start + idx];
            if !r.success {
                all_ticks_ok = false;
                break;
            }
            let liq_net_opt = match proto {
                DexProtocol::UniswapV4 => {
                    IUniswapV4StateView::getTickInfoCall::abi_decode_returns(&r.returnData)
                        .ok()
                        .filter(|info| info.liquidityGross > 0)
                        .map(|info| info.liquidityNet)
                }
                DexProtocol::AerodromeSlipstream => {
                    IAerodromeCLPool::ticksCall::abi_decode_returns(&r.returnData)
                        .ok()
                        .filter(|info| info.initialized)
                        .map(|info| info.liquidityNet)
                }
                _ => IUniswapV3Pool::ticksCall::abi_decode_returns(&r.returnData)
                    .ok()
                    .filter(|info| info.initialized)
                    .map(|info| info.liquidityNet),
            };
            if let Some(liq_net) = liq_net_opt {
                if liq_net != 0 {
                    fresh_ticks.insert(t, liq_net);
                }
            }
        }
        // 仅当该池所有目标 Tick 全部拉取成功时才解锁参与报价，杜绝漏掉单个关键 Tick 造成假利润
        if all_ticks_ok {
            if let Some(DexPool::UniswapV3(v3)) = store.get_mut(&addr) {
                v3.apply_refreshed_ticks_at(fresh_ticks, bounds, current_tick);
                loaded_pools += 1;
            }
        }
    }

    if bm_failed_chunks > 0 || tick_failed_chunks > 0 || loaded_pools < targets.len() {
        warn!(
            loaded_pools,
            total_v3_pools = targets.len(),
            bm_failed_chunks,
            tick_failed_chunks,
            "Phase 3 V3/V4 tick loading completed with partial isolation (unloaded pools stay muted until background hot-reload)"
        );
    }

    loaded_pools
}

/// 从单个 `tickBitmap` word（256 位）中解码出所有已初始化的 Tick 索引
pub fn extract_initialized_ticks_from_bitmap(
    word_pos: i16,
    bitmap: U256,
    tick_spacing: i32,
) -> Vec<i32> {
    if bitmap.is_zero() || tick_spacing <= 0 {
        return Vec::new();
    }
    let mut ticks = Vec::new();
    let limbs = bitmap.as_limbs();
    let base_compressed = (word_pos as i32) * 256;

    for (limb_idx, &limb) in limbs.iter().enumerate() {
        let mut word = limb;
        while word != 0 {
            let bit = word.trailing_zeros() as i32;
            let compressed = base_compressed + (limb_idx as i32) * 64 + bit;
            ticks.push(compressed * tick_spacing);
            word &= word - 1; // 清除最低有效 1 位
        }
    }
    ticks
}

/// 运行时热补拉指定 V3 / Aerodrome Slipstream / Uniswap V4 池当前 Tick 周边的初始化 Tick 深度与安全边界（基于并发 Multicall3，仅 2 次 RPC）
pub async fn refresh_v3_pool_ticks<P: Provider + Clone>(
    provider: &P,
    protocol: DexProtocol,
    pool_address: Address,
    v4_pool_id: Option<B256>,
    tick_spacing: i32,
    current_tick: i32,
) -> Result<(BTreeMap<i32, i128>, (i32, i32))> {
    let compressed = current_tick.div_euclid(tick_spacing);
    let center_word = (compressed >> 8) as i16;
    let (max_per_side, word_radius) = tick_window_params_for_spacing(tick_spacing);
    let words = build_bitmap_word_window(center_word, word_radius);

    let bitmap_calls: Vec<IMulticall3::Call3> = words
        .iter()
        .map(|&w| match (protocol, v4_pool_id) {
            (DexProtocol::UniswapV4, Some(pool_id)) => mc_call(
                UNISWAP_V4_STATE_VIEW,
                IUniswapV4StateView::getTickBitmapCall {
                    poolId: pool_id,
                    tick: w,
                }
                .abi_encode(),
            ),
            (DexProtocol::AerodromeSlipstream, _) => mc_call(
                pool_address,
                IAerodromeCLPool::tickBitmapCall { wordPosition: w }.abi_encode(),
            ),
            _ => mc_call(
                pool_address,
                IUniswapV3Pool::tickBitmapCall { wordPosition: w }.abi_encode(),
            ),
        })
        .collect();

    let bm_res = multicall3_aggregate(provider, bitmap_calls).await?;
    let mut bitmaps = Vec::with_capacity(words.len());
    for (&w, r) in words.iter().zip(bm_res.iter()) {
        if r.success {
            let decoded = match protocol {
                DexProtocol::UniswapV4 => {
                    IUniswapV4StateView::getTickBitmapCall::abi_decode_returns(&r.returnData).ok()
                }
                DexProtocol::AerodromeSlipstream => {
                    IAerodromeCLPool::tickBitmapCall::abi_decode_returns(&r.returnData).ok()
                }
                _ => IUniswapV3Pool::tickBitmapCall::abi_decode_returns(&r.returnData).ok(),
            };
            bitmaps.push(decoded.map(|bm| (w, bm)));
        } else {
            bitmaps.push(None);
        }
    }

    let (target_ticks, Some(bounds)) = select_nearby_ticks_and_bounds(
        bitmaps,
        center_word,
        tick_spacing,
        current_tick,
        max_per_side,
    ) else {
        anyhow::bail!("center tickBitmap word {} failed for pool {:?}", center_word, pool_address);
    };

    let mut valid_ticks = Vec::with_capacity(target_ticks.len());
    let mut tick_calls = Vec::with_capacity(target_ticks.len());
    for t in target_ticks {
        let Ok(tick_i24) = I24::try_from(t) else {
            continue;
        };
        match (protocol, v4_pool_id) {
            (DexProtocol::UniswapV4, Some(pool_id)) => {
                tick_calls.push(mc_call(
                    UNISWAP_V4_STATE_VIEW,
                    IUniswapV4StateView::getTickInfoCall {
                        poolId: pool_id,
                        tick: tick_i24,
                    }
                    .abi_encode(),
                ));
            }
            (DexProtocol::AerodromeSlipstream, _) => {
                tick_calls.push(mc_call(
                    pool_address,
                    IAerodromeCLPool::ticksCall { tick: tick_i24 }.abi_encode(),
                ));
            }
            _ => {
                tick_calls.push(mc_call(
                    pool_address,
                    IUniswapV3Pool::ticksCall { tick: tick_i24 }.abi_encode(),
                ));
            }
        }
        valid_ticks.push(t);
    }

    let tick_res = multicall3_aggregate(provider, tick_calls).await?;
    let mut fresh_ticks = BTreeMap::new();
    for (&t, r) in valid_ticks.iter().zip(tick_res.iter()) {
        if !r.success {
            anyhow::bail!("ticks({}) subcall failed for pool {:?}", t, pool_address);
        }
        let liq_net_opt = match protocol {
            DexProtocol::UniswapV4 => {
                IUniswapV4StateView::getTickInfoCall::abi_decode_returns(&r.returnData)
                    .ok()
                    .filter(|info| info.liquidityGross > 0)
                    .map(|info| info.liquidityNet)
            }
            DexProtocol::AerodromeSlipstream => {
                IAerodromeCLPool::ticksCall::abi_decode_returns(&r.returnData)
                    .ok()
                    .filter(|info| info.initialized)
                    .map(|info| info.liquidityNet)
            }
            _ => IUniswapV3Pool::ticksCall::abi_decode_returns(&r.returnData)
                .ok()
                .filter(|info| info.initialized)
                .map(|info| info.liquidityNet),
        };
        if let Some(liq_net) = liq_net_opt {
            if liq_net != 0 {
                fresh_ticks.insert(t, liq_net);
            }
        }
    }

    Ok((fresh_ticks, bounds))
}

/// 当同块 Quoter 复核发现单池状态与链上出现显著漂移时，按最新块高定点拉取该池实时状态（`slot0/liquidity/reserves/fee` + V3 Tick），
/// 实现单池秒级自愈并杜绝因多路 WS 乱序或节点偶发丢包导致的持续假信号。
pub async fn resync_single_pool<P: Provider + Clone>(
    provider: &P,
    current: &DexPool,
) -> Result<(DexPool, u64)> {
    let synced_block = provider.get_block_number().await?;
    let pin_block = Some(BlockId::number(synced_block));
    let mut fresh = current.clone();

    match &mut fresh {
        DexPool::UniswapV2(v2) => match v2.protocol {
            DexProtocol::UniswapV2 => {
                let calls = vec![mc_call(
                    v2.address,
                    IUniswapV2Pair::getReservesCall {}.abi_encode(),
                )];
                let res = multicall3_aggregate_at_block(provider, calls, pin_block).await?;
                if res.len() == 1 && res[0].success {
                    let r = IUniswapV2Pair::getReservesCall::abi_decode_returns(&res[0].returnData)?;
                    v2.update_reserves(U256::from(r.reserve0), U256::from(r.reserve1));
                } else {
                    anyhow::bail!("UniV2 getReserves resync failed for {:?}", v2.address);
                }
            }
            DexProtocol::AerodromeV2 | DexProtocol::AerodromeStable => {
                let calls = vec![
                    mc_call(v2.address, IAerodromeV2Pool::metadataCall {}.abi_encode()),
                    mc_call(
                        AERODROME_V2_FACTORY,
                        IAerodromeV2Factory::getFeeCall {
                            pool: v2.address,
                            stable: v2.stable,
                        }
                        .abi_encode(),
                    ),
                ];
                let res = multicall3_aggregate_at_block(provider, calls, pin_block).await?;
                if res.len() == 2 && res[0].success {
                    let meta =
                        IAerodromeV2Pool::metadataCall::abi_decode_returns(&res[0].returnData)?;
                    v2.update_reserves(meta.r0, meta.r1);
                    if res[1].success {
                        if let Ok(raw_fee) =
                            IAerodromeV2Factory::getFeeCall::abi_decode_returns(&res[1].returnData)
                        {
                            if let Ok(fb) = u32::try_from(raw_fee) {
                                if fb < 10_000 {
                                    v2.fee_bps = fb;
                                }
                            }
                        }
                    }
                } else {
                    anyhow::bail!("AerodromeV2 metadata resync failed for {:?}", v2.address);
                }
            }
            _ => {}
        },
        DexPool::UniswapV3(v3) => {
            match v3.protocol {
                DexProtocol::UniswapV3 | DexProtocol::SushiV3 => {
                    let calls = vec![
                        mc_call(v3.address, IUniswapV3Pool::slot0Call {}.abi_encode()),
                        mc_call(v3.address, IUniswapV3Pool::liquidityCall {}.abi_encode()),
                    ];
                    let res = multicall3_aggregate_at_block(provider, calls, pin_block).await?;
                    if res.len() == 2 && res[0].success && res[1].success {
                        let s0 = IUniswapV3Pool::slot0Call::abi_decode_returns(&res[0].returnData)?;
                        let liq =
                            IUniswapV3Pool::liquidityCall::abi_decode_returns(&res[1].returnData)?;
                        v3.update_from_swap(U256::from(s0.sqrtPriceX96), liq, s0.tick.as_i32());
                    } else {
                        anyhow::bail!("UniV3 slot0/liquidity resync failed for {:?}", v3.address);
                    }
                }
                DexProtocol::PancakeV3 => {
                    let calls = vec![
                        mc_call(v3.address, IPancakeV3Pool::slot0Call {}.abi_encode()),
                        mc_call(v3.address, IPancakeV3Pool::liquidityCall {}.abi_encode()),
                    ];
                    let res = multicall3_aggregate_at_block(provider, calls, pin_block).await?;
                    if res.len() == 2 && res[0].success && res[1].success {
                        let s0 =
                            IPancakeV3Pool::slot0Call::abi_decode_returns(&res[0].returnData)?;
                        let liq =
                            IPancakeV3Pool::liquidityCall::abi_decode_returns(&res[1].returnData)?;
                        v3.update_from_swap(U256::from(s0.sqrtPriceX96), liq, s0.tick.as_i32());
                    } else {
                        anyhow::bail!(
                            "PancakeV3 slot0/liquidity resync failed for {:?}",
                            v3.address
                        );
                    }
                }
                DexProtocol::AerodromeSlipstream => {
                    let calls = vec![
                        mc_call(v3.address, IAerodromeCLPool::slot0Call {}.abi_encode()),
                        mc_call(v3.address, IAerodromeCLPool::liquidityCall {}.abi_encode()),
                        mc_call(
                            AERODROME_CL_FACTORY,
                            IAerodromeCLFactory::getSwapFeeCall { pool: v3.address }.abi_encode(),
                        ),
                    ];
                    let res = multicall3_aggregate_at_block(provider, calls, pin_block).await?;
                    if res.len() == 3 && res[0].success && res[1].success {
                        let s0 =
                            IAerodromeCLPool::slot0Call::abi_decode_returns(&res[0].returnData)?;
                        let liq = IAerodromeCLPool::liquidityCall::abi_decode_returns(
                            &res[1].returnData,
                        )?;
                        v3.update_from_swap(U256::from(s0.sqrtPriceX96), liq, s0.tick.as_i32());
                        if res[2].success {
                            if let Ok(fee) =
                                IAerodromeCLFactory::getSwapFeeCall::abi_decode_returns(
                                    &res[2].returnData,
                                )
                            {
                                let f = fee.to::<u32>();
                                if f < 1_000_000 {
                                    v3.fee_pips = f;
                                }
                            }
                        }
                    } else {
                        anyhow::bail!(
                            "AeroCL slot0/liquidity resync failed for {:?}",
                            v3.address
                        );
                    }
                }
                DexProtocol::UniswapV4 => {
                    let Some(pool_id) = v3.v4_pool_id else {
                        anyhow::bail!("missing v4_pool_id for {:?}", v3.address);
                    };
                    let calls = vec![
                        mc_call(
                            UNISWAP_V4_STATE_VIEW,
                            IUniswapV4StateView::getSlot0Call { poolId: pool_id }.abi_encode(),
                        ),
                        mc_call(
                            UNISWAP_V4_STATE_VIEW,
                            IUniswapV4StateView::getLiquidityCall { poolId: pool_id }.abi_encode(),
                        ),
                    ];
                    let res = multicall3_aggregate_at_block(provider, calls, pin_block).await?;
                    if res.len() == 2 && res[0].success && res[1].success {
                        let s0 = IUniswapV4StateView::getSlot0Call::abi_decode_returns(
                            &res[0].returnData,
                        )?;
                        let liq = IUniswapV4StateView::getLiquidityCall::abi_decode_returns(
                            &res[1].returnData,
                        )?;
                        v3.update_from_swap(U256::from(s0.sqrtPriceX96), liq, s0.tick.as_i32());
                        let f = s0.lpFee.to::<u32>();
                        if f < 1_000_000 {
                            v3.fee_pips = f;
                        }
                    } else {
                        anyhow::bail!("UniV4 getSlot0/getLiquidity resync failed for {:?}", v3.address);
                    }
                }
                _ => {}
            }

            if v3.tick_spacing > 0 {
                if let Ok((fresh_ticks, bounds)) = refresh_v3_pool_ticks(
                    provider,
                    v3.protocol,
                    v3.address,
                    v3.v4_pool_id,
                    v3.tick_spacing,
                    v3.tick,
                )
                .await
                {
                    v3.apply_refreshed_ticks_at(fresh_ticks, bounds, v3.tick);
                }
            }
        }
    }

    Ok((fresh, synced_block))
}

/// 根据多 word `tickBitmap` 结果筛选目标 Tick 并计算连续已覆盖的精确安全边界（供 UniV3 与 AeroCL 共用）。
/// 若 `center_word` 本身读取失败，直接返回 `(Vec::new(), None)`，绝不构造虚假安全边界。
fn select_nearby_ticks_and_bounds(
    bitmaps: Vec<Option<(i16, U256)>>,
    center_word: i16,
    tick_spacing: i32,
    current_tick: i32,
    max_ticks_per_side: usize,
) -> (Vec<i32>, Option<(i32, i32)>) {
    let mut ok_words: HashSet<i16> = HashSet::new();
    let mut all_ticks = Vec::new();
    for item in bitmaps.into_iter().flatten() {
        ok_words.insert(item.0);
        all_ticks.extend(extract_initialized_ticks_from_bitmap(
            item.0,
            item.1,
            tick_spacing,
        ));
    }

    if !ok_words.contains(&center_word) {
        return (Vec::new(), None);
    }

    // 仅采信从 center_word 向两侧连续成功读取的 word 边界，防止中间某 word 失败造成安全边界虚大
    let mut min_contiguous_word = center_word;
    while min_contiguous_word > i16::MIN && ok_words.contains(&(min_contiguous_word - 1)) {
        min_contiguous_word -= 1;
    }
    let mut max_contiguous_word = center_word;
    while max_contiguous_word < i16::MAX && ok_words.contains(&(max_contiguous_word + 1)) {
        max_contiguous_word += 1;
    }

    let min_word_tick = (min_contiguous_word as i32)
        .saturating_mul(256)
        .saturating_mul(tick_spacing);
    let max_word_tick = ((max_contiguous_word as i32)
        .saturating_add(1)
        .saturating_mul(256)
        .saturating_sub(1))
    .saturating_mul(tick_spacing);

    all_ticks.retain(|&t| t >= min_word_tick && t <= max_word_tick);
    all_ticks.sort_unstable();
    all_ticks.dedup();

    let left_ticks: Vec<i32> = all_ticks
        .iter()
        .copied()
        .filter(|&t| t <= current_tick)
        .rev()
        .take(max_ticks_per_side)
        .collect();
    let right_ticks: Vec<i32> = all_ticks
        .iter()
        .copied()
        .filter(|&t| t > current_tick)
        .take(max_ticks_per_side)
        .collect();

    let min_bound_raw = if left_ticks.len() == max_ticks_per_side {
        *left_ticks.last().unwrap_or(&current_tick)
    } else {
        min_word_tick
    };
    let max_bound_raw = if right_ticks.len() == max_ticks_per_side {
        *right_ticks.last().unwrap_or(&current_tick)
    } else {
        max_word_tick
    };
    let min_bound = min_bound_raw.clamp(MIN_TICK, current_tick);
    let max_bound = max_bound_raw.clamp(current_tick, MAX_TICK);

    let mut target_ticks = left_ticks;
    target_ticks.extend(right_ticks);
    (target_ticks, Some((min_bound, max_bound)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_initialized_ticks_from_bitmap_positive_and_negative() {
        // word_pos = 0, bit 0 and bit 2 set, tick_spacing = 10 => ticks 0 and 20
        let bm_pos = U256::from(1u64) | (U256::from(1u64) << 2);
        let ticks_pos = extract_initialized_ticks_from_bitmap(0, bm_pos, 10);
        assert_eq!(ticks_pos, vec![0, 20]);

        // word_pos = -1 (base_compressed = -256), bit 255 set => compressed = -1, tick = -1 * 10 = -10
        let bm_neg = U256::from(1u64) << 255;
        let ticks_neg = extract_initialized_ticks_from_bitmap(-1, bm_neg, 10);
        assert_eq!(ticks_neg, vec![-10]);
    }

    #[test]
    fn test_tick_window_scales_by_spacing_and_respects_contiguous_word_bounds() {
        assert_eq!(tick_window_params_for_spacing(1), (64, 2));
        assert_eq!(tick_window_params_for_spacing(10), (48, 1));
        assert_eq!(tick_window_params_for_spacing(60), (40, 1));
        assert_eq!(tick_window_params_for_spacing(200), (32, 1));

        // 模拟 tick_spacing=1 的 5-word 窗口：word -2 成功、word -1 缺失（RPC 失败）、word 0/1/2 成功
        // 连续左边界必须止步于 word 0（不可越过缺失的 word -1 误用 word -2），右边界可扩展至 word 2
        let bitmaps = vec![
            Some((-2, U256::from(1u64))), // 孤立远端 word，应被安全忽略
            None,                         // word -1 缺失
            Some((0, U256::from(1u64) << 10)),
            Some((1, U256::from(1u64) << 5)),
            Some((2, U256::ZERO)),
        ];
        let (ticks, bounds) = select_nearby_ticks_and_bounds(bitmaps, 0, 1, 10, 64);
        let (min_b, max_b) = bounds.expect("center word 0 succeeded");
        assert_eq!(min_b, 0); // word 0 起点
        assert_eq!(max_b, 3 * 256 - 1); // word 2 终点 (767)
        assert_eq!(ticks, vec![10, 256 + 5]);

        // center_word (0) 本身失败时必须返回 None，绝不伪造边界
        let missing_center = vec![Some((-1, U256::from(1u64))), None, Some((1, U256::from(1u64)))];
        let (t2, b2) = select_nearby_ticks_and_bounds(missing_center, 0, 1, 10, 64);
        assert!(t2.is_empty());
        assert!(b2.is_none());
    }

    #[test]
    fn test_build_v4_candidate_keys_includes_native_eth_and_erc20_tiers() {
        let keys = build_v4_candidate_keys(&[(WETH, USDC)]);
        // WETH/USDC 应同时生成 ERC20(WETH,USDC) 与 Native(ETH=0,USDC) 各 4 档 = 8 个无 Hook 候选键
        assert_eq!(keys.len(), 8);
        assert!(keys.iter().any(|k| k.is_native0() && k.currency1 == USDC));
        assert!(keys
            .iter()
            .any(|k| !k.is_native0() && k.currency0 == WETH && k.currency1 == USDC));
        // 验证 pack_meta_address 与合约 _unpackV4Meta 逐位对齐
        let native_key = keys
            .iter()
            .find(|k| k.is_native0() && k.fee == 500 && k.tick_spacing == 10)
            .unwrap();
        let meta = native_key.pack_meta_address();
        let b = meta.as_slice();
        assert_eq!(&b[0..3], &[0x00, 0x01, 0xf4]); // 500 = 0x0001f4
        assert_eq!(&b[3..6], &[0x00, 0x00, 0x0a]); // 10 = 0x00000a
        assert_eq!(b[6], 1); // isNative0 = true
    }

    #[test]
    fn test_prune_isolated_dynamic_tokens_removes_single_pool_token_keeps_multi_pool() {
        use alloy::primitives::address;
        let core = base_hub_tokens();
        let good_dyn = address!("1000000000000000000000000000000000000001");
        let isolated_dyn = address!("2000000000000000000000000000000000000002");

        let mut store = PoolStore::new();
        // good_dyn 有 2 个池（可跨所闭环）
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            address!("00000000000000000000000000000000000000a1"),
            WETH,
            good_dyn,
            U256::from(100u64),
            U256::from(100u64),
        )));
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            address!("00000000000000000000000000000000000000a2"),
            USDC,
            good_dyn,
            U256::from(100u64),
            U256::from(100u64),
        )));
        // isolated_dyn 仅 1 个池（无法闭环，应被自动裁剪）
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            address!("00000000000000000000000000000000000000b1"),
            WETH,
            isolated_dyn,
            U256::from(100u64),
            U256::from(100u64),
        )));

        let dropped = prune_isolated_dynamic_tokens(&mut store, &core);
        assert_eq!(dropped, 1);
        assert_eq!(store.len(), 2);
        assert!(store
            .get(&address!("00000000000000000000000000000000000000b1"))
            .is_none());
    }
}
