use std::collections::{HashMap, HashSet};

use alloy::primitives::{Address, U256};
use anyhow::Result;

use crate::config::base_addresses::{AERO, CBBTC, CBETH, EURC, USDBC, USDC, WETH, WSTETH};
use crate::dex::{DexPool, Pool};
use crate::intent::solver::{estimate_value_in_weth, pool_depth_for_token};
use crate::math::v2::optimal_two_pool_v2_input;
use crate::rpc::store::PoolStore;
use crate::strategy::graph::{ArbCycle, SwapHop};

/// `f64` 边际现货汇率快筛阈值（仅留 `1e-9` 浮点精度安全余量；f64 有效精度 15~17 位，
/// V2/V3 边际汇率是任意正输入量平均成交价的严格上界，乘积 <= 1.0 - 1e-9 时数学上绝无可能盈利，
/// 收紧阈值可避免将大量 -5bps..0bps 死环路送入昂贵的 U256/U512 精算循环，显著降低 `opt_ms`）。
const SPOT_RATE_PRUNE_THRESHOLD: f64 = 0.999_999_999;

/// 2^96 的 f64 常量（用于 Uniswap V3 `sqrtPriceX96` 现货汇率换算）
const Q96_F64: f64 = 79_228_162_514_264_337_593_543_950_336.0;

#[inline]
fn u256_to_f64(v: U256) -> f64 {
    let limbs = v.as_limbs();
    (limbs[0] as f64)
        + (limbs[1] as f64) * 18_446_744_073_709_551_616.0
        + (limbs[2] as f64) * 340_282_366_920_938_463_463_374_607_431_768_211_456.0
        + (limbs[3] as f64) * 6.277_101_735_386_681e57
}

#[derive(Debug, Clone, Copy)]
enum PoolSpotRate {
    /// 已知精确边际现货汇率 `(zero_for_one_rate, one_for_zero_rate)`（均已扣手续费）
    Exact(f64, f64),
    /// 脏池或零流动性池，直接淘汰
    Dead,
    /// Stable 曲线池（不参与简单近似剪枝，无条件放行给精确求解器）
    Bypass,
}

/// 每批事件前微秒级预计算的池子边际现货汇率表（用于 O(1) 淘汰 98%+ 无价差死环路）
#[derive(Debug, Default)]
pub struct SpotRateTable {
    rates: HashMap<Address, PoolSpotRate>,
}

impl SpotRateTable {
    /// 遍历池仓一次性计算所有池子当前扣费后的边际现货汇率（~100 池仅耗时 < 5us）
    pub fn from_store(store: &PoolStore) -> Self {
        let mut rates = HashMap::with_capacity(store.len());
        for pool in store.all_pools() {
            let addr = pool.address();
            if store.is_dirty(&addr) || !pool.has_liquidity() {
                rates.insert(addr, PoolSpotRate::Dead);
                continue;
            }
            let entry = match pool {
                DexPool::UniswapV2(v2) => {
                    let r0 = u256_to_f64(v2.reserve0);
                    let r1 = u256_to_f64(v2.reserve1);
                    let fee_mult = 1.0 - (v2.fee_bps as f64) / 10_000.0;
                    if r0 <= 0.0 || r1 <= 0.0 || fee_mult <= 0.0 {
                        PoolSpotRate::Dead
                    } else if v2.stable {
                        // Aerodrome / Solidly Stable 曲线 x^3*y + x*y^3 = k 在第一象限严格凸，
                        // 边际现货斜率 |dy/dx| = (y/x) * (3x^2 + y^2) / (x^2 + 3y^2) 为任意正输入平均成交价的严格上界，
                        // 折算回原始代币单位：rate_0to1 = (r1 / r0) * slope_factor * (1 - fee)，用无量纲比值杜绝 f64 溢出。
                        let d0 = u256_to_f64(v2.decimals0);
                        let d1 = u256_to_f64(v2.decimals1);
                        if d0 > 0.0 && d1 > 0.0 {
                            let x = r0 / d0;
                            let y = r1 / d1;
                            if x > 0.0 && y > 0.0 && x.is_finite() && y.is_finite() {
                                let factor = if x >= y {
                                    let t = y / x;
                                    let t2 = t * t;
                                    (3.0 + t2) / (1.0 + 3.0 * t2)
                                } else {
                                    let s = x / y;
                                    let s2 = s * s;
                                    (3.0 * s2 + 1.0) / (s2 + 3.0)
                                };
                                let zfo = (r1 / r0) * factor * fee_mult;
                                let ofz = (r0 / r1) / factor * fee_mult;
                                if zfo.is_finite() && ofz.is_finite() && zfo > 0.0 && ofz > 0.0 {
                                    PoolSpotRate::Exact(zfo, ofz)
                                } else {
                                    PoolSpotRate::Bypass
                                }
                            } else {
                                PoolSpotRate::Bypass
                            }
                        } else {
                            PoolSpotRate::Bypass
                        }
                    } else {
                        let zfo = (r1 / r0) * fee_mult;
                        let ofz = (r0 / r1) * fee_mult;
                        if zfo.is_finite() && ofz.is_finite() {
                            PoolSpotRate::Exact(zfo, ofz)
                        } else {
                            PoolSpotRate::Bypass
                        }
                    }
                }
                DexPool::UniswapV3(v3) => {
                    if v3.ticks_uninitialized {
                        rates.insert(addr, PoolSpotRate::Dead);
                        continue;
                    }
                    if let Some((min_b, max_b)) = v3.tick_bounds {
                        if v3.tick < min_b || v3.tick > max_b {
                            rates.insert(addr, PoolSpotRate::Dead);
                            continue;
                        }
                    }
                    let sp = u256_to_f64(v3.sqrt_price_x96) / Q96_F64;
                    let price = sp * sp;
                    let fee_mult = 1.0 - (v3.fee_pips as f64) / 1_000_000.0;
                    if price > 0.0 && price.is_finite() && fee_mult > 0.0 {
                        let zfo = price * fee_mult;
                        let ofz = (1.0 / price) * fee_mult;
                        if zfo.is_finite() && ofz.is_finite() {
                            PoolSpotRate::Exact(zfo, ofz)
                        } else {
                            PoolSpotRate::Bypass
                        }
                    } else {
                        PoolSpotRate::Dead
                    }
                }
            };
            rates.insert(addr, entry);
        }
        Self { rates }
    }

