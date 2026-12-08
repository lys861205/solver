use std::collections::{BTreeMap, HashSet};

use alloy::primitives::{aliases::I24, aliases::U24, Address, Bytes, U256};
use alloy::providers::Provider;
use alloy::sol_types::SolCall;
use anyhow::Result;
use tracing::{debug, info, warn};

use crate::config::base_addresses::{
    AERO, AERODROME_CL_FACTORY, AERODROME_V2_FACTORY, BRETT, CBBTC, CBETH, DEGEN, EURC,
    GAS_PRICE_ORACLE, MORPHO, MULTICALL3, PANCAKE_V3_FACTORY, SUSHI_V3_FACTORY, TOSHI,
    UNISWAP_V2_FACTORY, UNISWAP_V3_FACTORY, USDBC, USDC, VIRTUAL, WELL, WETH, WSTETH,
};
use crate::dex::{DexPool, DexProtocol, Pool, UniV2Pool, UniV3Pool};
use crate::math::v3::{MAX_TICK, MIN_TICK};
use crate::rpc::abi::{
    IAerodromeCLFactory, IAerodromeCLPool, IAerodromeV2Factory, IAerodromeV2Pool, IGasPriceOracle,
    IMulticall3, IPancakeV3Pool, IUniswapV2Factory, IUniswapV2Pair, IUniswapV3Factory,
    IUniswapV3Pool,
};
use crate::rpc::store::PoolStore;

/// Uniswap V3 / SushiSwap V3 标准费率档位（pips: 0.01%, 0.05%, 0.30%, 1.00%）
const UNI_V3_FEE_TIERS: [u32; 4] = [100, 500, 3000, 10_000];

/// PancakeSwap V3 标准费率档位（pips: 0.01%, 0.05%, 0.25%, 1.00%）
const PANCAKE_V3_FEE_TIERS: [u32; 4] = [100, 500, 2500, 10_000];

/// Aerodrome Slipstream 标准 TickSpacing 档位（涵盖稳定币 1、主流币 50/100/200 及高波动 2000）
const AERO_CL_TICK_SPACINGS: [i32; 5] = [1, 50, 100, 200, 2000];

/// 每个 V3/Slipstream 池在当前 Tick 左右两侧各最多加载的已初始化 Tick 数（共最多 32 个，覆盖绝大多数套利深度）
const MAX_TICKS_PER_SIDE: usize = 16;

/// Multicall3 单批子调用上限（兼顾公共 RPC gas limit 与请求体积）
const MULTICALL_CHUNK_SIZE: usize = 120;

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

/// 分片执行 Multicall3 `aggregate3`（单批最多 `MULTICALL_CHUNK_SIZE` 个子调用，任意子调用 revert 不影响整批）
pub async fn multicall3_aggregate<P: Provider>(
    provider: &P,
    calls: Vec<IMulticall3::Call3>,
) -> Result<Vec<IMulticall3::Result>> {
    if calls.is_empty() {
        return Ok(Vec::new());
    }
    let mc = IMulticall3::new(MULTICALL3, provider);
    let mut results = Vec::with_capacity(calls.len());
    for chunk in calls.chunks(MULTICALL_CHUNK_SIZE) {
        let batch_res = mc.aggregate3(chunk.to_vec()).call().await?;
        results.extend(batch_res);
    }
    Ok(results)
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
pub async fn refresh_aerodrome_cl_fees<P: Provider>(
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
        (WETH, MORPHO),
        (USDC, MORPHO),
        (WETH, WELL),
        (USDC, WELL),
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
}

/// 通过 Multicall3 批量拉取白名单代币对对应的活跃池子与 V3/CL 周边 Tick 深度（将数百次串行 RPC 压缩至 ~10 次）
pub async fn load_initial_pools<P: Provider>(
    provider: &P,
    token_pairs: &[(Address, Address)],
) -> Result<PoolStore> {
    // -------------------- Phase 1: 批量工厂发现（Factory.getPair / getPool） --------------------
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

    let discovery_results = multicall3_aggregate(provider, discovery_calls).await?;
    let mut seen_pools: HashSet<Address> = HashSet::new();
    let mut discovered_pools: Vec<(Address, DiscoveredKind)> = Vec::new();

    for (kind, res) in discovery_meta.into_iter().zip(discovery_results.into_iter()) {
        if !res.success || res.returnData.len() < 32 {
            continue;
        }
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
        };
        if let Some(addr) = addr_opt {
            if !addr.is_zero() && seen_pools.insert(addr) {
                discovered_pools.push((addr, kind));
            }
        }
    }

    // -------------------- Phase 2: 批量拉取所有池子核心状态（Reserves / slot0 / liquidity） --------------------
    let mut state_calls: Vec<IMulticall3::Call3> = Vec::new();
    let mut state_spans: Vec<(Address, DiscoveredKind, usize, usize)> = Vec::new();

    for &(addr, kind) in &discovered_pools {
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
        }
        state_spans.push((addr, kind, start, state_calls.len()));
    }

    let state_results = multicall3_aggregate(provider, state_calls).await?;
    let mut store = PoolStore::new();
    let mut v3_tick_targets: Vec<(Address, DexProtocol, i32, i32)> = Vec::new();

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
                    let pool = UniV3Pool::new_with_protocol(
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
                            v3_tick_targets.push((addr, proto, tick_spacing, cur_tick));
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
                    let pool = UniV3Pool::new_aerodrome_cl(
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
                            v3_tick_targets.push((
                                addr,
                                DexProtocol::AerodromeSlipstream,
                                tick_spacing,
                                cur_tick,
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
                    let pool = UniV3Pool::new_with_protocol(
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
                            v3_tick_targets.push((
                                addr,
                                DexProtocol::PancakeV3,
                                tick_spacing,
                                cur_tick,
                            ));
                        }
                        store.upsert(DexPool::UniswapV3(pool));
                    }
                }
            }
        }
    }

    // -------------------- Phase 3: Multicall3 批量拉取全部 V3/CL 池周边 TickBitmap 与 ticks() --------------------
    if !v3_tick_targets.is_empty() {
        if let Err(e) = batch_load_v3_ticks_multicall(provider, &mut store, &v3_tick_targets).await
        {
            warn!(error = %e, "Batch Multicall3 V3 tick loading partially failed");
        }
    }

    info!(
        total_pools = store.len(),
        v3_cl_pools = v3_tick_targets.len(),
        "Initial Multicall3 pool sync completed (Uniswap + Aerodrome + PancakeV3 + SushiV3)"
    );
    Ok(store)
}

