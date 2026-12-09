use alloy::primitives::{Address, U256, U512};

use crate::config::base_addresses::{USDC, WETH};
use crate::dex::{DexPool, Pool};
use crate::exec::executor::{compute_dynamic_priority_fee_wei, estimate_intent_gas_units};
use crate::intent::types::DecodedIntentOrder;
use crate::math::u512_to_u256;
use crate::rpc::store::PoolStore;
use crate::strategy::graph::SwapHop;

/// 为单笔 UniswapX 用户意图求出的最优兑付方案
#[derive(Debug, Clone)]
pub struct IntentFillPlan {
    pub order: DecodedIntentOrder,
    pub hops: Vec<SwapHop>,
    pub priority_fee_wei: u128,
    pub effective_input: U256,
    pub required_user_output: U256,
    pub expected_dex_output: U256,
    /// 以 output_token 计价的毛盈余（expected_dex_output - required_user_output）
    pub surplus_output_token: U256,
    /// 折算成 WETH wei 的毛盈余
    pub estimated_surplus_eth_wei: U256,
    pub estimated_gas_cost_wei: U256,
    /// 扣除 Gas（含动态 priorityFee 竞价）后的预估 WETH 净利润
    pub net_profit_eth_wei: U256,
}

/// 在本地 `PoolStore` 上为指定 `(input_token, output_token, amount_in)` 搜索 1~2 跳最大输出路由
fn find_best_route(
    store: &PoolStore,
    input_token: Address,
    output_token: Address,
    amount_in: U256,
) -> Option<(Vec<SwapHop>, U256)> {
    let pools: Vec<_> = store
        .all_pools()
        .filter(|p| p.has_liquidity() && !store.is_dirty(&p.address()))
        .collect();
    let mut best_route: Option<(Vec<SwapHop>, U256)> = None;

    // 1. 评估所有 1 跳直换池（input_token -> output_token）
    for p1 in &pools {
        let Some(next1) = p1.other_token(input_token) else {
            continue;
        };
        let Ok(out1) = p1.quote_out(input_token, amount_in) else {
            continue;
        };
        if out1.is_zero() {
            continue;
        }

        let hop1 = SwapHop {
            pool_address: p1.address(),
            protocol: p1.protocol(),
            fee_pips: p1.fee_pips(),
            tick_spacing: p1.tick_spacing(),
            zero_for_one: input_token == p1.token0(),
            token_in: input_token,
            token_out: next1,
        };

        if next1 == output_token {
            if best_route.as_ref().map_or(true, |(_, best_out)| out1 > *best_out) {
                best_route = Some((vec![hop1], out1));
            }
            continue;
        }

        // 2. 评估 2 跳中转（input_token -> next1 -> output_token）
        for p2 in &pools {
            if p2.address() == p1.address() {
                continue;
            }
            let Some(next2) = p2.other_token(next1) else {
                continue;
            };
            if next2 != output_token {
                continue;
            }
            let Ok(out2) = p2.quote_out(next1, out1) else {
                continue;
            };
            if out2.is_zero() {
                continue;
            }
            if best_route.as_ref().map_or(true, |(_, best_out)| out2 > *best_out) {
                let hop2 = SwapHop {
                    pool_address: p2.address(),
                    protocol: p2.protocol(),
                    fee_pips: p2.fee_pips(),
                    tick_spacing: p2.tick_spacing(),
                    zero_for_one: next1 == p2.token0(),
                    token_in: next1,
                    token_out: next2,
                };
                best_route = Some((vec![hop1.clone(), hop2], out2));
            }
        }
    }

    best_route
}

/// 沿固定路由报价（用于 PriorityFee 二分寻优快速重估，避免重复搜图）
fn quote_fixed_route(store: &PoolStore, hops: &[SwapHop], amount_in: U256) -> Option<U256> {
    let mut cur = amount_in;
    for hop in hops {
        let pool = store.get(&hop.pool_address)?;
        cur = pool.quote_out(hop.token_in, cur).ok()?;
        if cur.is_zero() {
            return None;
        }
    }
    Some(cur)
}