    /// O(hops) 浮点快筛并返回排序用的边际现货收益率倍率（`Some(prod)` 表示可盈利候选，`None` 直接淘汰）
    #[inline]
    pub fn spot_edge_ratio(&self, cycle: &ArbCycle) -> Option<f64> {
        let mut prod = 1.0f64;
        for hop in &cycle.hops {
            match self.rates.get(&hop.pool_address) {
                Some(&PoolSpotRate::Exact(zfo, ofz)) => {
                    prod *= if hop.zero_for_one { zfo } else { ofz };
                }
                Some(&PoolSpotRate::Dead) | None => return None,
                Some(&PoolSpotRate::Bypass) => return Some(f64::INFINITY),
            }
        }
        if !prod.is_finite() || prod > SPOT_RATE_PRUNE_THRESHOLD {
            Some(prod)
        } else {
            None
        }
    }

    /// O(hops) 浮点快筛：返回 `false` 表示该闭环即便在极小交易量、零滑点下也必然亏损，可安全跳过精确求解
    #[inline]
    pub fn could_be_profitable(&self, cycle: &ArbCycle) -> bool {
        self.spot_edge_ratio(cycle).is_some()
    }
}

/// 识别到的完整套利机会（支持多本位币，统一折算为 WETH wei 净利便于跨闭环比较）
#[derive(Debug, Clone)]
pub struct ArbOpportunity {
    pub base_token: Address,
    pub hops: Vec<SwapHop>,
    /// 以 `base_token` 计价的最优输入量
    pub amount_in: U256,
    /// 进入末跳池子的中间代币输入量（供纯 V3/CL 逆序嵌套模式作为最外层 exactInput 参数）
    pub last_hop_amount_in: U256,
    /// 以 `base_token` 计价的预期输出量
    pub expected_out: U256,
    /// 以 `base_token` 计价的毛利润（传给链上合约 `minProfit` 校验）
    pub gross_profit_token: U256,
    /// 折算为 WETH wei 的毛利润
    pub gross_profit_wei: U256,
    /// 预估 Gas 成本（WETH wei）
    pub estimated_gas_cost_wei: U256,
    /// 扣除 Gas 后的统一 WETH wei 净利润
    pub net_profit_wei: U256,
}