/// 通过 Multicall3 两阶段批量加载一组 V3/CL 池子的周边 Tick 深度与安全边界
async fn batch_load_v3_ticks_multicall<P: Provider>(
    provider: &P,
    store: &mut PoolStore,
    targets: &[(Address, DexProtocol, i32, i32)],
) -> Result<()> {
    // Stage 3a: 批量查所有池子的 left/center/right 3 个 tickBitmap word
    let mut bitmap_calls = Vec::with_capacity(targets.len() * 3);
    let mut bitmap_meta = Vec::with_capacity(targets.len());

    for &(addr, proto, tick_spacing, current_tick) in targets {
        let compressed = current_tick.div_euclid(tick_spacing);
        let center_word = (compressed >> 8) as i16;
        let left_word = center_word.saturating_sub(1);
        let right_word = center_word.saturating_add(1);
        let words = [left_word, center_word, right_word];
        let start = bitmap_calls.len();
        for w in words {
            let call_data = match proto {
                DexProtocol::AerodromeSlipstream => {
                    IAerodromeCLPool::tickBitmapCall { wordPosition: w }.abi_encode()
                }
                _ => IUniswapV3Pool::tickBitmapCall { wordPosition: w }.abi_encode(),
            };
            bitmap_calls.push(mc_call(addr, call_data));
        }
        bitmap_meta.push((addr, proto, tick_spacing, current_tick, left_word, center_word, right_word, start));
    }

    let bitmap_results = multicall3_aggregate(provider, bitmap_calls).await?;

    // Stage 3b: 解码全部 bitmap 并合并所有 ticks(int24) 查询进下一批 Multicall3
    let mut tick_calls: Vec<IMulticall3::Call3> = Vec::new();
    let mut pool_tick_spans: Vec<(Address, DexProtocol, (i32, i32), Vec<i32>, usize)> = Vec::new();

    for (addr, proto, tick_spacing, current_tick, left_word, center_word, right_word, start) in
        bitmap_meta
    {
        let words = [left_word, center_word, right_word];
        let mut bitmaps = Vec::with_capacity(3);
        for (offset, &w) in words.iter().enumerate() {
            let r = &bitmap_results[start + offset];
            if r.success {
                let decoded = match proto {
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

        let (target_ticks, bounds) = select_nearby_ticks_and_bounds(
            bitmaps,
            left_word,
            center_word,
            right_word,
            tick_spacing,
            current_tick,
        );

        let span_start = tick_calls.len();
        let mut valid_ticks = Vec::with_capacity(target_ticks.len());
        for t in target_ticks {
            let Ok(tick_i24) = I24::try_from(t) else {
                continue;
            };
            let call_data = match proto {
                DexProtocol::AerodromeSlipstream => {
                    IAerodromeCLPool::ticksCall { tick: tick_i24 }.abi_encode()
                }
                _ => IUniswapV3Pool::ticksCall { tick: tick_i24 }.abi_encode(),
            };
            tick_calls.push(mc_call(addr, call_data));
            valid_ticks.push(t);
        }
        pool_tick_spans.push((addr, proto, bounds, valid_ticks, span_start));
    }

    let tick_results = multicall3_aggregate(provider, tick_calls).await?;

    for (addr, proto, bounds, valid_ticks, span_start) in pool_tick_spans {
        let mut fresh_ticks = BTreeMap::new();
        for (idx, &t) in valid_ticks.iter().enumerate() {
            let r = &tick_results[span_start + idx];
            if !r.success {
                continue;
            }
            let liq_net_opt = match proto {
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
        if let Some(DexPool::UniswapV3(v3)) = store.get_mut(&addr) {
            v3.apply_refreshed_ticks(fresh_ticks, bounds);
        }
    }

    Ok(())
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

/// 运行时热补拉指定 V3 / Aerodrome Slipstream 池当前 Tick 周边的初始化 Tick 深度与安全边界（基于 Multicall3，仅 2 次 RPC）
pub async fn refresh_v3_pool_ticks<P: Provider>(
    provider: &P,
    protocol: DexProtocol,
    pool_address: Address,
    tick_spacing: i32,
    current_tick: i32,
) -> Result<(BTreeMap<i32, i128>, (i32, i32))> {
    let compressed = current_tick.div_euclid(tick_spacing);
    let center_word = (compressed >> 8) as i16;
    let left_word = center_word.saturating_sub(1);
    let right_word = center_word.saturating_add(1);
    let words = [left_word, center_word, right_word];

    let bitmap_calls: Vec<IMulticall3::Call3> = words
        .iter()
        .map(|&w| {
            let call_data = match protocol {
                DexProtocol::AerodromeSlipstream => {
                    IAerodromeCLPool::tickBitmapCall { wordPosition: w }.abi_encode()
                }
                _ => IUniswapV3Pool::tickBitmapCall { wordPosition: w }.abi_encode(),
            };
            mc_call(pool_address, call_data)
        })
        .collect();

    let bm_res = multicall3_aggregate(provider, bitmap_calls).await?;
    let mut bitmaps = Vec::with_capacity(3);
    for (&w, r) in words.iter().zip(bm_res.iter()) {
        if r.success {
            let decoded = match protocol {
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

    let (target_ticks, bounds) = select_nearby_ticks_and_bounds(
        bitmaps,
        left_word,
        center_word,
        right_word,
        tick_spacing,
        current_tick,
    );

    let mut valid_ticks = Vec::with_capacity(target_ticks.len());
    let mut tick_calls = Vec::with_capacity(target_ticks.len());
    for t in target_ticks {
        let Ok(tick_i24) = I24::try_from(t) else {
            continue;
        };
        let call_data = match protocol {
            DexProtocol::AerodromeSlipstream => {
                IAerodromeCLPool::ticksCall { tick: tick_i24 }.abi_encode()
            }
            _ => IUniswapV3Pool::ticksCall { tick: tick_i24 }.abi_encode(),
        };
        tick_calls.push(mc_call(pool_address, call_data));
        valid_ticks.push(t);
    }

    let tick_res = multicall3_aggregate(provider, tick_calls).await?;
    let mut fresh_ticks = BTreeMap::new();
    for (&t, r) in valid_ticks.iter().zip(tick_res.iter()) {
        if !r.success {
            continue;
        }
        let liq_net_opt = match protocol {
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

/// 根据 3 个 bitmap word 结果筛选目标 Tick 并计算精确安全边界（供 UniV3 与 AeroCL 共用）
fn select_nearby_ticks_and_bounds(
    bitmaps: Vec<Option<(i16, U256)>>,
    left_word: i16,
    center_word: i16,
    right_word: i16,
    tick_spacing: i32,
    current_tick: i32,
) -> (Vec<i32>, (i32, i32)) {
    let mut left_word_ok = false;
    let mut right_word_ok = false;
    let mut all_ticks = Vec::new();
    for item in bitmaps.into_iter().flatten() {
        if item.0 == left_word {
            left_word_ok = true;
        }
        if item.0 == right_word {
            right_word_ok = true;
        }
        all_ticks.extend(extract_initialized_ticks_from_bitmap(
            item.0,
            item.1,
            tick_spacing,
        ));
    }
    all_ticks.sort_unstable();
    all_ticks.dedup();

    let left_ticks: Vec<i32> = all_ticks
        .iter()
        .copied()
        .filter(|&t| t <= current_tick)
        .rev()
        .take(MAX_TICKS_PER_SIDE)
        .collect();
    let right_ticks: Vec<i32> = all_ticks
        .iter()
        .copied()
        .filter(|&t| t > current_tick)
        .take(MAX_TICKS_PER_SIDE)
        .collect();

    let min_bound_raw = if left_ticks.len() == MAX_TICKS_PER_SIDE {
        *left_ticks.last().unwrap_or(&current_tick)
    } else {
        let w = if left_word_ok { left_word } else { center_word } as i32;
        w.saturating_mul(256).saturating_mul(tick_spacing)
    };
    let max_bound_raw = if right_ticks.len() == MAX_TICKS_PER_SIDE {
        *right_ticks.last().unwrap_or(&current_tick)
    } else {
        let w = if right_word_ok { right_word } else { center_word } as i32;
        (w.saturating_add(1).saturating_mul(256).saturating_sub(1)).saturating_mul(tick_spacing)
    };
    let min_bound = min_bound_raw.clamp(MIN_TICK, current_tick);
    let max_bound = max_bound_raw.clamp(current_tick, MAX_TICK);

    let mut target_ticks = left_ticks;
    target_ticks.extend(right_ticks);
    (target_ticks, (min_bound, max_bound))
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
}