/// 复用本地 `PoolStore` 为用户意图搜索 1~2 跳最优路由，并针对 `mpsPerPriorityFeeWei` 曲线求解最优出价
///
/// - 先在 `baseline_priority_fee_wei` 处寻找最优路由并验证基础盈余；
/// - 若存在 `mpsPerPriorityFeeWei` 价格改善斜率，二分寻找满足 `min_profit_wei` 底线的盈亏平衡出价上限 `pf_max`，
///   按 `intent_bribe_bps`（可高至 9800 = 98%）比例出价，兼顾第一价格密封拍卖胜率与净利润底线。
pub fn solve_intent(
    store: &PoolStore,
    order: &DecodedIntentOrder,
    max_priority_fee_cap: u128,
    base_gas_cost_wei: U256,
    intent_bribe_bps: u64,
) -> Option<IntentFillPlan> {
    solve_intent_with_min_profit(
        store,
        order,
        max_priority_fee_cap,
        base_gas_cost_wei,
        intent_bribe_bps,
        U256::ZERO,
    )
}

/// 带最低净利润底线约束的 UniswapX 意图求解入口（确保高比例竞价如 85%~95% 绝不穿透 `min_profit_wei`）
pub fn solve_intent_with_min_profit(
    store: &PoolStore,
    order: &DecodedIntentOrder,
    max_priority_fee_cap: u128,
    base_gas_cost_wei: U256,
    intent_bribe_bps: u64,
    min_profit_wei: U256,
) -> Option<IntentFillPlan> {
    let baseline_pf = order.baseline_priority_fee_wei;
    let pf_cap = max_priority_fee_cap.max(baseline_pf);

    // 1. 先在 baseline priority fee 下求最优路由与基础盈余
    let (base_in, base_req_out) = order.effective_amounts(baseline_pf).ok()?;
    if base_in.is_zero() || base_req_out.is_zero() {
        return None;
    }

    let routing_output_token = if order.output_token.is_zero() {
        WETH
    } else {
        order.output_token
    };

    let (hops, base_dex_out) =
        find_best_route(store, order.input_token, routing_output_token, base_in)?;
    if base_dex_out <= base_req_out {
        return None;
    }

    let expected_intent_gas = estimate_intent_gas_units(&hops);
    let gas_units = U256::from(expected_intent_gas);
    let base_pf_gas = U256::from(baseline_pf).saturating_mul(gas_units);
    let base_surplus = base_dex_out - base_req_out;
    let base_surplus_eth = estimate_value_in_weth(store, order.output_token, base_surplus);
    let base_total_gas = base_gas_cost_wei.saturating_add(base_pf_gas);
    let min_required_at_base = base_total_gas.saturating_add(min_profit_wei);
    if base_surplus_eth <= base_total_gas || base_surplus_eth < min_required_at_base {
        return None;
    }

    // 2. 求解最优竞争性 Priority Fee（支持高达 98% 的密封拍卖竞价比例，且严格守住 min_profit_wei 底线）
    let effective_bribe_bps = intent_bribe_bps.min(9_800);
    let chosen_pf = if !order.has_priority_fee_scaling() {
        // 无价格缩放斜率：在扣留 base_gas + min_profit 后的可支配盈余内按 effective_bribe_bps 竞价
        let available_for_bribe = base_surplus_eth.saturating_sub(
            base_gas_cost_wei.saturating_add(min_profit_wei),
        );
        let max_affordable_pf =
            u128::try_from(available_for_bribe / gas_units).unwrap_or(u128::MAX);
        let net_at_base = base_surplus_eth.saturating_sub(base_gas_cost_wei);
        compute_dynamic_priority_fee_wei(
            net_at_base,
            expected_intent_gas,
            baseline_pf,
            pf_cap.min(max_affordable_pf.max(baseline_pf)),
            effective_bribe_bps,
        )
    } else if pf_cap <= baseline_pf || effective_bribe_bps == 0 {
        baseline_pf
    } else {
        // 存在 mpsPerPriorityFeeWei 缩放：
        // 1) 先按 Gas 预算推导数学严格上界 gas_pf_cap（Exact-In/Exact-Out 随 pf 升高 surplus 均单调不增）；
        // 2) 最多迭代 64 轮直至 1 wei 精度（修复旧 28 轮在 500 gwei cap 下步长 ~1,862 wei 导致高斜率单归零出价的缺陷）。
        let available_for_bribe = base_surplus_eth.saturating_sub(
            base_gas_cost_wei.saturating_add(min_profit_wei),
        );
        let gas_pf_cap = u128::try_from(available_for_bribe / gas_units).unwrap_or(u128::MAX);
        let mut lo = baseline_pf;
        let mut hi = pf_cap.min(gas_pf_cap.max(baseline_pf));
        for _ in 0..64 {
            if hi <= lo.saturating_add(1) {
                break;
            }
            let mid = lo + (hi - lo) / 2;
            let profitable = (|| -> Option<bool> {
                let (eff_in, req_out) = order.effective_amounts(mid).ok()?;
                let dex_out = if eff_in == base_in {
                    base_dex_out
                } else {
                    quote_fixed_route(store, &hops, eff_in)?
                };
                if dex_out <= req_out {
                    return Some(false);
                }
                let surplus_eth =
                    estimate_value_in_weth(store, order.output_token, dex_out - req_out);
                let total_gas =
                    base_gas_cost_wei.saturating_add(U256::from(mid).saturating_mul(gas_units));
                Some(surplus_eth > total_gas && surplus_eth >= total_gas.saturating_add(min_profit_wei))
            })()
            .unwrap_or(false);

            if profitable {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let excess_budget = lo.saturating_sub(baseline_pf);
        let bid_excess = excess_budget.saturating_mul(effective_bribe_bps as u128) / 10_000;
        baseline_pf.saturating_add(bid_excess)
    };

    // 3. 在最终选定的 chosen_pf 处精确重算最终盈余与净利润
    let (effective_input, required_user_output) = order.effective_amounts(chosen_pf).ok()?;
    let expected_dex_output = if effective_input == base_in {
        base_dex_out
    } else {
        quote_fixed_route(store, &hops, effective_input)?
    };
    if expected_dex_output <= required_user_output {
        return None;
    }

    let surplus_output_token = expected_dex_output - required_user_output;
    let estimated_surplus_eth_wei =
        estimate_value_in_weth(store, order.output_token, surplus_output_token);
    let estimated_gas_cost_wei =
        base_gas_cost_wei.saturating_add(U256::from(chosen_pf).saturating_mul(gas_units));
    let net_profit_eth_wei = estimated_surplus_eth_wei.saturating_sub(estimated_gas_cost_wei);

    Some(IntentFillPlan {
        order: order.clone(),
        hops,
        priority_fee_wei: chosen_pf,
        effective_input,
        required_user_output,
        expected_dex_output,
        surplus_output_token,
        estimated_surplus_eth_wei,
        estimated_gas_cost_wei,
        net_profit_eth_wei,
    })
}

/// 估算池子在目标计价币种侧的有效流动性深度（V2 取真实储备，V3/CL 取当前价位虚拟储备）
pub(crate) fn pool_depth_for_token(pool: &DexPool, quote_token: Address) -> U256 {
    match pool {
        DexPool::UniswapV2(v2) => {
            if quote_token == v2.token0 {
                v2.reserve0
            } else if quote_token == v2.token1 {
                v2.reserve1
            } else {
                U256::ZERO
            }
        }
        DexPool::UniswapV3(v3) => {
            if v3.sqrt_price_x96.is_zero() || v3.liquidity == 0 {
                return U256::ZERO;
            }
            let liq = U512::from(v3.liquidity);
            let sp = U512::from(v3.sqrt_price_x96);
            let virt = if quote_token == v3.token0 {
                (liq << 96) / sp
            } else if quote_token == v3.token1 {
                (liq * sp) >> 96
            } else {
                return U256::ZERO;
            };
            u512_to_u256(virt).unwrap_or(U256::MAX)
        }
    }
}

/// 仅从非脏池且流动性达到头部池 >=10% 深度的池子中取保守下中位数报价，
/// 彻底杜绝浅池/价格失真池用 `max(quote_out)` 虚高估值导致溢价竞价亏损。
fn conservative_quote_via_deep_pools(
    store: &PoolStore,
    token_in: Address,
    quote_token: Address,
    amount: U256,
) -> U256 {
    let mut candidates: Vec<(U256, U256)> = Vec::new();
    for pool in store.all_pools() {
        if !pool.has_liquidity() || store.is_dirty(&pool.address()) {
            continue;
        }
        if pool.other_token(token_in) == Some(quote_token) {
            if let Ok(out) = pool.quote_out(token_in, amount) {
                if !out.is_zero() {
                    let depth = pool_depth_for_token(pool, quote_token);
                    candidates.push((depth, out));
                }
            }
        }
    }
    if candidates.is_empty() {
        return U256::ZERO;
    }

    let max_depth = candidates
        .iter()
        .map(|(d, _)| *d)
        .max()
        .unwrap_or(U256::ZERO);
    let depth_floor = max_depth / U256::from(10u64);

    let mut trusted_quotes: Vec<U256> = candidates
        .into_iter()
        .filter(|(d, _)| *d >= depth_floor)
        .map(|(_, q)| q)
        .collect();
    if trusted_quotes.is_empty() {
        return U256::ZERO;
    }
    trusted_quotes.sort_unstable();
    // 偶数个深池取偏保守的下中位数，奇数个深池取中位数
    trusted_quotes[(trusted_quotes.len() - 1) / 2]
}

/// 将任意白名单代币数量折算为 WETH wei（支持原生 ETH `Address::ZERO` 及无直连 WETH 池时经 USDC 2 跳折算）
///
/// 采用深度过滤 + 保守中位数定价，防止浅池/异常池抬高估值引发错误竞价。
pub fn estimate_value_in_weth(store: &PoolStore, token: Address, amount: U256) -> U256 {
    if amount.is_zero() || token == WETH || token.is_zero() {
        return amount;
    }
    let direct_weth = conservative_quote_via_deep_pools(store, token, WETH, amount);
    if !direct_weth.is_zero() || token == USDC {
        return direct_weth;
    }

    // 回退路径：Token -> USDC -> WETH（覆盖仅配对 USDC 池的长尾代币）
    let via_usdc = conservative_quote_via_deep_pools(store, token, USDC, amount);
    if via_usdc.is_zero() {
        return U256::ZERO;
    }
    estimate_value_in_weth(store, USDC, via_usdc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::{CBBTC, UNISWAPX_PRIORITY_ORDER_REACTOR, USDC, WETH};
    use crate::dex::{DexPool, UniV2Pool, UniV3Pool};
    use crate::intent::types::DecodedIntentOutput;
    use crate::math::v3::get_sqrt_ratio_at_tick;
    use alloy::primitives::{address, Bytes};

    fn dummy_order(
        token_in: Address,
        amount_in: U256,
        token_out: Address,
        min_out: U256,
    ) -> DecodedIntentOrder {
        let swapper = address!("1111111111111111111111111111111111111111");
        DecodedIntentOrder {
            order_hash: "0xtest".to_string(),
            reactor: UNISWAPX_PRIORITY_ORDER_REACTOR,
            swapper,
            deadline: 2_000_000_000,
            auction_start_block: 100,
            baseline_priority_fee_wei: 1_000_000,
            input_token: token_in,
            input_amount: amount_in,
            input_mps_per_priority_fee_wei: U256::ZERO,
            output_token: token_out,
            outputs: vec![DecodedIntentOutput {
                amount: min_out,
                mps_per_priority_fee_wei: U256::ZERO,
                recipient: swapper,
            }],
            encoded_order: Bytes::new(),
            signature: Bytes::new(),
        }
    }

    #[test]
    fn test_solve_intent_one_hop_direct_profitable() {
        let mut store = PoolStore::new();
        let p_v3 = address!("0000000000000000000000000000000000000010");
        // 1 WETH = 1.00 USDC (同精度模拟), 0.05% fee
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_v3,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000_000_000_000_000_000u128,
        )));

        // 用户愿意用 1 USDC 换至少 0.95 WETH，DEX 能换出 ~0.9985 WETH => 净盈余 ~0.0485 WETH
        let order = dummy_order(
            USDC,
            U256::from(1_000_000_000_000_000_000u128),
            WETH,
            U256::from(950_000_000_000_000_000u128),
        );

        let gas_cost = U256::from(20_000_000_000_000u128);
        let plan =
            solve_intent(&store, &order, 1_000_000, gas_cost, 3500).expect("should be profitable");
        assert_eq!(plan.hops.len(), 1);
        assert!(plan.net_profit_eth_wei > U256::from(40_000_000_000_000_000u128));
    }

    #[test]
    fn test_solve_intent_two_hop_routed_profitable() {
        let mut store = PoolStore::new();
        // 仅存在 USDC-WETH 与 WETH-CBBTC 两个池，无 USDC-CBBTC 直连池
        let p1 = address!("0000000000000000000000000000000000000021");
        let p2 = address!("0000000000000000000000000000000000000022");
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p1,
            USDC,
            WETH,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(100_000_000_000_000_000_000u128),
        )));
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p2,
            WETH,
            CBBTC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(100_000_000_000_000_000_000u128),
        )));

        // 用户用 1 USDC 换至少 0.90 CBBTC，通过 2 跳可换出 ~0.974 CBBTC
        let order = dummy_order(
            USDC,
            U256::from(1_000_000_000_000_000_000u128),
            CBBTC,
            U256::from(900_000_000_000_000_000u128),
        );

        let plan = solve_intent(&store, &order, 1_000_000, U256::ZERO, 3500)
            .expect("2-hop should fill intent");
        assert_eq!(plan.hops.len(), 2);
        assert!(plan.surplus_output_token > U256::ZERO);
        assert!(plan.estimated_surplus_eth_wei > U256::ZERO);
    }

    #[test]
    fn test_solve_intent_rejects_unprofitable_order() {
        let mut store = PoolStore::new();
        let p1 = address!("0000000000000000000000000000000000000031");
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p1,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(100_000_000_000_000_000_000u128),
        )));

        // 用户要求 1 WETH 换 1.5 USDC，远高于池子 1:1 汇率 -> 拒绝
        let order = dummy_order(
            WETH,
            U256::from(1_000_000_000_000_000_000u128),
            USDC,
            U256::from(1_500_000_000_000_000_000u128),
        );
        assert!(solve_intent(&store, &order, 1_000_000, U256::ZERO, 3500).is_none());
    }

    #[test]
    fn test_solve_intent_optimizes_priority_fee_with_mps_scaling() {
        let mut store = PoolStore::new();
        let p_v3 = address!("0000000000000000000000000000000000000040");
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_v3,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000_000_000_000_000_000u128,
        )));

        // 构造带 mpsPerPriorityFeeWei = 10 的订单：
        // 若盲目按 max_priority_fee_cap = 5_000_000_000 (5 gwei) 计算，required_output 会暴涨 5000 倍而被误杀；
        // 二分寻优后应在盈亏平衡点内选取 35% 的竞争性出价，既保持盈利又有竞争力。
        let mut order = dummy_order(
            USDC,
            U256::from(1_000_000_000_000_000_000u128),
            WETH,
            U256::from(950_000_000_000_000_000u128),
        );
        order.outputs[0].mps_per_priority_fee_wei = U256::from(10u64);

        let plan = solve_intent(
            &store,
            &order,
            5_000_000_000u128, // 5 gwei cap
            U256::from(20_000_000_000_000u128),
            3500,
        )
        .expect("should find optimal priority fee instead of rejecting due to high cap");

        assert!(plan.priority_fee_wei > order.baseline_priority_fee_wei);
        assert!(plan.priority_fee_wei < 5_000_000_000u128);
        assert!(plan.net_profit_eth_wei > U256::ZERO);
    }

    #[test]
    fn test_solve_intent_native_eth_output_and_two_hop_usdc_valuation() {
        let mut store = PoolStore::new();
        let p_weth_usdc = address!("0000000000000000000000000000000000000050");
        let p_cbbtc_usdc = address!("0000000000000000000000000000000000000051");

        // 1 WETH = 1.00 USDC (同精度测试池)
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_weth_usdc,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000_000_000_000_000_000u128,
        )));
        // 仅存在 CBBTC <-> USDC 池（无 CBBTC <-> WETH 直连池）
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_cbbtc_usdc,
            CBBTC,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(100_000_000_000_000_000_000u128),
        )));

        // 1. 原生 ETH 输出（Address::ZERO）自动路由到 WETH 池并计算盈余
        let native_order = dummy_order(
            USDC,
            U256::from(1_000_000_000_000_000_000u128),
            Address::ZERO,
            U256::from(950_000_000_000_000_000u128),
        );
        let plan = solve_intent(&store, &native_order, 1_000_000, U256::ZERO, 3500)
            .expect("native ETH output intent should route via WETH");
        assert_eq!(plan.hops.len(), 1);
        assert_eq!(plan.hops[0].token_out, WETH);
        assert!(plan.net_profit_eth_wei > U256::ZERO);

        // 2. 无直连 WETH 池的 CBBTC 可经 USDC 2 跳折算为 WETH（不再返回 0）
        let val = estimate_value_in_weth(
            &store,
            CBBTC,
            U256::from(1_000_000_000_000_000_000u128),
        );
        assert!(val > U256::from(900_000_000_000_000_000u128));
    }

    #[test]
    fn test_estimate_value_in_weth_ignores_manipulated_shallow_pool() {
        let mut store = PoolStore::new();
        let deep_pool = address!("0000000000000000000000000000000000000060");
        let shallow_manipulated = address!("0000000000000000000000000000000000000061");

        // 深度主池：100 WETH / 300,000 USDC => 300 USDC ≈ 0.1 WETH
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            deep_pool,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(300_000_000_000u128),
        )));
        // 极浅异常池：0.5 WETH / 150 USDC（价格虚高 10 倍，300 USDC 报价会远超真实价值）
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            shallow_manipulated,
            WETH,
            USDC,
            U256::from(500_000_000_000_000_000u128),
            U256::from(150_000_000u128),
        )));

        let val = estimate_value_in_weth(&store, USDC, U256::from(300_000_000u64));
        // 必须锚定深度主池（约 0.0996 WETH），不能被 10x 虚高浅池拉偏到 0.33 WETH
        assert!(
            val < U256::from(105_000_000_000_000_000u128)
                && val > U256::from(95_000_000_000_000_000u128),
            "expected ~0.1 WETH from deep pool, got {}",
            val
        );
    }

    #[test]
    fn test_solve_intent_high_bribe_respects_min_profit_floor() {
        let mut store = PoolStore::new();
        let p_v3 = address!("0000000000000000000000000000000000000070");
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_v3,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000_000_000_000_000_000u128,
        )));

        let mut order = dummy_order(
            USDC,
            U256::from(1_000_000_000_000_000_000u128),
            WETH,
            U256::from(950_000_000_000_000_000u128),
        );
        order.outputs[0].mps_per_priority_fee_wei = U256::from(10u64);

        let min_profit = U256::from(5_000_000_000_000_000u128); // 0.005 ETH 底线
        let plan_low = solve_intent_with_min_profit(
            &store,
            &order,
            500_000_000_000u128,
            U256::from(20_000_000_000_000u128),
            3500,
            min_profit,
        )
        .unwrap();
        let plan_high = solve_intent_with_min_profit(
            &store,
            &order,
            500_000_000_000u128,
            U256::from(20_000_000_000_000u128),
            9000, // 90% 高竞争竞价
            min_profit,
        )
        .unwrap();

        assert!(plan_high.priority_fee_wei > plan_low.priority_fee_wei);
        assert!(
            plan_high.net_profit_eth_wei >= min_profit,
            "90% intent bid must still preserve min_profit floor: net={} < min={}",
            plan_high.net_profit_eth_wei,
            min_profit
        );
    }

    #[test]
    fn test_solve_intent_high_mps_with_500gwei_cap_does_not_underbid() {
        let mut store = PoolStore::new();
        let p_v3 = address!("0000000000000000000000000000000000000071");
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_v3,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000_000_000_000_000_000u128,
        )));

        // ~1% 盈余 + mpsPerPriorityFeeWei = 200（每 1 wei 超额优先费改善 0.002%，盈亏平衡超额仅 ~500 wei）
        // 旧 28 轮二分在 pf_cap=500 gwei 下最小步长 ~1,862 wei，会直接把 lo 卡死在 baseline_pf（0 溢价必输拍卖）。
        let mut order = dummy_order(
            USDC,
            U256::from(1_000_000_000_000_000_000u128),
            WETH,
            U256::from(989_000_000_000_000_000u128),
        );
        order.baseline_priority_fee_wei = 1_000_000;
        order.outputs[0].mps_per_priority_fee_wei = U256::from(200u64);

        let plan = solve_intent_with_min_profit(
            &store,
            &order,
            500_000_000_000u128, // 500 gwei 默认 cap
            U256::from(5_000_000_000_000u128),
            8800,
            U256::from(100_000_000_000_000u128),
        )
        .expect("high-mps order must produce precise non-zero excess bid");

        let excess = plan.priority_fee_wei.saturating_sub(order.baseline_priority_fee_wei);
        assert!(
            excess >= 350 && excess <= 600,
            "expected precise ~450 wei excess bid under 500 gwei cap, got {}",
            excess
        );
        assert!(plan.net_profit_eth_wei >= U256::from(100_000_000_000_000u128));
    }
}