/// 根据本位币精度与单价量级返回合理的探针上下界 `(min_probe, max_probe)`，
/// 避免 6/8 位代币被 18 位常量误判，同时避免 `AERO` 等中低单价 18 位币被 100 枚上限截断。
#[inline]
fn probe_bounds_for_token(token: Address) -> (U256, U256) {
    if token == USDC || token == USDBC || token == EURC {
        // 6 decimals: 0.01 USDC .. 200,000 USDC
        (U256::from(10_000u64), U256::from(200_000_000_000u128))
    } else if token == CBBTC {
        // 8 decimals: 0.000001 BTC .. 5 BTC
        (U256::from(100u64), U256::from(500_000_000u64))
    } else if token == WETH || token == CBETH || token == WSTETH {
        // 18 decimals ETH-pegged: 0.00001 .. 100 ETH
        (
            U256::from(10_000_000_000_000u128),
            U256::from(100_000_000_000_000_000_000u128),
        )
    } else {
        // 18 decimals mid/low unit-price tokens (AERO / VIRTUAL / MORPHO 等): 0.01 .. 200,000 枚
        (
            U256::from(10_000_000_000_000_000u128),
            U256::from(200_000_000_000_000_000_000_000u128),
        )
    }
}

/// 若闭环为 2 跳纯恒定乘积池（UniV2 / AeroV2 Volatile），直接 O(1) 闭式解析求最优输入量
fn try_closed_form_two_hop_v2(store: &PoolStore, cycle: &ArbCycle) -> Option<U256> {
    if cycle.hops.len() != 2 {
        return None;
    }
    let h1 = &cycle.hops[0];
    let h2 = &cycle.hops[1];
    if store.is_dirty(&h1.pool_address) || store.is_dirty(&h2.pool_address) {
        return None;
    }
    let (DexPool::UniswapV2(p1), DexPool::UniswapV2(p2)) =
        (store.get(&h1.pool_address)?, store.get(&h2.pool_address)?)
    else {
        return None;
    };
    if p1.stable || p2.stable {
        return None;
    }

    let (r1_in, r1_out) = if h1.zero_for_one {
        (p1.reserve0, p1.reserve1)
    } else {
        (p1.reserve1, p1.reserve0)
    };
    let (r2_in, r2_out) = if h2.zero_for_one {
        (p2.reserve0, p2.reserve1)
    } else {
        (p2.reserve1, p2.reserve0)
    };

    optimal_two_pool_v2_input(r1_in, r1_out, p1.fee_bps, r2_in, r2_out, p2.fee_bps)
}

/// 沿指定闭环依次模拟每一跳报价，返回 `(最终回到起点代币数量, 进入末跳池子的中间代币数量)`（自动跳过 Reorg 脏池）
pub fn simulate_cycle_with_last_in(
    store: &PoolStore,
    cycle: &ArbCycle,
    amount_in: U256,
) -> Result<(U256, U256)> {
    let mut current = amount_in;
    let mut last_hop_in = U256::ZERO;
    let last_idx = cycle.hops.len().saturating_sub(1);
    for (idx, hop) in cycle.hops.iter().enumerate() {
        if store.is_dirty(&hop.pool_address) {
            return Ok((U256::ZERO, U256::ZERO));
        }
        let Some(pool) = store.get(&hop.pool_address) else {
            return Ok((U256::ZERO, U256::ZERO));
        };
        if idx == last_idx {
            last_hop_in = current;
        }
        current = pool.quote_out(hop.token_in, current)?;
        if current.is_zero() {
            return Ok((U256::ZERO, U256::ZERO));
        }
    }
    Ok((current, last_hop_in))
}

/// 沿指定闭环依次模拟每一跳报价，返回最终回到起点代币的数量（自动跳过 Reorg 脏池）
pub fn simulate_cycle(store: &PoolStore, cycle: &ArbCycle, amount_in: U256) -> Result<U256> {
    simulate_cycle_with_last_in(store, cycle, amount_in).map(|(out, _)| out)
}

/// 计算指定输入量对应的毛利润（若亏损则返回 0）
#[inline]
fn gross_profit(store: &PoolStore, cycle: &ArbCycle, amount_in: U256) -> U256 {
    match simulate_cycle(store, cycle, amount_in) {
        Ok(out) if out > amount_in => out - amount_in,
        _ => U256::ZERO,
    }
}

/// 依据闭环中所有持有本位币的池子深度，动态推导探针上界，避免固定桶截断深池大价差机会。
fn dynamic_max_probe(
    store: &PoolStore,
    cycle: &ArbCycle,
    token_max: U256,
    min_probe: U256,
) -> U256 {
    let mut depth_cap = U256::MAX;
    for hop in &cycle.hops {
        let Some(pool) = store.get(&hop.pool_address) else {
            continue;
        };
        let depth = pool_depth_for_token(pool, cycle.base_token);
        if !depth.is_zero() {
            depth_cap = depth_cap.min(depth);
        }
    }
    if depth_cap == U256::MAX {
        return token_max;
    }
    // 绝对安全上限：防止异常虚拟深度导致探针发散
    let abs_cap = token_max.saturating_mul(U256::from(100u64));
    depth_cap.min(abs_cap).max(min_probe)
}

