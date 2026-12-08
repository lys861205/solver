use std::collections::HashSet;

use alloy::primitives::{Address, U256};
use anyhow::Result;

use crate::config::base_addresses::{CBBTC, CBETH, EURC, USDBC, USDC, WETH, WSTETH};
use crate::dex::{DexPool, Pool};
use crate::intent::solver::estimate_value_in_weth;
use crate::math::v2::optimal_two_pool_v2_input;
use crate::rpc::store::PoolStore;
use crate::strategy::graph::{ArbCycle, SwapHop};

/// 识别到的完整套利机会（支持多本位币，统一折算为 WETH wei 净利便于跨闭环比较）
#[derive(Debug, Clone)]
pub struct ArbOpportunity {
    pub base_token: Address,
    pub hops: Vec<SwapHop>,
    /// 以 `base_token` 计价的最优输入量
    pub amount_in: U256,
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

/// 沿指定闭环依次模拟每一跳报价，返回最终回到起点代币的数量（自动跳过 Reorg 脏池）
pub fn simulate_cycle(store: &PoolStore, cycle: &ArbCycle, amount_in: U256) -> Result<U256> {
    let mut current = amount_in;
    for hop in &cycle.hops {
        if store.is_dirty(&hop.pool_address) {
            return Ok(U256::ZERO);
        }
        let Some(pool) = store.get(&hop.pool_address) else {
            return Ok(U256::ZERO);
        };
        current = pool.quote_out(hop.token_in, current)?;
        if current.is_zero() {
            return Ok(U256::ZERO);
        }
    }
    Ok(current)
}

/// 计算指定输入量对应的毛利润（若亏损则返回 0）
#[inline]
fn gross_profit(store: &PoolStore, cycle: &ArbCycle, amount_in: U256) -> U256 {
    match simulate_cycle(store, cycle, amount_in) {
        Ok(out) if out > amount_in => out - amount_in,
        _ => U256::ZERO,
    }
}

/// 通用最优输入量求解器（V2-V2 闭式解析快通道 + 多本位精度对数探针 + 三分搜索精确寻峰）
pub fn optimize_cycle(
    store: &PoolStore,
    cycle: &ArbCycle,
    estimated_gas_cost_wei: U256,
) -> Option<ArbOpportunity> {
    let (min_probe, max_probe) = probe_bounds_for_token(cycle.base_token);

    // 0. O(1) 闭式解析快通道：2 跳纯恒定乘积池直接出精确最优解，跳过 32 轮三分搜索
    let best_x = if let Some(dx_analytic) = try_closed_form_two_hop_v2(store, cycle) {
        let clamped = dx_analytic.min(max_probe);
        if gross_profit(store, cycle, clamped).is_zero() {
            return None;
        }
        clamped
    } else {
        // 1. 双点快速剪枝探针：若极小探针因跨精度（如 0.01 USDC -> 8 位 cbBTC）整除归零，补测 100x 探针防止误杀
        let p_min = gross_profit(store, cycle, min_probe);
        let (start_x, start_p) = if !p_min.is_zero() {
            (min_probe, p_min)
        } else {
            let alt_probe = min_probe.saturating_mul(U256::from(100u64)).min(max_probe);
            let p_alt = gross_profit(store, cycle, alt_probe);
            if p_alt.is_zero() {
                return None;
            }
            (alt_probe, p_alt)
        };

        // 2. 指数级扩张寻找峰值大致区间 [lo, hi]
        let mut prev_x = start_x;
        let mut best_x = start_x;
        let mut best_p = start_p;

        let mut cur_x = start_x.saturating_mul(U256::from(4u64));
        let mut lo = min_probe;
        let mut hi = cur_x.min(max_probe);

        while cur_x <= max_probe {
            let cur_p = gross_profit(store, cycle, cur_x);
            if cur_p > best_p {
                lo = prev_x;
                best_p = cur_p;
                best_x = cur_x;
                prev_x = cur_x;
                cur_x = cur_x.saturating_mul(U256::from(4u64));
                hi = cur_x.min(max_probe);
            } else {
                // 利润开始拐头向下，峰值一定在 [lo, cur_x] 内
                hi = cur_x;
                break;
            }
        }

        // 若一直递增到上限，区间设为 [prev_x / 4, max_probe]
        if best_x == prev_x && hi > max_probe {
            hi = max_probe;
        }

        // 3. 三分搜索收敛至精确最优输入量
        let three = U256::from(3u64);
        for _ in 0..32 {
            if hi <= lo + U256::from(100u64) {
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

        if best_p.is_zero() {
            return None;
        }
        best_x
    };

    let expected_out = simulate_cycle(store, cycle, best_x).ok()?;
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

    Some(ArbOpportunity {
        base_token: cycle.base_token,
        hops: cycle.hops.clone(),
        amount_in: best_x,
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
}