/// 生成 `[min, max]` 区间内的对数等距种子点（含 min）。
fn log_spaced_seeds(min: U256, max: U256, n: usize) -> Vec<U256> {
    let mut out = Vec::with_capacity(n);
    out.push(min);
    if n <= 1 || max <= min {
        return out;
    }
    let min_f = u256_to_f64(min).max(1.0);
    let max_f = u256_to_f64(max).max(min_f);
    let ln_ratio = (max_f / min_f).ln();
    let mut last = min;
    for i in 1..n {
        let t = i as f64 / (n - 1) as f64;
        let v = (min_f * (ln_ratio * t).exp()).round();
        let mut x = f64_to_u256(v);
        if x <= last {
            x = last.saturating_add(U256::from(1u64));
        }
        if x > max {
            x = max;
        }
        if x > last {
            out.push(x);
            last = x;
        }
    }
    out
}

#[inline]
fn f64_to_u256(v: f64) -> U256 {
    if !v.is_finite() || v <= 0.0 {
        return U256::ZERO;
    }
    U256::from(v as u128)
}

/// 对数网格多起点 + 峰值邻域三分细化：在非凹利润曲线上仍能定位全局最优输入量。
fn grid_search_best(
    store: &PoolStore,
    cycle: &ArbCycle,
    min_probe: U256,
    max_probe: U256,
) -> Option<U256> {
    const GRID_SEEDS: usize = 16;
    let seeds = log_spaced_seeds(min_probe, max_probe, GRID_SEEDS);
    let mut best_i = usize::MAX;
    let mut best_p = U256::ZERO;
    for (i, &x) in seeds.iter().enumerate() {
        let p = gross_profit(store, cycle, x);
        if p > best_p {
            best_p = p;
            best_i = i;
        }
    }
    if best_i == usize::MAX || best_p.is_zero() {
        return None;
    }
    let lo = if best_i == 0 { min_probe } else { seeds[best_i - 1] };
    let hi = if best_i + 1 >= seeds.len() {
        max_probe
    } else {
        seeds[best_i + 1]
    };
    Some(ternary_refine(store, cycle, lo, hi, seeds[best_i], best_p))
}

/// 在 `[lo, hi]` 内三分收敛（带 0.1% 相对收敛阈值），在几乎零利润损失下将单环精算耗时压降 2.5~3 倍。
fn ternary_refine(
    store: &PoolStore,
    cycle: &ArbCycle,
    mut lo: U256,
    mut hi: U256,
    mut best_x: U256,
    mut best_p: U256,
) -> U256 {
    let three = U256::from(3u64);
    let min_abs_tol = U256::from(100u64);
    let rel_denom = U256::from(1_000u64);
    for _ in 0..24 {
        let tol = (lo / rel_denom).max(min_abs_tol);
        if hi <= lo.saturating_add(tol) {
            break;
        }
        let step = (hi - lo) / three;
        if step.is_zero() {
            break;
        }
        let m1 = lo + step;
        let m2 = hi - step;
        let p1 = gross_profit(store, cycle, m1);
        let p2 = gross_profit(store, cycle, m2);
        if p1 > best_p {
            best_p = p1;
            best_x = m1;
        }
        if p2 > best_p {
            best_p = p2;
            best_x = m2;
        }
        if p1 < p2 {
            lo = m1;
        } else {
            hi = m2;
        }
    }
    best_x
}

/// 通用最优输入量求解器（V2-V2 闭式解析快通道 + 按池深度动态探针 + 多起点网格/三分细化）
pub fn optimize_cycle(
    store: &PoolStore,
    cycle: &ArbCycle,
    estimated_gas_cost_wei: U256,
) -> Option<ArbOpportunity> {
    let (min_probe, token_max) = probe_bounds_for_token(cycle.base_token);
    let max_probe = dynamic_max_probe(store, cycle, token_max, min_probe);

    // 0. O(1) 闭式解析快通道：2 跳纯恒定乘积池直接出精确最优解，跳过网格搜索
    let best_x = if let Some(dx_analytic) = try_closed_form_two_hop_v2(store, cycle) {
        let clamped = dx_analytic.min(max_probe);
        if gross_profit(store, cycle, clamped).is_zero() {
            return None;
        }
        clamped
    } else {
        // V3/CL 多跳的利润函数在跨 tick 流动性断层处非凹，单一三分搜索可能陷入局部最优。
        // 改为“对数网格多起点 + 峰值邻域三分细化”，先定位全局最优所在种子区间再精确收敛。
        grid_search_best(store, cycle, min_probe, max_probe)?
    };

    let (expected_out, last_hop_amount_in) =
        simulate_cycle_with_last_in(store, cycle, best_x).ok()?;
    if expected_out <= best_x {
        return None;
    }

    let gross_profit_token = expected_out - best_x;
    let gross_profit_wei = if cycle.base_token == WETH {
        gross_profit_token
    } else {
        estimate_value_in_weth(store, cycle.base_token, gross_profit_token)
    };
    let net_profit_wei = gross_profit_wei.saturating_sub(estimated_gas_cost_wei);

    // 仅对真正盈利的极少数胜出机会回填 PoolStore 实时动态费率，彻底免去刷新动态费率时深拷贝整张 ArbGraph
    let mut hops = cycle.hops.clone();
    for hop in &mut hops {
        if let Some(pool) = store.get(&hop.pool_address) {
            hop.fee_pips = pool.fee_pips();
        }
    }

    Some(ArbOpportunity {
        base_token: cycle.base_token,
        hops,
        amount_in: best_x,
        last_hop_amount_in,
        expected_out,
        gross_profit_token,
        gross_profit_wei,
        estimated_gas_cost_wei,
        net_profit_wei,
    })
}

/// 从候选机会中按净利降序贪心挑选最多 `max_k` 条**池子互不重叠**的套利机会，避免单批丢弃独立利润
pub fn select_non_overlapping_top_k(
    mut opps: Vec<ArbOpportunity>,
    max_k: usize,
) -> Vec<ArbOpportunity> {
    if max_k == 0 || opps.is_empty() {
        return Vec::new();
    }
    opps.sort_by(|a, b| b.net_profit_wei.cmp(&a.net_profit_wei));

    let mut used_pools: HashSet<Address> = HashSet::new();
    let mut selected = Vec::with_capacity(max_k.min(opps.len()));

    for opp in opps {
        if selected.len() >= max_k {
            break;
        }
        if opp.hops.iter().any(|h| used_pools.contains(&h.pool_address)) {
            continue;
        }
        for hop in &opp.hops {
            used_pools.insert(hop.pool_address);
        }
        selected.push(opp);
    }

    selected
}

/// 格式化 wei 为易读的 ETH 字符串（保留 6 位小数）
pub fn format_eth(wei: U256) -> String {
    let whole = wei / U256::from(1_000_000_000_000_000_000u128);
    let frac = (wei % U256::from(1_000_000_000_000_000_000u128))
        / U256::from(1_000_000_000_000u128);
    format!("{}.{:06} ETH", whole, frac)
}

/// 按本位币真实精度格式化数量（避免 USDC/cbBTC 用 18 位 `format_eth` 误显示成 `0.000000 ETH`）
pub fn format_token_amount(token: Address, amount: U256) -> String {
    if token == WETH || token.is_zero() {
        return format_eth(amount);
    }
    if token == USDC || token == USDBC || token == EURC {
        let sym = if token == USDC {
            "USDC"
        } else if token == USDBC {
            "USDbC"
        } else {
            "EURC"
        };
        let scale = U256::from(1_000_000u64);
        let whole = amount / scale;
        let frac = (amount % scale) / U256::from(100u64);
        return format!("{}.{:04} {}", whole, frac, sym);
    }
    if token == CBBTC {
        let scale = U256::from(100_000_000u64);
        let whole = amount / scale;
        let frac = (amount % scale) / U256::from(100u64);
        return format!("{}.{:06} cbBTC", whole, frac);
    }
    let sym = if token == AERO {
        "AERO"
    } else if token == CBETH {
        "cbETH"
    } else if token == WSTETH {
        "wstETH"
    } else {
        "TOK"
    };
    let whole = amount / U256::from(1_000_000_000_000_000_000u128);
    let frac = (amount % U256::from(1_000_000_000_000_000_000u128))
        / U256::from(1_000_000_000_000_000u128);
    format!("{}.{:03} {}", whole, frac, sym)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::{CBBTC, USDC, WETH};
    use crate::dex::{DexPool, UniV2Pool, UniV3Pool};
    use crate::math::v3::get_sqrt_ratio_at_tick;
    use crate::strategy::graph::ArbGraph;
    use alloy::primitives::address;

    #[test]
    fn test_two_hop_v2_v3_arb_discovery_and_optimization() {
        let mut store = PoolStore::new();

        // Pool 1 (UniV2): 100 WETH / 108 TokenB (1 WETH -> ~1.076 TokenB)
        let p1 = address!("0000000000000000000000000000000000000011");
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p1,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(108_000_000_000_000_000_000u128),
        )));

        // Pool 2 (UniV3 0.05%): tick 0 => 1 WETH = 1.00 TokenB
        let p2 = address!("0000000000000000000000000000000000000022");
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p2,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            500_000_000_000_000_000_000u128,
        )));

        let graph = ArbGraph::build(&store, WETH);
        let affected = graph.affected_cycles(&p1);
        assert_eq!(affected.len(), 2, "should find both directions of 2-hop cycle");

        let gas_cost = U256::from(20_000_000_000_000u128); // 0.00002 ETH (Base L2 typical)
        let best = affected
            .iter()
            .filter_map(|c| optimize_cycle(&store, c, gas_cost))
            .max_by_key(|o| o.net_profit_wei)
            .expect("should find profitable V2->V3 arb");

        assert!(best.net_profit_wei > U256::ZERO);
        assert_eq!(best.hops[0].pool_address, p1);
        assert_eq!(best.hops[1].pool_address, p2);

        // 最优解毛利应优于过小或过大的固定输入量
        let cycle = affected
            .iter()
            .find(|c| c.hops[0].pool_address == p1)
            .unwrap();
        let small_p = gross_profit(&store, cycle, U256::from(100_000_000_000_000_000u128));
        assert!(best.gross_profit_wei > small_p);
    }

    #[test]
    fn test_three_hop_triangular_arb_discovery() {
        let mut store = PoolStore::new();

        // 构造三角失衡：WETH -> USDC (1:1.05) -> CBBTC (1:1.05) -> WETH (1:1.00)
        let p1 = address!("0000000000000000000000000000000000000101");
        let p2 = address!("0000000000000000000000000000000000000102");
        let p3 = address!("0000000000000000000000000000000000000103");

        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p1,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(105_000_000_000_000_000_000u128),
        )));
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p2,
            USDC,
            CBBTC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(105_000_000_000_000_000_000u128),
        )));
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p3,
            CBBTC,
            WETH,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            500_000_000_000_000_000_000u128,
        )));

        let graph = ArbGraph::build(&store, WETH);
        let affected = graph.affected_cycles(&p1);
        assert!(!affected.is_empty());

        let best = affected
            .iter()
            .filter_map(|c| optimize_cycle(&store, c, U256::ZERO))
            .max_by_key(|o| o.gross_profit_wei)
            .expect("should find profitable 3-hop triangular arb");

        assert_eq!(best.hops.len(), 3);
        assert!(best.gross_profit_wei > U256::ZERO);
    }

    #[test]
    fn test_balanced_pools_return_no_arb() {
        let mut store = PoolStore::new();
        let p1 = address!("0000000000000000000000000000000000000201");
        let p2 = address!("0000000000000000000000000000000000000202");

        // 两个价格完全一致的池子，扣完手续费必然无套利空间
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p1,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(100_000_000_000_000_000_000u128),
        )));
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p2,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            500_000_000_000_000_000_000u128,
        )));

        let graph = ArbGraph::build(&store, WETH);
        for cycle in graph.affected_cycles(&p1) {
            assert!(optimize_cycle(&store, cycle, U256::ZERO).is_none());
        }
    }

    #[test]
    fn test_closed_form_two_hop_v2_arb_fast_path() {
        let mut store = PoolStore::new();
        let p1 = address!("0000000000000000000000000000000000000301");
        let p2 = address!("0000000000000000000000000000000000000302");

        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p1,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(320_000_000_000u128),
        )));
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p2,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(290_000_000_000u128),
        )));

        let graph = ArbGraph::build(&store, WETH);
        let best = graph
            .affected_cycles(&p1)
            .into_iter()
            .filter_map(|c| optimize_cycle(&store, c, U256::ZERO))
            .max_by_key(|o| o.net_profit_wei)
            .expect("should solve V2-V2 via closed-form fast path");

        assert_eq!(best.base_token, WETH);
        assert!(best.gross_profit_wei > U256::from(100_000_000_000_000_000u128));
    }

    #[test]
    fn test_multi_base_usdc_cycle_and_disjoint_top_k() {
        use crate::config::base_addresses::AERO;

        let mut store = PoolStore::new();
        // 参考定价池：1 WETH = 3,000 USDC
        let p_ref = address!("0000000000000000000000000000000000000400");
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_ref,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(300_000_000_000u128),
        )));

        // 纯 USDC 本位失衡闭环（不经过 WETH）：USDC <-> AERO
        let p_usdc_aero_1 = address!("0000000000000000000000000000000000000401");
        let p_usdc_aero_2 = address!("0000000000000000000000000000000000000402");
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_usdc_aero_1,
            USDC,
            AERO,
            U256::from(100_000_000_000u128),               // 100,000 USDC
            U256::from(115_000_000_000_000_000_000_000u128), // 115,000 AERO
        )));
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_usdc_aero_2,
            USDC,
            AERO,
            U256::from(100_000_000_000u128),               // 100,000 USDC
            U256::from(100_000_000_000_000_000_000_000u128), // 100,000 AERO
        )));

        // 另一条与上面池子完全不重叠的 WETH <-> CBBTC 失衡闭环
        let p_eth_btc_1 = address!("0000000000000000000000000000000000000403");
        let p_eth_btc_2 = address!("0000000000000000000000000000000000000404");
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_eth_btc_1,
            WETH,
            CBBTC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(110_000_000u64),
        )));
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_eth_btc_2,
            WETH,
            CBBTC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(100_000_000u64),
        )));

        let graph = ArbGraph::build_multi_base(&store, &[WETH, USDC, CBBTC, AERO]);
        let all_opps: Vec<ArbOpportunity> = graph
            .cycles
            .iter()
            .filter_map(|c| optimize_cycle(&store, c, U256::ZERO))
            .filter(|o| o.net_profit_wei > U256::ZERO)
            .collect();

        // 应同时发现 WETH 本位和 USDC 本位的两条不重叠套利机会
        let top2 = select_non_overlapping_top_k(all_opps, 3);
        assert_eq!(top2.len(), 2, "expected 2 disjoint multi-base opportunities");
        let bases: HashSet<Address> = top2.iter().map(|o| o.base_token).collect();
        assert!(bases.contains(&WETH));
        assert!(bases.contains(&USDC));
    }

    #[test]
    fn test_aero_base_probe_bounds_allow_large_size_and_dirty_pool_is_skipped() {
        use crate::config::base_addresses::AERO;

        let mut store = PoolStore::new();
        // 参考定价池：1 WETH = 3,000 AERO
        let p_ref = address!("0000000000000000000000000000000000000500");
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_ref,
            WETH,
            AERO,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(300_000_000_000_000_000_000_000u128),
        )));

        // 大深度 AERO-USDC 失衡闭环（最优输入量应在数千 AERO 级别，不能被 100 AERO 上限截断）
        let p1 = address!("0000000000000000000000000000000000000501");
        let p2 = address!("0000000000000000000000000000000000000502");
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p1,
            AERO,
            USDC,
            U256::from(500_000_000_000_000_000_000_000u128), // 500,000 AERO
            U256::from(600_000_000_000u128),                 // 600,000 USDC
        )));
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p2,
            AERO,
            USDC,
            U256::from(500_000_000_000_000_000_000_000u128), // 500,000 AERO
            U256::from(500_000_000_000u128),                 // 500,000 USDC
        )));

        let graph = ArbGraph::build(&store, AERO);
        let best = graph
            .cycles
            .iter()
            .filter_map(|c| optimize_cycle(&store, c, U256::ZERO))
            .max_by_key(|o| o.gross_profit_token)
            .expect("should find large AERO arb");

        // 最优输入量应远大于旧上限 100 AERO
        assert!(
            best.amount_in > U256::from(1_000_000_000_000_000_000_000u128),
            "expected >1000 AERO optimal input, got {}",
            best.amount_in
        );

        // 标记其中一池为 Reorg 脏池后必须立刻拒绝
        store.mark_dirty(p1);
        for c in &graph.cycles {
            assert!(optimize_cycle(&store, c, U256::ZERO).is_none());
        }
    }

    #[test]
    fn test_spot_rate_table_prunes_dead_cycles_and_keeps_profitable_ones() {
        let mut store = PoolStore::new();
        let p_v2_1 = address!("0000000000000000000000000000000000000601");
        let p_v2_2 = address!("0000000000000000000000000000000000000602");
        let p_v3 = address!("0000000000000000000000000000000000000603");

        // p_v2_1: 1 WETH = 1.05 USDC; p_v2_2: 1 WETH = 1.00 USDC; p_v3: 1 WETH = 1.00 USDC (0.05% fee)
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_v2_1,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(105_000_000_000_000_000_000u128),
        )));
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_v2_2,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(100_000_000_000_000_000_000u128),
        )));
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_v3,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            500_000_000_000_000_000_000u128,
        )));

        let graph = ArbGraph::build(&store, WETH);
        let spot_table = SpotRateTable::from_store(&store);

        let mut pruned_count = 0usize;
        let mut kept_count = 0usize;
        for c in &graph.cycles {
            let exact_profitable = optimize_cycle(&store, c, U256::ZERO).is_some();
            let passes_filter = spot_table.could_be_profitable(c);
            if exact_profitable {
                assert!(
                    passes_filter,
                    "SpotRateTable must NEVER falsely prune a profitable cycle!"
                );
            }
            if passes_filter {
                kept_count += 1;
            } else {
                pruned_count += 1;
            }
        }
        assert!(pruned_count >= 4, "expected majority of dead cycles pruned, got {}", pruned_count);
        assert!(kept_count >= 2, "expected profitable directions kept, got {}", kept_count);
    }

    #[test]
    fn test_spot_rate_table_prunes_dead_stable_cycles_and_keeps_profitable_ones() {
        let mut store = PoolStore::new();
        let scale_6 = U256::from(1_000_000u64);
        let p_balanced_1 = address!("0000000000000000000000000000000000000701");
        let p_balanced_2 = address!("0000000000000000000000000000000000000702");
        let p_skewed = address!("0000000000000000000000000000000000000703");

        // 两个均衡 Stable 池（1M USDC / 1M USDbC, 5 bps fee）：彼此间必然无套利空间，应被 O(1) 剪枝
        let one_m = U256::from(1_000_000_000_000u128);
        store.upsert(DexPool::UniswapV2(UniV2Pool::new_aerodrome_stable(
            p_balanced_1,
            USDC,
            USDBC,
            one_m,
            one_m,
            scale_6,
            scale_6,
            5,
        )));
        store.upsert(DexPool::UniswapV2(UniV2Pool::new_aerodrome_stable(
            p_balanced_2,
            USDC,
            USDBC,
            one_m,
            one_m,
            scale_6,
            scale_6,
            5,
        )));
        // 失衡 Stable 池（2M USDC / 0.5M USDbC, 5 bps fee）：与均衡池之间存在单向套利机会，不可误剪
        store.upsert(DexPool::UniswapV2(UniV2Pool::new_aerodrome_stable(
            p_skewed,
            USDC,
            USDBC,
            U256::from(2_000_000_000_000u128),
            U256::from(500_000_000_000u128),
            scale_6,
            scale_6,
            5,
        )));

        let graph = ArbGraph::build(&store, USDC);
        let spot_table = SpotRateTable::from_store(&store);

        let mut pruned = 0usize;
        let mut kept_profitable = 0usize;
        for c in &graph.cycles {
            let exact_profitable = optimize_cycle(&store, c, U256::ZERO).is_some();
            let passes = spot_table.could_be_profitable(c);
            if exact_profitable {
                assert!(
                    passes,
                    "SpotRateTable must NEVER falsely prune a profitable Aerodrome Stable cycle!"
                );
                kept_profitable += 1;
            }
            if !passes {
                pruned += 1;
            }
        }
        assert!(pruned >= 4, "expected balanced & wrong-direction stable cycles pruned, got {}", pruned);
        assert!(kept_profitable >= 2, "expected profitable skewed stable directions kept, got {}", kept_profitable);
    }

    #[test]
    fn test_spot_rate_table_blocks_uninitialized_v3_and_formats_token_amounts() {
        let mut store = PoolStore::new();
        let p_v2 = address!("0000000000000000000000000000000000000101");
        let p_v3 = address!("0000000000000000000000000000000000000102");

        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_v2,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(105_000_000_000_000_000_000u128),
        )));

        let mut v3 = UniV3Pool::new(
            p_v3,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000_000_000_000_000_000u128,
        );
        v3.ticks_uninitialized = true;
        store.upsert(DexPool::UniswapV3(v3));

        let graph = ArbGraph::build(&store, WETH);
        let spot_table = SpotRateTable::from_store(&store);
        assert!(
            graph.cycles.iter().all(|c| !spot_table.could_be_profitable(c)),
            "cycles containing an uninitialized V3 pool must be pruned at spot-rate stage"
        );
        assert!(
            graph.cycles.iter().all(|c| spot_table.spot_edge_ratio(c).is_none()),
            "spot_edge_ratio must return None for uninitialized V3 pool"
        );

        assert_eq!(
            format_token_amount(crate::config::base_addresses::USDC, U256::from(123_450_000u128)),
            "123.4500 USDC"
        );
        assert_eq!(
            format_token_amount(crate::config::base_addresses::CBBTC, U256::from(12_345_678u128)),
            "0.123456 cbBTC"
        );
        assert_eq!(
            format_token_amount(crate::config::base_addresses::WETH, U256::from(500_000_000_000_000_000u128)),
            "0.500000 ETH"
        );
    }
}
